//! Ordering a plan, and an order's page.
//!
//! An order is placed for the signed-in account alone, as the store finds
//! it in the writing transaction; no address or form names an account.
//! The form names only a plan, by the id the catalogue gives it, and the
//! order takes its terms from the catalogue, never from the form. An
//! order's page is its owner's: anyone else's request for it is answered
//! as for an order that does not exist.
//!
//! Paying happens on Stripe's site. For a plan sold on a Payment Link the
//! page links there: the payment page is the operator's, the same for
//! everyone. An order of the introductory offer is paid on a checkout the
//! portal opens for it alone: the page sends a form to the order's own
//! address, which opens it and sends the browser on to it
//! (`crate::introductory`).

use askama::Template;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use portal_core::payment::{OrderId, OrderTerms};
use portal_store::{OrderError, StoreError};
use serde::Deserialize;

use super::auth::NoFields;
use super::{Chrome, Page, PageContext, PageQuery, login_first, render, see_other, see_stripe};
use crate::error::{AppError, chain};
use crate::introductory::{Opened, SaleError, open_checkout};
use crate::security::csrf::VerifiedForm;
use crate::security::session::presented_token;
use crate::state::AppState;
use crate::view::{OrderView, PayAction};

/// Where an order's page is: `/subscription/orders/<id>`.
const ORDER_PREFIX: &str = "/subscription/orders/";

crate::pages::page_templates!(OrderPage);

#[derive(Template)]
#[template(path = "order.html")]
struct OrderPage {
    chrome: Chrome,
    notice: Option<&'static str>,
    order: OrderView,
    pay: PayAction,
    test_mode: bool,
}

/// The order form: the plan, by its id.
#[derive(Debug, Deserialize)]
pub(crate) struct OrderForm {
    plan: String,
}

/// A one-off message on an order's page after a redirect, named by the
/// redirect itself.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OrderNotice {
    /// Stripe could not open the order's checkout.
    CheckoutFailed,
    /// The order's checkout is paid, and Stripe has yet to tell the
    /// portal.
    CheckoutPaid,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OrderQuery {
    notice: Option<OrderNotice>,
}

/// `POST /subscription/orders`: places an order for the plan the form
/// names, or gives the account's unpaid order for it, and shows it.
pub(crate) async fn place(
    State(state): State<AppState>,
    headers: HeaderMap,
    VerifiedForm(form): VerifiedForm<OrderForm>,
) -> Result<Response, AppError> {
    let payments = state.selling()?;
    let Some(session) = presented_token(&headers) else {
        return Ok(login_first(Page::Subscription));
    };
    let catalogue = payments.catalogue();
    let terms = match (catalogue.plan(&form.plan), catalogue.introductory()) {
        (Some(plan), _) => OrderTerms::of(plan),
        (None, Some(offer)) if offer.id.as_str() == form.plan => OrderTerms::introductory(offer),
        (None, _) => return Ok(see_other("/subscription?notice=plan_gone")),
    };
    let session = session.digest();
    let fresh = OrderId::generate().map_err(AppError::internal)?;
    let now = state.now()?;
    let placed = state
        .database()
        .run(move |store| store.place_order(&session, &terms, fresh, now))
        .await?;
    match placed {
        Ok(order) => Ok(see_other(&format!("{ORDER_PREFIX}{order}"))),
        Err(OrderError::SignedOut) => Ok(login_first(Page::Subscription)),
        Err(OrderError::Unbound) => Ok(see_other("/subscription?notice=order_unbound")),
        Err(OrderError::Renewing) => Ok(see_other("/subscription?notice=order_renewing")),
        Err(OrderError::NotFirst) => Ok(see_other("/subscription?notice=order_not_first")),
        Err(OrderError::Store(error)) => Err(AppError::internal(error)),
    }
}

/// `GET /subscription/orders/<id>`: the signed-in account's order, with
/// the way to pay it while it is unpaid.
pub(crate) async fn show(
    State(state): State<AppState>,
    ctx: PageContext,
    id: Result<Path<String>, PathRejection>,
    PageQuery(query): PageQuery<OrderQuery>,
) -> Result<Response, AppError> {
    let payments = state.selling()?;
    let Some(account) = &ctx.account else {
        return Ok(login_first(Page::Subscription));
    };
    let Some(id) = id.ok().and_then(|Path(text)| OrderId::parse(&text).ok()) else {
        return Err(AppError::NotFound);
    };
    let account = account.id;
    let (order, binding, introductory_open) = state
        .database()
        .run(move |store| -> Result<_, StoreError> {
            Ok((
                store.order_of(account, &id)?,
                store.binding(account)?,
                store.introductory_open(account)?,
            ))
        })
        .await?
        .map_err(AppError::internal)?;
    let Some(order) = order else {
        return Err(AppError::NotFound);
    };
    let catalogue = payments.catalogue();
    let t = ctx.t();
    render(&OrderPage {
        notice: query.notice.map(|notice| match notice {
            OrderNotice::CheckoutFailed => t.pay.notice_checkout_failed,
            OrderNotice::CheckoutPaid => t.pay.notice_checkout_paid,
        }),
        pay: PayAction::of(
            &order,
            catalogue,
            binding.as_ref().map(|binding| &binding.user),
            introductory_open,
            ctx.lang,
        ),
        order: OrderView::of(&order, t),
        test_mode: !catalogue.livemode(),
        // Switching the language would leave the order for the
        // subscription page.
        chrome: ctx.chrome(Page::Subscription).without_language_switch(),
    })
}

/// `POST /subscription/orders/<id>`: sends the signed-in account on to pay
/// its order of the introductory offer, on the checkout the portal opens
/// for it at Stripe. What cannot be paid is shown on the order's page,
/// with why; a failure at Stripe is logged and told there too.
pub(crate) async fn checkout(
    State(state): State<AppState>,
    ctx: PageContext,
    id: Result<Path<String>, PathRejection>,
    VerifiedForm(_): VerifiedForm<NoFields>,
) -> Result<Response, AppError> {
    let Some(account) = &ctx.account else {
        return Ok(login_first(Page::Subscription));
    };
    let Some(id) = id.ok().and_then(|Path(text)| OrderId::parse(&text).ok()) else {
        return Err(AppError::NotFound);
    };
    let page = format!("{ORDER_PREFIX}{id}");
    match open_checkout(&state, account.id, id, ctx.lang).await {
        Ok(Opened::Page(checkout)) => see_stripe(&checkout),
        Ok(Opened::Paid) => Ok(see_other(&format!("{page}?notice=checkout_paid"))),
        Ok(Opened::Closed) => Ok(see_other(&page)),
        Err(SaleError::App(error)) => Err(error),
        Err(error) => {
            tracing::error!(order = %id, error = %chain(&error), "opening a checkout at Stripe failed");
            Ok(see_other(&format!("{page}?notice=checkout_failed")))
        }
    }
}
