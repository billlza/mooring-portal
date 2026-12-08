//! Orders: what an account asked to buy, and where each stands.
//!
//! An order is placed for the account of a live session, for the Mooring
//! user that account is bound to, on its plan's terms as the catalogue
//! had them then. An account has at most one unpaid order for a plan:
//! asking again gives the same order while the terms stand, and a new one
//! in its place once they have changed, so that nobody is sent to pay a
//! price the catalogue no longer has. An order of the introductory offer
//! is placed only for a Mooring user who has never paid for a month
//! (`introductory.rs`).
//!
//! Where an order stands is read, never stored: from what Stripe has said
//! of its payment and from the journal Mooring pulls (`settle.rs`).

use portal_core::auth::TokenDigest;
use portal_core::payment::stripe::Renewal;
use portal_core::payment::{
    Commitment, Currency, OrderId, OrderTerms, PlanId, PlanKind, ReviewReason, Sold,
};
use portal_core::snapshot::MooringUserId;
use portal_core::time::UnixTime;
use rusqlite::{Connection, OptionalExtension as _, Row, TransactionBehavior, params};

use crate::introductory::{Held, first_subscription, held};
use crate::rows::{
    corrupt, count_from_sql, count_to_sql, order_from_sql, time_from_sql, time_to_sql,
    user_from_sql,
};
use crate::sessions::session_account_id;
use crate::{AccountId, Store, StoreError};

/// An order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    /// Its id.
    pub id: OrderId,
    /// The Mooring user it is for.
    pub user: MooringUserId,
    /// What it is for.
    pub terms: OrderTerms,
    /// Amount actually reported by Stripe, in minor currency units when available.
    pub received_amount: Option<u64>,
    /// Currency reported for the payment. Older records may have neither field.
    pub received_currency: Option<Currency>,
    /// When it was placed; for a renewal, when it was paid.
    pub created_at: UnixTime,
    /// When its payment was made.
    pub paid_at: Option<UnixTime>,
    /// Where it stands.
    pub progress: Progress,
    /// How much of its payment has been refunded.
    pub refunded: u64,
    /// Whether that is all of it.
    pub refunded_in_full: bool,
    /// Whether its payer disputes the payment.
    pub disputed: bool,
    /// For a subscription's renewal, the order that began the
    /// subscription.
    pub renewal_of: Option<OrderId>,
}

/// Where an order stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// The current unpaid order.
    Pending,
    /// An unpaid order that was replaced. Its reference can still receive a late payment.
    Superseded,
    /// Paid; its card is not yet checked against the ban list.
    Checking,
    /// Paid and passed: in the journal for Mooring to grant.
    Granted {
        /// Whether Mooring has fetched it.
        pulled: bool,
    },
    /// Waiting for the operator, who alone decides.
    Review(ReviewReason),
    /// Paid, but refunded in full or disputed before it was granted, so
    /// it never will be.
    Returned,
}

/// A subscription of an account that Stripe may charge again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRenewal {
    /// The account's originating order, used to manage exactly this subscription.
    pub order: OrderId,
    /// The plan it renews.
    pub plan: PlanId,
    /// The last known billing state, including ended subscriptions in billing history.
    pub state: Renewal,
    /// For the introductory offer, how far its subscriber is through the
    /// periods they are held to.
    pub held: Option<Held>,
    /// The portal opened the checkout recorded on this subscription.
    pub portal_checkout: bool,
}

/// Why an order was not placed.
#[derive(Debug, thiserror::Error)]
pub enum OrderError {
    /// No live session has the digest.
    #[error("the session has ended")]
    SignedOut,
    /// The account is not bound to a Mooring user, so there is no one to
    /// grant an order to.
    #[error("the account is not bound to a Mooring user")]
    Unbound,
    /// The plan renews by itself, and the account already has a
    /// subscription that Stripe may charge again.
    #[error("the account already has a plan that renews by itself")]
    Renewing,
    /// The introductory offer, for a Mooring user who has paid for a
    /// month before.
    #[error(
        "the Mooring user has paid for a month before, so the introductory offer is not theirs"
    )]
    NotFirst,
    /// The database failed.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<rusqlite::Error> for OrderError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error.into())
    }
}

/// What an introductory order's `payment_link_id` says: it is paid on a
/// checkout the portal opens, not on a Payment Link, whose ids all begin
/// with `plink_`.
pub(crate) const INTRODUCTORY_PAGE: &str = "introductory";
/// The columns of an order's terms, in the order [`terms_row`] reads them.
pub(crate) const TERMS: &str = "plan, plan_kind, days, traffic_bytes, amount, currency,
     payment_link_id, renewal_amount, periods";
/// How many columns [`TERMS`] names.
pub(crate) const TERMS_WIDTH: usize = 9;
/// The columns [`order_row`] reads, of `orders o` joined to what Stripe
/// has said of its payment (`stripe_payments p`).
pub(crate) const ORDER_COLUMNS: &str =
    "o.id, o.mooring_user, o.plan, o.plan_kind, o.days, o.traffic_bytes, o.amount, o.currency,
     o.payment_link_id, o.renewal_amount, o.periods, o.created_at, o.paid_at, o.state,
     o.review_reason, o.renewal_of,
     (SELECT e.seq FROM entitlements e WHERE e.order_id = o.id AND e.kind = 'grant'),
     COALESCE((SELECT pulled_through FROM pull_access WHERE id = 1), 0),
     COALESCE(p.refunded_amount, 0), COALESCE(p.refunded_in_full, 0),
     p.disputed_amount IS NOT NULL, o.superseded, o.received_amount, o.received_currency";
/// The join [`ORDER_COLUMNS`] reads from.
pub(crate) const ORDER_TABLES: &str =
    "orders o LEFT JOIN stripe_payments p ON p.payment_intent = o.payment_intent";
/// Where the columns of [`ORDER_COLUMNS`] after an order's terms begin.
const AFTER_TERMS: usize = 2 + TERMS_WIDTH;
/// How many columns [`ORDER_COLUMNS`] names: what follows them in a query
/// starts here.
pub(crate) const ORDER_WIDTH: usize = AFTER_TERMS + 13;

/// Whether `orders o`, joined as [`ORDER_TABLES`], has money in the air:
/// it is paid and neither in the journal nor returned (refunded in full,
/// or disputed); or it waits for the operator and is not returned; or it
/// is in the journal with an entry Mooring has not fetched.
pub(crate) const UNSETTLED: &str = "(
     (o.state = 'paid' AND COALESCE(p.refunded_in_full, 0) = 0 AND p.disputed_amount IS NULL
          AND NOT EXISTS (SELECT 1 FROM entitlements e
                          WHERE e.order_id = o.id AND e.kind = 'grant'))
     OR (o.state = 'review' AND COALESCE(p.refunded_in_full, 0) = 0
          AND p.disputed_amount IS NULL)
     OR EXISTS (SELECT 1 FROM entitlements e WHERE e.order_id = o.id
                AND e.seq > COALESCE((SELECT pulled_through FROM pull_access WHERE id = 1), 0)))";

/// `orders o` with what Stripe has said of its subscription
/// (`stripe_subscriptions s`).
pub(crate) const RENEWAL_TABLES: &str =
    "orders o LEFT JOIN stripe_subscriptions s ON s.subscription = o.subscription";
/// Whether `orders o`, joined as [`RENEWAL_TABLES`], is of a subscription
/// that Stripe may charge again. Stripe tells of a subscription only when
/// it changes, so one it has said nothing of is running.
pub(crate) const RENEWS: &str =
    "o.subscription IS NOT NULL AND COALESCE(s.state, 'active') <> 'ended'";

/// Whether a stray payment (`sp`) names a subscription Stripe may
/// charge again and no order began. An extra invoice for an order's
/// subscription is stray, but does not make the subscription stray.
pub(crate) const STRAY_NEEDS_CANCELLATION: &str = "sp.subscription IS NOT NULL
     AND NOT EXISTS (SELECT 1 FROM orders o
                     WHERE o.subscription = sp.subscription AND o.renewal_of IS NULL)
     AND NOT EXISTS (SELECT 1 FROM stripe_subscriptions s
                     WHERE s.subscription = sp.subscription AND s.state = 'ended')";

/// An order's row as SQLite gives it.
pub(crate) struct OrderRow {
    id: String,
    user: String,
    terms: TermsRow,
    created_at: i64,
    paid_at: Option<i64>,
    state: String,
    review_reason: Option<String>,
    renewal_of: Option<String>,
    granted: Option<i64>,
    pulled_through: i64,
    refunded: i64,
    refunded_in_full: bool,
    disputed: bool,
    superseded: bool,
    received_amount: Option<i64>,
    received_currency: Option<String>,
}

/// An order's terms as SQLite gives them.
pub(crate) struct TermsRow {
    plan: String,
    kind: String,
    days: i64,
    traffic_bytes: i64,
    amount: i64,
    currency: String,
    payment_link_id: String,
    renewal_amount: Option<i64>,
    periods: Option<i64>,
}

/// Reads the columns of [`ORDER_COLUMNS`].
pub(crate) fn order_row(row: &Row<'_>) -> rusqlite::Result<OrderRow> {
    Ok(OrderRow {
        id: row.get(0)?,
        user: row.get(1)?,
        terms: terms_row(row, 2)?,
        created_at: row.get(AFTER_TERMS)?,
        paid_at: row.get(AFTER_TERMS + 1)?,
        state: row.get(AFTER_TERMS + 2)?,
        review_reason: row.get(AFTER_TERMS + 3)?,
        renewal_of: row.get(AFTER_TERMS + 4)?,
        granted: row.get(AFTER_TERMS + 5)?,
        pulled_through: row.get(AFTER_TERMS + 6)?,
        refunded: row.get(AFTER_TERMS + 7)?,
        refunded_in_full: row.get(AFTER_TERMS + 8)?,
        disputed: row.get(AFTER_TERMS + 9)?,
        superseded: row.get(AFTER_TERMS + 10)?,
        received_amount: row.get(AFTER_TERMS + 11)?,
        received_currency: row.get(AFTER_TERMS + 12)?,
    })
}

/// Reads an order's columns of terms ([`TERMS`]), the first at `from`.
pub(crate) fn terms_row(row: &Row<'_>, from: usize) -> rusqlite::Result<TermsRow> {
    Ok(TermsRow {
        plan: row.get(from)?,
        kind: row.get(from + 1)?,
        days: row.get(from + 2)?,
        traffic_bytes: row.get(from + 3)?,
        amount: row.get(from + 4)?,
        currency: row.get(from + 5)?,
        payment_link_id: row.get(from + 6)?,
        renewal_amount: row.get(from + 7)?,
        periods: row.get(from + 8)?,
    })
}

impl TermsRow {
    /// The terms, checked.
    pub(crate) fn checked(self) -> Result<OrderTerms, StoreError> {
        let invalid = |what: &'static str, text: &str| corrupt(what, format!("{text:?}"));
        Ok(OrderTerms {
            plan: PlanId::parse(&self.plan).ok_or_else(|| invalid("order's plan", &self.plan))?,
            kind: PlanKind::parse(&self.kind)
                .ok_or_else(|| invalid("order's plan kind", &self.kind))?,
            days: u32::try_from(self.days)
                .map_err(|_| invalid("order's days", &self.days.to_string()))?,
            traffic_bytes: count_from_sql(self.traffic_bytes, "order's traffic")?,
            amount: count_from_sql(self.amount, "order's amount")?,
            currency: Currency::parse(&self.currency)
                .ok_or_else(|| invalid("order's currency", &self.currency))?,
            sold: sold_from_sql(self.payment_link_id, self.renewal_amount, self.periods)?,
        })
    }
}

/// How an order is sold, from its page and what its renewals cost: an
/// introductory order has both of those, and any other neither.
fn sold_from_sql(
    page: String,
    renewal_amount: Option<i64>,
    periods: Option<i64>,
) -> Result<Sold, StoreError> {
    match (page.as_str(), renewal_amount, periods) {
        (INTRODUCTORY_PAGE, Some(renewal_amount), Some(periods)) => {
            Ok(Sold::Introductory(Commitment {
                renewal_amount: count_from_sql(renewal_amount, "order's renewal amount")?,
                periods: u32::try_from(periods)
                    .map_err(|_| corrupt("order's periods", periods.to_string()))?,
            }))
        }
        (link, None, None) if link != INTRODUCTORY_PAGE => Ok(Sold::OnLink(page)),
        _ => Err(corrupt("order's payment page", format!("{page:?}"))),
    }
}

impl OrderRow {
    /// The order, checked.
    pub(crate) fn checked(self) -> Result<Order, StoreError> {
        let progress = match (self.state.as_str(), self.review_reason.as_deref()) {
            ("pending", None) if self.superseded => Progress::Superseded,
            ("pending", None) => Progress::Pending,
            ("paid", None) => match self.granted {
                Some(seq) => Progress::Granted {
                    pulled: seq <= self.pulled_through,
                },
                None if self.refunded_in_full || self.disputed => Progress::Returned,
                None => Progress::Checking,
            },
            ("review", Some(reason)) => Progress::Review(
                ReviewReason::parse(reason)
                    .ok_or_else(|| corrupt("order's review reason", format!("{reason:?}")))?,
            ),
            (state, _) => return Err(corrupt("order's state", format!("{state:?}"))),
        };
        Ok(Order {
            id: order_from_sql(&self.id)?,
            user: user_from_sql(&self.user)?,
            terms: self.terms.checked()?,
            received_amount: self
                .received_amount
                .map(|v| count_from_sql(v, "received amount"))
                .transpose()?,
            received_currency: self
                .received_currency
                .as_deref()
                .map(|v| {
                    Currency::parse(v).ok_or_else(|| corrupt("received currency", v.to_owned()))
                })
                .transpose()?,
            created_at: time_from_sql(self.created_at, "order's time")?,
            paid_at: self
                .paid_at
                .map(|secs| time_from_sql(secs, "order's payment time"))
                .transpose()?,
            progress,
            refunded: count_from_sql(self.refunded, "refunded amount")?,
            refunded_in_full: self.refunded_in_full,
            disputed: self.disputed,
            renewal_of: self.renewal_of.as_deref().map(order_from_sql).transpose()?,
        })
    }
}

/// An order's terms as its row's columns ([`TERMS`]).
pub(crate) struct TermsColumns<'a> {
    pub(crate) plan: &'a str,
    pub(crate) kind: &'static str,
    pub(crate) days: i64,
    pub(crate) traffic_bytes: i64,
    pub(crate) amount: i64,
    pub(crate) currency: &'static str,
    pub(crate) page: &'a str,
    pub(crate) renewal_amount: Option<i64>,
    pub(crate) periods: Option<i64>,
}

/// `terms` as the columns of an order's row.
pub(crate) fn terms_to_sql(terms: &OrderTerms) -> Result<TermsColumns<'_>, StoreError> {
    let (page, renewal_amount, periods) = match &terms.sold {
        Sold::OnLink(link) => (link.as_str(), None, None),
        Sold::Introductory(commitment) => (
            INTRODUCTORY_PAGE,
            Some(count_to_sql(
                commitment.renewal_amount,
                "order's renewal amount",
            )?),
            Some(i64::from(commitment.periods)),
        ),
    };
    Ok(TermsColumns {
        plan: terms.plan.as_str(),
        kind: terms.kind.as_str(),
        days: i64::from(terms.days),
        traffic_bytes: count_to_sql(terms.traffic_bytes, "order's traffic")?,
        amount: count_to_sql(terms.amount, "order's amount")?,
        currency: terms.currency.as_str(),
        page,
        renewal_amount,
        periods,
    })
}

/// Whether `account` has a subscription that Stripe may charge again.
pub(crate) fn renewing(conn: &Connection, account: AccountId) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM {RENEWAL_TABLES}
                 WHERE o.account_id = ?1 AND {RENEWS})"
        ),
        [account.0],
        |row| row.get(0),
    )?)
}

impl Store {
    /// Places an order on `terms` for the account signed in with the
    /// session whose token has `session`, and gives its id: `fresh`, or
    /// that of the account's unpaid order for the same plan if it stands
    /// on the same terms for the same Mooring user. An unpaid order on
    /// other terms stays in the history, closed for new checkouts.
    pub fn place_order(
        &mut self,
        session: &TokenDigest,
        terms: &OrderTerms,
        fresh: OrderId,
        now: UnixTime,
    ) -> Result<OrderId, OrderError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(account) = session_account_id(&tx, session, now)? else {
            return Err(OrderError::SignedOut);
        };
        let user: Option<String> = tx
            .query_row(
                "SELECT mooring_user FROM bindings WHERE account_id = ?1",
                [account.0],
                |row| row.get(0),
            )
            .optional()?;
        let Some(user) = user else {
            return Err(OrderError::Unbound);
        };
        if terms.kind.renews() && renewing(&tx, account)? {
            return Err(OrderError::Renewing);
        }
        if terms.commitment().is_some() && !first_subscription(&tx, &user)? {
            return Err(OrderError::NotFirst);
        }
        let unpaid = tx
            .query_row(
                &format!(
                    "SELECT id, mooring_user, {TERMS}
                     FROM orders WHERE account_id = ?1 AND plan = ?2 AND state = 'pending' AND superseded = 0"
                ),
                params![account.0, terms.plan.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        terms_row(row, 2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, placed_for, placed_on)) = unpaid {
            if placed_for == user && placed_on.checked()? == *terms {
                return Ok(order_from_sql(&id)?);
            }
            tx.execute("UPDATE orders SET superseded = 1 WHERE id = ?1", [&id])?;
        }
        let columns = terms_to_sql(terms)?;
        tx.execute(
            &format!(
                "INSERT INTO orders (id, account_id, mooring_user, {TERMS}, created_at, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'pending')"
            ),
            params![
                fresh.as_str(),
                account.0,
                user,
                columns.plan,
                columns.kind,
                columns.days,
                columns.traffic_bytes,
                columns.amount,
                columns.currency,
                columns.page,
                columns.renewal_amount,
                columns.periods,
                time_to_sql(now),
            ],
        )?;
        tx.commit()?;
        Ok(fresh)
    }

    /// The `limit` newest orders of `account`, newest first.
    pub fn orders_of(&self, account: AccountId, limit: u32) -> Result<Vec<Order>, StoreError> {
        let rows: Vec<OrderRow> = self
            .conn
            .prepare(&format!(
                "SELECT {ORDER_COLUMNS} FROM {ORDER_TABLES} WHERE o.account_id = ?1
                 ORDER BY o.created_at DESC, o.id LIMIT ?2"
            ))?
            .query_map(params![account.0, limit], order_row)?
            .collect::<Result<_, _>>()?;
        rows.into_iter().map(OrderRow::checked).collect()
    }

    /// The order `id`, if it is one of `account`'s.
    pub fn order_of(&self, account: AccountId, id: &OrderId) -> Result<Option<Order>, StoreError> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {ORDER_COLUMNS} FROM {ORDER_TABLES}
                     WHERE o.account_id = ?1 AND o.id = ?2"
                ),
                params![account.0, id.as_str()],
                order_row,
            )
            .optional()?
            .map(OrderRow::checked)
            .transpose()
    }

    /// The subscriptions of `account` that Stripe may charge again, oldest
    /// first.
    pub fn renewals_of(&self, account: AccountId) -> Result<Vec<AutoRenewal>, StoreError> {
        self.account_subscriptions(account, false)
    }

    /// The account's billing history, independent of its current service binding.
    pub fn billing_subscriptions(
        &self,
        account: AccountId,
    ) -> Result<Vec<AutoRenewal>, StoreError> {
        self.account_subscriptions(account, true)
    }

    fn account_subscriptions(
        &self,
        account: AccountId,
        include_ended: bool,
    ) -> Result<Vec<AutoRenewal>, StoreError> {
        let rows: Vec<(String, String, String, bool, TermsRow)> = self
            .conn
            .prepare(&format!(
                "SELECT o.id, COALESCE(s.state, 'active'), o.subscription,
                        EXISTS(SELECT 1 FROM checkouts c WHERE c.order_id=o.id AND c.session=o.session), {}
                 FROM {RENEWAL_TABLES}
                 WHERE o.account_id = ?1 AND o.renewal_of IS NULL AND o.subscription IS NOT NULL
                   AND (?2 OR {RENEWS})
                 ORDER BY o.created_at, o.id",
                qualified_terms("o")
            ))?
            .query_map(params![account.0, include_ended], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, terms_row(row, 4)?))
            })?
            .collect::<Result<_, _>>()?;
        rows.into_iter()
            .map(|(id, state, subscription, portal_checkout, terms)| {
                let terms = terms.checked()?;
                let commitment = terms.commitment();
                Ok(AutoRenewal {
                    order: order_from_sql(&id)?,
                    plan: terms.plan,
                    portal_checkout,
                    state: renewal_from_sql(&state)?,
                    held: commitment
                        .map(|commitment| held(&self.conn, &subscription, commitment))
                        .transpose()?,
                })
            })
            .collect()
    }
}

/// [`TERMS`] as the columns of the table `alias`.
pub(crate) fn qualified_terms(alias: &str) -> String {
    TERMS
        .split(',')
        .map(|column| format!("{alias}.{}", column.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A subscription's state read back.
pub(crate) fn renewal_from_sql(text: &str) -> Result<Renewal, StoreError> {
    Renewal::parse(text).ok_or_else(|| corrupt("subscription state", format!("{text:?}")))
}
