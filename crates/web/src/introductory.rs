//! Selling the introductory offer (`docs/payments.md`, section 2.10): the
//! portal opens at Stripe the checkout an order of the offer is paid on,
//! and the session of Stripe's customer portal in which a subscriber to
//! it changes their card, sees their invoices and, once every period they
//! are held to is paid, cancels.
//!
//! Each step asks Stripe where things stand rather than trust what the
//! portal last heard: a checkout may have been paid, or closed at Stripe,
//! since the portal opened it. Checkouts are opened one at a time, and an
//! order's open checkout is closed before another is opened for it, so
//! that no order ever has two that could be paid: each would begin a
//! subscription at the offer's price. One that charges other than the
//! offer says is closed at once, and so is one whose order is no longer
//! to be paid.
//!
//! The offer holds its subscriber to its periods because Stripe's
//! customer portal, under its default configuration, lets them neither
//! cancel nor change their subscription. The portal reads that
//! configuration before it opens a checkout, and before it opens the
//! customer portal under it, and does neither while it lets them.

use std::sync::Arc;

use portal_core::payment::stripe::StripeId;
use portal_core::payment::stripe::api::{
    self, ApiError, Checkout, CheckoutRequest, CheckoutState, Locale, Reply, Request, StripePage,
    Transport,
};
use portal_core::payment::{Currency, OrderId};
use portal_core::time::UnixTime;
use portal_store::{AccountId, StoreError};

use crate::error::AppError;
use crate::i18n::Lang;
use crate::state::AppState;
use crate::view::{PayAction, checkout_terms};

/// How long a checkout the portal opens stays open, in seconds: half an
/// hour longer than the least Stripe allows.
const CHECKOUT_OPEN_SECS: u64 = 3_600;
/// A checkout with less time left than this, in seconds, is closed and
/// another opened in its place, so that its payer is not cut off while
/// paying.
const CHECKOUT_LEAST_LEFT_SECS: u64 = 1_200;

/// What came of a request to pay an order of the offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Opened {
    /// The order's checkout is open at this page.
    Page(StripePage),
    /// The order's checkout has been paid, and Stripe has yet to tell the
    /// portal.
    Paid,
    /// The order is not one to pay: it is paid, it no longer stands, or
    /// its account may no longer take the offer. Its page says which.
    Closed,
}

/// Why a page at Stripe could not be opened.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SaleError {
    /// Stripe failed, or refused, the call.
    #[error(transparent)]
    Stripe(#[from] ApiError),
    /// Stripe's answer does not fit the call: what is wrong, in fixed
    /// text.
    #[error("{0}")]
    Unexpected(&'static str),
    /// The default configuration of Stripe's customer portal lets a
    /// subscriber cancel or change their subscription, or there is none.
    #[error(
        "the customer portal's default configuration at Stripe lets a subscriber cancel or \
         change their subscription, or there is none, so the introductory offer's periods \
         could not be held to: no checkout of it is opened, and no customer portal under that \
         configuration, until it lets them do neither (docs/payments.md, section 3.1, step 3)"
    )]
    Unheld,
    /// The checkout Stripe opened charges other than the offer says: the
    /// price or coupon the catalogue names is not the offer's at Stripe.
    /// The portal closed it, unless `closing` says how that failed too.
    #[error(
        "the checkout Stripe opened charges {now:?} now and {each:?} a period in {currency:?}, \
         where the offer charges {offered_now} and then {offered_each}: the catalogue's price \
         or coupon is not the offer's at Stripe; {}",
        closed(.closing.as_deref())
    )]
    Mispriced {
        /// What it charges now.
        now: Option<u64>,
        /// What it charges each period.
        each: Option<u64>,
        /// In what.
        currency: Option<Currency>,
        /// What the offer charges for its first period.
        offered_now: u64,
        /// What the offer charges for each later period.
        offered_each: u64,
        /// How closing it failed, if it did.
        closing: Option<Box<SaleError>>,
    },
    /// The portal failed.
    #[error(transparent)]
    App(#[from] AppError),
}

/// The order `order` of `account` paid on a checkout at Stripe, its page
/// in the language `lang`: the one the portal opened for it if it is still
/// open long enough, or a new one.
pub(crate) async fn open_checkout(
    state: &AppState,
    account: AccountId,
    order: OrderId,
    lang: Lang,
) -> Result<Opened, SaleError> {
    let payments = state.selling()?;
    let (offer, stripe) = payments.introductory().ok_or(AppError::NotFound)?;
    // Of two requests for one order, the second waits, and then finds the
    // checkout the first opened.
    let _turn = state.checkout_turn().lock().await;
    let (found, binding, open, opened) = state
        .database()
        .run(move |store| -> Result<_, StoreError> {
            Ok((
                store.order_of(account, &order)?,
                store.binding(account)?,
                store.introductory_open(account)?,
                store.opened_checkout(account, &order)?,
            ))
        })
        .await?
        .map_err(AppError::internal)?;
    let found = found.ok_or(AppError::NotFound)?;
    let pay = PayAction::of(
        &found,
        payments.catalogue(),
        binding.as_ref().map(|binding| &binding.user),
        open,
        lang,
    );
    if !matches!(pay, PayAction::Checkout(_)) {
        // A checkout opened for it while it was to be paid this way is
        // closed: a page of it left open in a browser could still take a
        // payment the portal would no longer take.
        if let Some(session) = opened {
            close(stripe, &session).await?;
        }
        return Ok(Opened::Closed);
    }
    let now = state.now()?;
    if let Some(session) = opened {
        match before(stripe, &session, now).await? {
            Before::Open(page) => {
                return deliver_checkout(state, stripe, account, order, session, page).await;
            }
            Before::Paid => return Ok(Opened::Paid),
            Before::Closed => {}
        }
    }
    if !default_holds(stripe).await? {
        return Err(SaleError::Unheld);
    }
    let expires_at = now
        .checked_add_secs(CHECKOUT_OPEN_SECS)
        .map_err(AppError::internal)?;
    let return_url = format!("{}/subscription/orders/{order}", state.config().origin);
    let terms = checkout_terms(offer, lang.strings());
    let request = CheckoutRequest {
        order: &order,
        offer,
        return_url: &return_url,
        locale: locale(lang),
        expires_at,
        terms: &terms,
    }
    .request();
    let checkout = read(stripe, request).await?;
    if !checkout.charges_as_offered(offer) {
        // Nothing is paid on a checkout that charges other than offered.
        let closing = match checkout.state {
            CheckoutState::Open => expire(stripe, &checkout.id).await.err().map(Box::new),
            _ => None,
        };
        return Err(SaleError::Mispriced {
            now: checkout.amount_total,
            each: checkout.amount_subtotal,
            currency: checkout.currency,
            offered_now: offer.first_amount,
            offered_each: offer.renewal_amount,
            closing,
        });
    }
    let (CheckoutState::Open, Some(page)) = (checkout.state, checkout.page) else {
        return Err(SaleError::Unexpected(
            "the checkout Stripe opened is not open",
        ));
    };
    deliver_checkout(state, stripe, account, order, checkout.id, page).await
}

/// Check that the order still accepts this checkout after the call to Stripe.
async fn deliver_checkout(
    state: &AppState,
    stripe: &Arc<dyn Transport>,
    account: AccountId,
    order: OrderId,
    session: StripeId,
    page: StripePage,
) -> Result<Opened, SaleError> {
    let kept = session.clone();
    let recorded = state
        .database()
        .run(move |store| store.record_checkout(account, &order, &kept))
        .await?
        .map_err(AppError::internal)?;
    if !recorded {
        // Terms, binding or eligibility changed during the provider call.
        expire(stripe, &session).await?;
        return Ok(Opened::Closed);
    }
    Ok(Opened::Page(page))
}

/// Where the checkout an order had stands now.
enum Before {
    /// It is open, long enough to be paid, at this page.
    Open(StripePage),
    /// It has been paid.
    Paid,
    /// It can no longer be paid: another may be opened.
    Closed,
}

/// What a checkout is in when Stripe names a state the portal does not
/// know.
const UNKNOWN_STATE: &str = "Stripe tells of a checkout in a state the portal does not know";

/// Where the checkout `session` stands at `now`, closing it if it is open
/// but about to close by itself.
async fn before(
    stripe: &Arc<dyn Transport>,
    session: &StripeId,
    now: UnixTime,
) -> Result<Before, SaleError> {
    let checkout = read(stripe, api::checkout_state(session)).await?;
    match checkout.state {
        CheckoutState::Open => {}
        CheckoutState::Complete => return Ok(Before::Paid),
        CheckoutState::Expired => return Ok(Before::Closed),
        CheckoutState::Other => return Err(SaleError::Unexpected(UNKNOWN_STATE)),
    }
    if checkout.expires_at.secs_since(now) >= CHECKOUT_LEAST_LEFT_SECS {
        return open_page(checkout).map(Before::Open);
    }
    expire(stripe, session).await
}

/// Closes the checkout `session` if it is open, whatever time it has
/// left.
async fn close(stripe: &Arc<dyn Transport>, session: &StripeId) -> Result<(), SaleError> {
    match read(stripe, api::checkout_state(session)).await?.state {
        CheckoutState::Open => expire(stripe, session).await.map(drop),
        CheckoutState::Complete | CheckoutState::Expired => Ok(()),
        CheckoutState::Other => Err(SaleError::Unexpected(UNKNOWN_STATE)),
    }
}

/// Closes the open checkout `session`; where it then stands: closed, or
/// paid if it was paid since it was read.
async fn expire(stripe: &Arc<dyn Transport>, session: &StripeId) -> Result<Before, SaleError> {
    match read(stripe, api::expire_checkout(session)).await {
        Ok(closed) if closed.state == CheckoutState::Expired => Ok(Before::Closed),
        Ok(_) => Err(SaleError::Unexpected(
            "a checkout the portal closed is still not closed",
        )),
        // Stripe closes only an open checkout: it may have been paid, or
        // have closed by itself, since it was asked after.
        Err(SaleError::Stripe(ApiError::Refused(_))) => {
            match read(stripe, api::checkout_state(session)).await?.state {
                CheckoutState::Complete => Ok(Before::Paid),
                CheckoutState::Expired => Ok(Before::Closed),
                CheckoutState::Open | CheckoutState::Other => Err(SaleError::Unexpected(
                    "Stripe refused to close a checkout that it says is not closed",
                )),
            }
        }
        Err(error) => Err(error),
    }
}

/// What [`SaleError::Mispriced`] says of closing the checkout: that it was
/// closed, or how closing it failed.
fn closed(closing: Option<&SaleError>) -> String {
    match closing {
        None => "it was closed".to_owned(),
        Some(error) => format!(
            "closing it failed as well ({error}); it closes by itself within the hour, and its \
             page went to no one"
        ),
    }
}

/// Whether the default configuration of Stripe's customer portal holds a
/// subscriber to their subscription: it lets them neither cancel nor
/// change it.
async fn default_holds(stripe: &Arc<dyn Transport>) -> Result<bool, SaleError> {
    let reply = send(stripe, api::default_configuration()).await?;
    Ok(api::read_default_holds(&reply)?)
}

/// The page of `checkout`, which Stripe says is open.
fn open_page(checkout: Checkout) -> Result<StripePage, SaleError> {
    checkout
        .page
        .ok_or(SaleError::Unexpected("an open checkout has no page"))
}

/// The page of Stripe's customer portal where the subscriber to the offer
/// that `account` is manages their subscription, in the language `lang`,
/// if `account` has one that Stripe may charge again. While they are held
/// to the offer's periods, it lets them change their card and see their
/// invoices; once every one is paid, cancel as well.
pub(crate) async fn open_billing(
    state: &AppState,
    account: AccountId,
    order: Option<OrderId>,
    lang: Lang,
) -> Result<Option<StripePage>, SaleError> {
    let payments = state.selling()?;
    let (offer, stripe) = payments.introductory().ok_or(AppError::NotFound)?;
    let committed = state
        .database()
        .run(move |store| store.committed_subscription_for(account, order.as_ref()))
        .await?
        .map_err(AppError::internal)?;
    let Some(committed) = committed else {
        return Ok(None);
    };
    let configuration = if committed.held.served() {
        Some(&offer.cancel_configuration)
    } else if default_holds(stripe).await? {
        None
    } else {
        return Err(SaleError::Unheld);
    };
    // The customer Stripe made for its payer is asked for, not kept.
    let began = read(stripe, api::checkout_state(&committed.began_with)).await?;
    let customer = began.customer.ok_or(SaleError::Unexpected(
        "the checkout that began a subscription names no customer",
    ))?;
    let return_url = format!("{}/subscription", state.config().origin);
    let reply = send(
        stripe,
        api::portal_session(&customer, configuration, &return_url, locale(lang)),
    )
    .await?;
    Ok(Some(api::read_portal_session(&reply)?))
}

/// Stripe's word for the language `lang`.
const fn locale(lang: Lang) -> Locale {
    match lang {
        Lang::Zh => Locale::Zh,
        Lang::En => Locale::En,
    }
}

/// Sends `request` to Stripe and reads the checkout it answers with.
async fn read(stripe: &Arc<dyn Transport>, request: Request) -> Result<Checkout, SaleError> {
    Ok(api::read_checkout(&send(stripe, request).await?)?)
}

/// Sends `request` to Stripe, on a thread that may block as the transport
/// does.
async fn send(stripe: &Arc<dyn Transport>, request: Request) -> Result<Reply, SaleError> {
    let stripe = Arc::clone(stripe);
    let sent = tokio::task::spawn_blocking(move || stripe.send(&request))
        .await
        .map_err(AppError::internal)?;
    Ok(sent.map_err(ApiError::from)?)
}
