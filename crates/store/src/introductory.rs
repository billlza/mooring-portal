//! The introductory offer (`docs/payments.md`, section 2.10): who may take
//! it, the checkouts the portal opens at Stripe for its orders, and how far
//! its subscribers are through the periods they are held to.
//!
//! Who may take it is read from the portal's own orders: a Mooring user
//! for whom no month, paid once or renewing, was ever paid in the portal.
//! Payments made elsewhere are not known to the portal, and a user who
//! paid that way counts as never having paid (the operator's decision of
//! 2026-12-04). The orders of a deleted account go with it, and so does
//! what they said of its Mooring user.

use portal_core::payment::stripe::{Renewal, StripeId};
use portal_core::payment::{Commitment, OrderId};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};

use crate::orders::{INTRODUCTORY_PAGE, RENEWAL_TABLES, RENEWS, renewal_from_sql, renewing};
use crate::rows::{corrupt, stripe_id_from_sql};
use crate::{AccountId, Store, StoreError};

/// How far a subscriber to the introductory offer is through the periods
/// they are held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    /// The periods paid so far, the first included.
    pub paid: u32,
    /// The periods they are held to.
    pub periods: u32,
}

impl Held {
    /// Whether every period they are held to is paid, so that the
    /// subscription may be cancelled: at the end of the period it is in,
    /// which is the last they were held to if they cancel in it.
    #[must_use]
    pub const fn served(self) -> bool {
        self.paid >= self.periods
    }
}

/// An account's subscription to the introductory offer that Stripe may
/// charge again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The checkout that began it. Stripe knows its customer, for whom a
    /// session of the customer portal is opened.
    pub began_with: StripeId,
    /// How far its subscriber is through the periods they are held to.
    pub held: Held,
    /// Whether Stripe will charge for it again: never [`Renewal::Ended`].
    pub state: Renewal,
}

/// Whether no month, paid once or renewing, was ever paid in the portal
/// for the Mooring user `user`, by any account.
pub(crate) fn first_subscription(conn: &Connection, user: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM orders
             WHERE mooring_user = ?1 AND plan_kind IN ('month', 'month_auto')
               AND paid_at IS NOT NULL)",
        [user],
        |row| row.get(0),
    )?)
}

/// How far the subscriber of `subscription` is through the periods
/// `commitment` holds them to: each order of it is a period paid.
pub(crate) fn held(
    conn: &Connection,
    subscription: &str,
    commitment: Commitment,
) -> Result<Held, StoreError> {
    let paid: i64 = conn.query_row(
        "SELECT count(*) FROM orders WHERE subscription = ?1 AND paid_at IS NOT NULL",
        [subscription],
        |row| row.get(0),
    )?;
    Ok(Held {
        paid: u32::try_from(paid).map_err(|_| corrupt("periods paid", paid.to_string()))?,
        periods: commitment.periods,
    })
}

impl Store {
    /// Whether `account` may take the introductory offer: it is bound to a
    /// Mooring user for whom no month was ever paid in the portal, and has
    /// no subscription that Stripe may charge again.
    pub fn introductory_open(&self, account: AccountId) -> Result<bool, StoreError> {
        let user: Option<String> = self
            .conn
            .query_row(
                "SELECT mooring_user FROM bindings WHERE account_id = ?1",
                [account.0],
                |row| row.get(0),
            )
            .optional()?;
        match user {
            Some(user) => {
                Ok(first_subscription(&self.conn, &user)? && !renewing(&self.conn, account)?)
            }
            None => Ok(false),
        }
    }

    /// Whether a subscription bought on a Payment Link, not as the
    /// introductory offer, may still renew. Its subscriber needs a way to
    /// cancel it, which a portal selling the offer takes away: no link to
    /// the customer portal is shown, and its default configuration cannot
    /// cancel. One set to end with its period needs none.
    pub fn renewing_outside_offer(&self) -> Result<bool, StoreError> {
        Ok(self.conn.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM {RENEWAL_TABLES}
                     WHERE o.subscription IS NOT NULL
                       AND COALESCE(s.state, 'active') = 'active'
                       AND o.payment_link_id <> ?1)"
            ),
            [INTRODUCTORY_PAGE],
            |row| row.get(0),
        )?)
    }

    /// The checkout the portal opened last for `order`, if it is one of
    /// `account`'s and the portal opened one: only a payment on it is the
    /// order's. Where it stands, and its page, are Stripe's to tell.
    pub fn opened_checkout(
        &self,
        account: AccountId,
        order: &OrderId,
    ) -> Result<Option<StripeId>, StoreError> {
        let session: Option<String> = self
            .conn
            .query_row(
                "SELECT c.session FROM checkouts c
                 JOIN orders o ON o.id = c.order_id
                 WHERE o.id = ?1 AND o.account_id = ?2",
                params![order.as_str(), account.0],
                |row| row.get(0),
            )
            .optional()?;
        session.as_deref().map(stripe_id_from_sql).transpose()
    }

    /// Keeps the checkout `session` as the one the portal opened for
    /// `order`, in place of any it opened for it before; whether `order`
    /// is still an unpaid introductory order of `account`'s, which alone
    /// takes one.
    pub fn record_checkout(
        &mut self,
        account: AccountId,
        order: &OrderId,
        session: &StripeId,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let unpaid: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM orders WHERE id = ?1 AND account_id = ?2
                 AND state = 'pending' AND payment_link_id = ?3)",
            params![order.as_str(), account.0, INTRODUCTORY_PAGE],
            |row| row.get(0),
        )?;
        if unpaid {
            tx.execute(
                "INSERT INTO checkouts (order_id, session) VALUES (?1, ?2)
                 ON CONFLICT (order_id) DO UPDATE SET session = excluded.session",
                params![order.as_str(), session.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(unpaid)
    }

    /// The subscription of `account` to the introductory offer that Stripe
    /// may charge again, if it has one.
    pub fn committed_subscription(
        &self,
        account: AccountId,
    ) -> Result<Option<Committed>, StoreError> {
        let row: Option<(String, String, String, i64, i64)> = self
            .conn
            .query_row(
                &format!(
                    "SELECT o.session, o.subscription, COALESCE(s.state, 'active'),
                            o.renewal_amount, o.periods
                     FROM {RENEWAL_TABLES}
                     WHERE o.account_id = ?1 AND o.renewal_of IS NULL AND {RENEWS}
                       AND o.payment_link_id = ?2 AND o.session IS NOT NULL
                     ORDER BY o.created_at DESC, o.id LIMIT 1"
                ),
                params![account.0, INTRODUCTORY_PAGE],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((session, subscription, state, renewal_amount, periods)) = row else {
            return Ok(None);
        };
        let commitment = Commitment {
            renewal_amount: u64::try_from(renewal_amount)
                .map_err(|_| corrupt("order's renewal amount", renewal_amount.to_string()))?,
            periods: u32::try_from(periods)
                .map_err(|_| corrupt("order's periods", periods.to_string()))?,
        };
        Ok(Some(Committed {
            began_with: stripe_id_from_sql(&session)?,
            held: held(&self.conn, &subscription, commitment)?,
            state: renewal_from_sql(&state)?,
        }))
    }
}
