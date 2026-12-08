//! The subscription page, and the way from it to Stripe's page for a
//! subscription to the introductory offer.

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use portal_store::{StoreError, Subscription};
use serde::Deserialize;

use super::{Chrome, Page, PageContext, PageQuery, login_first, render, see_other, see_stripe};
use crate::error::{AppError, chain};
use crate::introductory::{SaleError, open_billing};
use crate::security::csrf::VerifiedForm;
use crate::state::AppState;
use crate::view::{BillingView, CfmPanel, Manage, ShopView, SubscriptionView};
use portal_core::payment::OrderId;
use portal_core::payment::stripe::Renewal;

/// How many of the account's orders the page lists: the newest.
const ORDERS_SHOWN: u32 = 12;

crate::pages::page_templates!(SubscriptionPage);

#[derive(Template)]
#[template(path = "subscription.html")]
struct SubscriptionPage {
    chrome: Chrome,
    notice: Option<&'static str>,
    view: SubscriptionView,
    /// For a bound account.
    cfm: Option<CfmPanel>,
    /// For a bound account, once the portal sells anything.
    shop: Option<ShopView>,
    billing: Option<BillingView>,
}

/// A one-off message after a redirect, named by the redirect itself.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Notice {
    LinkRevoked,
    LinkUnavailable,
    OrderUnbound,
    OrderRenewing,
    OrderNotFirst,
    PlanGone,
    ManageFailed,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SubscriptionQuery {
    notice: Option<Notice>,
    order: Option<String>,
}

/// `GET /subscription`: the signed-in account's own subscription and how
/// to get its CFM profile. The account comes from the session alone; no
/// address or form names one.
pub(crate) async fn subscription(
    State(state): State<AppState>,
    ctx: PageContext,
    PageQuery(query): PageQuery<SubscriptionQuery>,
) -> Result<Response, AppError> {
    let Some(account) = &ctx.account else {
        return Ok(login_first(Page::Subscription));
    };
    if let Some(reference) = query.order.filter(|id| !id.trim().is_empty()) {
        let order = OrderId::parse(reference.trim()).map_err(|_| AppError::NotFound)?;
        return Ok(see_other(&format!("/subscription/orders/{order}")));
    }
    let id = account.id;
    let now = state.now()?;
    let selling = state.payments().is_some();
    let (subscription, delivery, orders, subscriptions, introductory_open) = state
        .database()
        .run(move |store| -> Result<_, StoreError> {
            let subscription = store.subscription(id)?;
            let introductory_open = selling
                && matches!(subscription, Subscription::Bound { .. })
                && store.introductory_open(id)?;
            Ok((
                subscription,
                store.cfm_delivery(id)?,
                store.orders_of(id, ORDERS_SHOWN)?,
                store.billing_subscriptions(id)?,
                introductory_open,
            ))
        })
        .await?
        .map_err(AppError::internal)?;
    let t = ctx.t();
    let catalogue = state.payments().map(|payments| payments.catalogue());
    let billing = BillingView::of(catalogue, &orders, &subscriptions, t);
    let (cfm, shop) = match &subscription {
        Subscription::Unbound => (None, None),
        Subscription::Bound { .. } => (
            Some(CfmPanel::of(delivery, t)),
            catalogue.map(|catalogue| {
                ShopView::of(
                    catalogue,
                    subscriptions.iter().any(|s| s.state != Renewal::Ended),
                    introductory_open,
                    t,
                )
            }),
        ),
    };
    render(&SubscriptionPage {
        notice: query.notice.and_then(|notice| match notice {
            Notice::LinkRevoked => Some(t.cfm.link_revoked),
            Notice::LinkUnavailable => Some(t.cfm.link_unavailable),
            // Where nothing is sold, nothing is said of ordering.
            Notice::OrderUnbound => selling.then_some(t.pay.notice_unbound),
            Notice::OrderRenewing => selling.then_some(t.pay.auto_blocked),
            Notice::OrderNotFirst => selling.then_some(t.pay.notice_not_first),
            Notice::PlanGone => selling.then_some(t.pay.notice_plan_gone),
            Notice::ManageFailed => selling.then_some(t.pay.notice_manage_failed),
        }),
        view: SubscriptionView::of(&subscription, now, t),
        cfm,
        shop,
        billing,
        chrome: ctx.chrome(Page::Subscription),
    })
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManageForm {
    order: Option<String>,
}

/// `POST /subscription/manage`: sends the signed-in account's subscriber
/// to the introductory offer on to the page of Stripe's customer portal
/// the portal opens for them. An account with no such subscription is sent
/// back to the subscription page; a failure at Stripe is logged and told
/// there.
pub(crate) async fn manage(
    State(state): State<AppState>,
    ctx: PageContext,
    VerifiedForm(form): VerifiedForm<ManageForm>,
) -> Result<Response, AppError> {
    let Some(account) = &ctx.account else {
        return Ok(login_first(Page::Subscription));
    };
    let order = match form.order {
        Some(value) => Some(OrderId::parse(&value).map_err(|_| AppError::NotFound)?),
        None => None,
    };
    match open_billing(&state, account.id, order, ctx.lang).await {
        Ok(Some(page)) => see_stripe(&page),
        Ok(None) => Ok(see_other("/subscription")),
        Err(SaleError::App(error)) => Err(error),
        Err(error) => {
            tracing::error!(error = %chain(&error), "opening the customer portal at Stripe failed");
            Ok(see_other("/subscription?notice=manage_failed"))
        }
    }
}
