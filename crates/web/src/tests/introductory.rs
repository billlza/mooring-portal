//! The introductory offer: who is shown it, the checkout the portal opens
//! for an order of it and keeps one of at a time, what Stripe's failures
//! come to, and the page of Stripe's customer portal its subscribers are
//! sent to, which lets them cancel only once every period they are held
//! to is paid.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use portal_core::payment::stripe::SigningSecret;
use portal_core::payment::stripe::api::{
    Method, Reply as StripeReply, Request, Transport, TransportError,
};

use super::logs::{capture_logs, logged};
use super::paying::{FIXTURE_ORDER, SECRET, catalogue, event, introductory_catalogue, payments_on};
use super::selling::start;
use super::support::{Browser, NOW, ORIGIN_URL, TestApp};
use crate::config::{ClientIpSource, Payments};
use crate::i18n::Lang;
use crate::state::StartupError;

/// A Stripe that answers each call with the next reply scripted for it,
/// and keeps every request. A call no reply was scripted for fails as a
/// connection would.
#[derive(Debug, Default)]
struct ScriptedStripe {
    replies: Mutex<VecDeque<Result<StripeReply, TransportError>>>,
    requests: Mutex<Vec<Request>>,
}

impl ScriptedStripe {
    /// Scripts `reply` as the answer to the next call.
    fn answers(&self, reply: StripeReply) {
        self.replies.lock().unwrap().push_back(Ok(reply));
    }

    /// Scripts the next call to fail before Stripe answers.
    fn fails(&self) {
        self.replies
            .lock()
            .unwrap()
            .push_back(Err(TransportError::Failed(
                "curl: (28) Connection timed out".to_owned(),
            )));
    }

    /// The requests made since this was last asked, and none is left
    /// scripted.
    fn taken(&self) -> Vec<Request> {
        assert!(
            self.replies.lock().unwrap().is_empty(),
            "a scripted reply was not asked for"
        );
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Transport for ScriptedStripe {
    fn send(&self, request: &Request) -> Result<StripeReply, TransportError> {
        self.requests.lock().unwrap().push(request.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(TransportError::Failed("no reply was scripted".to_owned())))
    }
}

/// What sells the offer and calls `stripe`.
fn selling_through(stripe: &Arc<ScriptedStripe>) -> Payments {
    Payments::new(
        introductory_catalogue(),
        vec![SigningSecret::parse(SECRET).unwrap()],
        Some(Arc::clone(stripe) as Arc<dyn Transport>),
    )
    .unwrap()
}

/// A portal selling the offer, with the Stripe it calls.
fn offering() -> (TestApp, Arc<ScriptedStripe>) {
    let stripe = Arc::new(ScriptedStripe::default());
    let payments = selling_through(&stripe);
    (TestApp::selling(payments, ClientIpSource::Peer), stripe)
}

/// Stripe's answer with a checkout: `id`, at `status`, open until
/// `expires_at`, with its page if it is open and its customer once it is
/// complete, charging what the offer says.
fn checkout(id: &str, status: &str, expires_at: u64) -> StripeReply {
    charging(id, status, expires_at, 800)
}

/// [`checkout`], charging `now` for the first period.
fn charging(id: &str, status: &str, expires_at: u64, now: u64) -> StripeReply {
    let url = (status == "open").then(|| format!("https://checkout.stripe.com/c/pay/{id}#fid"));
    let customer = (status == "complete").then_some("cus_SynthPayer");
    StripeReply {
        status: 200,
        body: serde_json::json!({
            "id": id,
            "object": "checkout.session",
            "status": status,
            "url": url,
            "expires_at": expires_at,
            "amount_subtotal": 1350,
            "amount_total": now,
            "currency": "gbp",
            "customer": customer,
        })
        .to_string()
        .into_bytes(),
    }
}

/// Stripe's answer with the account's default configuration of the
/// customer portal, which lets a subscriber cancel their subscription if
/// `cancel`, and change it if `update`.
fn defaults(cancel: bool, update: bool) -> StripeReply {
    StripeReply {
        status: 200,
        body: serde_json::json!({
            "object": "list",
            "data": [{
                "id": "bpc_1SynthDefault",
                "is_default": true,
                "features": {
                    "subscription_cancel": {"enabled": cancel},
                    "subscription_update": {"enabled": update},
                    "payment_method_update": {"enabled": true},
                },
            }],
            "has_more": false,
        })
        .to_string()
        .into_bytes(),
    }
}

/// The default configuration the offer is sold under: it lets a
/// subscriber neither cancel nor change their subscription.
fn holding() -> StripeReply {
    defaults(false, false)
}

/// Where the default configuration is read.
const DEFAULTS: &str = "/v1/billing_portal/configurations?is_default=true&limit=1";

/// The page of the checkout `id`.
fn page(id: &str) -> String {
    format!("https://checkout.stripe.com/c/pay/{id}#fid")
}

/// Stripe's refusal, with a message that must reach no log.
fn refused(status: u16) -> StripeReply {
    StripeReply {
        status,
        body: br#"{"error":{"type":"invalid_request_error","code":"resource_missing",
            "message":"No such session: 'cs_test_secretive'"}}"#
            .to_vec(),
    }
}

/// Stripe's answer with a session of its customer portal.
fn portal_session(url: &str) -> StripeReply {
    StripeReply {
        status: 200,
        body: format!(r#"{{"id":"bps_1Synth","object":"billing_portal.session","url":"{url}"}}"#)
            .into_bytes(),
    }
}

/// A customer bound to `pilotusera`, with an order of the offer.
async fn ordered(app: &TestApp) -> (Browser, String) {
    let (mut browser, _) = app.customer("alice@qq.com", "pilotusera").await;
    let order = browser.order(app, "first-12").await;
    (browser, order)
}

#[tokio::test]
async fn the_offer_is_shown_to_whoever_may_take_it_and_its_terms_to_all() {
    let (app, stripe) = offering();
    let plans = Browser::new([198, 51, 100, 1]).get(&app, "/plans").await;
    for shown in [
        "首次订阅优惠",
        "£8.00",
        "首期 £8.00，之后每 30 天自动扣款 £13.50，每期流量 100 GB。",
        "需要连续订满 12 期，共 £156.50",
        "只限从未在本站付过月套餐",
    ] {
        assert!(plans.body.contains(shown), "{shown}");
    }
    let (mut browser, _) = app.customer("alice@qq.com", "pilotusera").await;
    let shop = browser.get(&app, "/subscription").await;
    assert!(shop.body.contains("name=\"plan\" value=\"first-12\""));
    assert!(shop.body.contains("第 12 期付款之后可以取消"));
    // A month paid in the portal, even one that waits for the operator,
    // is a subscription had: the offer is no longer shown.
    let month = browser.order(&app, "month-100").await;
    app.deliver_events(&["checkout-payment", "charge-payment"], &month)
        .await;
    let shop = browser.get(&app, "/subscription").await;
    assert!(!shop.body.contains("value=\"first-12\""));
    assert!(!shop.body.contains("首次订阅优惠"));
    // Nor can it be ordered.
    let refused = browser
        .post(&app, "/subscription/orders", &[("plan", "first-12")])
        .await;
    assert_eq!(refused.location(), "/subscription?notice=order_not_first");
    let told = browser.get(&app, refused.location()).await;
    assert!(told.body.contains("这个账号不能使用首次订阅优惠"));
    assert!(stripe.taken().is_empty());
}

#[tokio::test]
async fn an_order_of_the_offer_is_paid_on_a_checkout_opened_for_it_alone() {
    let (app, stripe) = offering();
    let (mut browser, order) = ordered(&app).await;
    let shown = browser.order_page(&app, &order).await;
    // The page sends its form to the order's own address, and says what
    // its payer is held to.
    assert!(shown.body.contains(&format!(
        "method=\"post\" action=\"/subscription/orders/{order}\""
    )));
    assert!(shown.body.contains("需要连续订满 12 期，共 £156.50"));
    assert!(!shown.body.contains("buy.stripe.com"));
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    let paying = browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    assert_eq!(paying.status, StatusCode::SEE_OTHER);
    assert_eq!(paying.location(), page("cs_test_intro1"));
    // The default configuration is read first: the offer is sold only
    // while it holds a subscriber to their subscription.
    let [held, opened] = <[Request; 2]>::try_from(stripe.taken()).unwrap();
    assert_eq!((held.method, held.path.as_str()), (Method::Get, DEFAULTS));
    assert_eq!(
        (opened.method, opened.path.as_str()),
        (Method::Post, "/v1/checkout/sessions")
    );
    let field = |name: &str| {
        opened
            .form
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| panic!("{name}"))
    };
    assert_eq!(field("client_reference_id"), order);
    assert_eq!(field("allowed_payment_method_types[0]"), "card");
    assert_eq!(field("line_items[0][price]"), "price_1SynthIntro");
    assert_eq!(field("discounts[0][coupon]"), "SynthFirst550");
    let back = format!("{ORIGIN_URL}/subscription/orders/{order}");
    assert_eq!(
        (field("success_url"), field("cancel_url")),
        (back.clone(), back)
    );
    assert_eq!(field("locale"), "zh");
    assert_eq!(field("expires_at"), (NOW + 3_600).to_string());
    let terms = field("custom_text[submit][message]");
    assert!(terms.starts_with("首次订阅优惠：首期 £8.00，之后每 30 天自动扣款 £13.50"));
    assert!(terms.contains("共 £156.50"));
}

#[tokio::test]
async fn the_text_above_the_button_is_in_the_page_language_and_short_enough() {
    let offer = introductory_catalogue().introductory().unwrap().clone();
    for lang in [Lang::Zh, Lang::En] {
        let terms = crate::view::checkout_terms(&offer, lang.strings());
        assert!(
            terms.chars().count() <= portal_core::payment::stripe::api::MAX_SUBMIT_MESSAGE_CHARS,
            "{lang:?}"
        );
        assert!(!terms.contains(['{', '}']), "{terms}");
    }
    assert!(
        crate::view::checkout_terms(&offer, Lang::En.strings())
            .contains("£8.00 for the first period, then £13.50 every 30 days")
    );
}

#[tokio::test]
async fn paying_again_goes_back_to_the_checkout_while_it_is_open_long_enough() {
    let (app, stripe) = offering();
    let (mut browser, order) = ordered(&app).await;
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    stripe.taken();
    // Twenty minutes left is long enough.
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 1_200));
    let again = browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    assert_eq!(again.location(), page("cs_test_intro1"));
    let [asked] = <[Request; 1]>::try_from(stripe.taken()).unwrap();
    assert_eq!(
        (asked.method, asked.path.as_str()),
        (Method::Get, "/v1/checkout/sessions/cs_test_intro1")
    );
}

#[tokio::test]
async fn a_checkout_about_to_close_is_closed_before_another_is_opened() {
    let (app, stripe) = offering();
    let (mut browser, order) = ordered(&app).await;
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    stripe.taken();
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 1_199));
    stripe.answers(checkout("cs_test_intro1", "expired", NOW + 1_199));
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro2", "open", NOW + 3_600));
    let again = browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    assert_eq!(again.location(), page("cs_test_intro2"));
    let calls: Vec<(Method, String)> = stripe
        .taken()
        .into_iter()
        .map(|request| (request.method, request.path))
        .collect();
    assert_eq!(
        calls,
        [
            (
                Method::Get,
                "/v1/checkout/sessions/cs_test_intro1".to_owned()
            ),
            (
                Method::Post,
                "/v1/checkout/sessions/cs_test_intro1/expire".to_owned()
            ),
            (Method::Get, DEFAULTS.to_owned()),
            (Method::Post, "/v1/checkout/sessions".to_owned()),
        ]
    );
    // The new one is the order's now.
    stripe.answers(checkout("cs_test_intro2", "open", NOW + 3_600));
    browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    let [asked] = <[Request; 1]>::try_from(stripe.taken()).unwrap();
    assert_eq!(asked.path, "/v1/checkout/sessions/cs_test_intro2");
}

#[tokio::test]
async fn a_checkout_paid_or_closed_since_is_never_opened_again() {
    for (closing, then, opens_again) in [
        // Paid: the order waits for Stripe's word.
        (
            vec![checkout("cs_test_intro1", "complete", NOW + 3_600)],
            None,
            false,
        ),
        // Closed at Stripe: another is opened.
        (vec![checkout("cs_test_intro1", "expired", NOW)], None, true),
        // About to close, and paid before it could be closed.
        (
            vec![
                checkout("cs_test_intro1", "open", NOW + 60),
                refused(400),
                checkout("cs_test_intro1", "complete", NOW + 60),
            ],
            None,
            false,
        ),
        // About to close, and closed by itself before it could be.
        (
            vec![
                checkout("cs_test_intro1", "open", NOW + 60),
                refused(400),
                checkout("cs_test_intro1", "expired", NOW + 60),
            ],
            Some(()),
            true,
        ),
    ] {
        let (app, stripe) = offering();
        let (mut browser, order) = ordered(&app).await;
        stripe.answers(holding());
        stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
        browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        stripe.taken();
        let asked = closing.len();
        for reply in closing {
            stripe.answers(reply);
        }
        if opens_again {
            stripe.answers(holding());
            stripe.answers(checkout("cs_test_intro2", "open", NOW + 3_600));
        }
        let again = browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        let calls = stripe.taken();
        if opens_again {
            assert_eq!(again.location(), page("cs_test_intro2"), "{then:?}");
            assert_eq!(calls.len(), asked + 2);
        } else {
            assert_eq!(
                again.location(),
                format!("/subscription/orders/{order}?notice=checkout_paid")
            );
            assert_eq!(calls.len(), asked);
            let told = browser.get(&app, again.location()).await;
            assert!(
                told.body
                    .contains("这张订单已经在 Stripe 付款，正在等 Stripe 确认")
            );
        }
    }
}

#[tokio::test]
async fn two_requests_for_one_order_open_one_checkout() {
    let (app, stripe) = offering();
    let (browser, order) = ordered(&app).await;
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    let path = format!("/subscription/orders/{order}");
    let (mut first, mut second) = (browser.clone(), browser);
    let (a, b) = tokio::join!(first.post(&app, &path, &[]), second.post(&app, &path, &[]));
    assert_eq!(
        (a.location(), b.location()),
        (
            page("cs_test_intro1").as_str(),
            page("cs_test_intro1").as_str()
        )
    );
    let calls: Vec<Method> = stripe
        .taken()
        .into_iter()
        .map(|request| request.method)
        .collect();
    // One opened it; the other found it open.
    assert_eq!(calls, [Method::Get, Method::Post, Method::Get]);
}

#[tokio::test]
async fn a_failure_at_stripe_is_logged_without_its_message_and_told_on_the_order_page() {
    for fail in [
        |stripe: &ScriptedStripe| stripe.fails(),
        |stripe: &ScriptedStripe| stripe.answers(refused(403)),
        |stripe: &ScriptedStripe| {
            stripe.answers(StripeReply {
                status: 200,
                body: b"<html>not a checkout</html>".to_vec(),
            });
        },
    ] {
        let (app, stripe) = offering();
        let (mut browser, order) = ordered(&app).await;
        stripe.answers(holding());
        fail(&stripe);
        capture_logs();
        let failed = browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        assert_eq!(
            failed.location(),
            format!("/subscription/orders/{order}?notice=checkout_failed")
        );
        let log = logged();
        assert!(log.contains("opening a checkout at Stripe failed"), "{log}");
        assert!(!log.contains("secretive"), "{log}");
        stripe.taken();
        let told = browser.get(&app, failed.location()).await;
        assert!(told.body.contains("暂时打不开 Stripe 的付款页面"));
        // The order can still be paid, and no checkout was kept for it:
        // the next try opens one.
        assert!(
            told.body
                .contains(&format!("action=\"/subscription/orders/{order}\""))
        );
        stripe.answers(holding());
        stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
        let paying = browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        assert_eq!(paying.location(), page("cs_test_intro1"));
        let [_, opened] = <[Request; 2]>::try_from(stripe.taken()).unwrap();
        assert_eq!(opened.path, "/v1/checkout/sessions");
    }
}

#[tokio::test]
async fn an_order_that_cannot_be_paid_opens_nothing_at_stripe() {
    let (app, stripe) = offering();
    let (mut browser, order) = ordered(&app).await;
    // A month paid since: the offer is no longer this account's to take.
    let month = browser.order(&app, "month-100").await;
    app.deliver_events(&["checkout-payment", "charge-payment"], &month)
        .await;
    let refused = browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    assert_eq!(refused.location(), format!("/subscription/orders/{order}"));
    let told = browser.get(&app, refused.location()).await;
    assert!(told.body.contains("这个账号现在不能使用首次订阅优惠"));
    assert!(
        !told
            .body
            .contains(&format!("action=\"/subscription/orders/{order}\""))
    );
    // Nobody else's order is anybody's to pay, nor is one that is not.
    let (mut other, _) = app.customer("bob@qq.com", "pilotuserb").await;
    for path in [
        format!("/subscription/orders/{order}"),
        "/subscription/orders/0123456789abcdefghjk".to_owned(),
        "/subscription/orders/not-an-order".to_owned(),
    ] {
        let answer = other.post(&app, &path, &[]).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert!(stripe.taken().is_empty());
}

/// Stripe's word that the checkout `session` of the offer was paid for
/// `order`, and of its first invoice, payment and charge: the subscription
/// `sub_1SynthAuto` begins.
async fn begun(app: &TestApp, order: &str, session: &str) {
    let completed = event("checkout-subscription", order)
        .replace("cs_test_a1SynthAuto", session)
        .replace(
            "\"payment_link\": \"plink_1SynthAuto\"",
            "\"payment_link\": null",
        );
    assert!(!completed.contains("plink_"));
    let reply = app.deliver(&completed).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    app.deliver_events(
        &[
            "invoice-paid-first",
            "invoice-payment-first",
            "charge-first-invoice",
        ],
        order,
    )
    .await;
}

/// Stripe's word that the subscription was renewed for the `n`th time, at
/// the offer's later price.
async fn renewed(app: &TestApp, n: u32) {
    let paid = event("invoice-paid-cycle", FIXTURE_ORDER)
        .replace(
            "evt_1SynthInvoicePaidCycle",
            &format!("evt_1SynthInvoicePaidCycle{n}"),
        )
        .replace("in_1SynthCycle", &format!("in_1SynthCycle{n}"))
        .replace(": 800", ": 1350");
    let reply = app.deliver(&paid).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

#[tokio::test]
async fn a_subscriber_may_cancel_only_once_every_period_is_paid() {
    let (app, stripe) = offering();
    let (mut browser, code) = app.customer("alice@qq.com", "pilotusera").await;
    let order = browser.order(&app, "first-12").await;
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    stripe.taken();
    begun(&app, &order, "cs_test_intro1").await;
    app.store(move |s| s.unbind(&code)).await.unwrap();
    let (mut other, _) = app.customer("other@example.org", "pilotusera").await;
    let refused = other
        .post(&app, "/subscription/manage", &[("order", &order)])
        .await;
    assert_eq!(refused.location(), "/subscription");
    assert!(stripe.taken().is_empty());
    assert_eq!(
        other.order_page(&app, &order).await.status,
        StatusCode::NOT_FOUND
    );
    let paid = browser.order_page(&app, &order).await;
    assert!(paid.body.contains("首次订阅优惠"));
    assert!(paid.body.contains("£8.00"));
    let shop = browser.get(&app, "/subscription").await;
    assert!(shop.body.contains("首次订阅优惠：共 12 期，已付 1 期。"));
    assert!(shop.body.contains("action=\"/subscription/manage\""));
    assert!(shop.body.contains("在 Stripe 换卡或查看账单"));
    assert!(!shop.body.contains("/subscription/profile.json"));
    // The offer is had: it is not shown again.
    assert!(!shop.body.contains("value=\"first-12\""));
    // While they are held, the default configuration is read first.
    let opened = |stripe: &ScriptedStripe, held: bool| {
        if held {
            stripe.answers(holding());
        }
        stripe.answers(checkout("cs_test_intro1", "complete", NOW));
        stripe.answers(portal_session(
            "https://billing.stripe.com/p/session/test_Synth",
        ));
    };
    opened(&stripe, true);
    let managing = browser
        .post(&app, "/subscription/manage", &[("order", &order)])
        .await;
    assert_eq!(
        managing.location(),
        "https://billing.stripe.com/p/session/test_Synth"
    );
    let [defaulted, asked, portal] = <[Request; 3]>::try_from(stripe.taken()).unwrap();
    assert_eq!(defaulted.path, DEFAULTS);
    assert_eq!(asked.path, "/v1/checkout/sessions/cs_test_intro1");
    assert_eq!(portal.path, "/v1/billing_portal/sessions");
    // Under the account's default configuration, which lets nothing be
    // cancelled.
    assert_eq!(
        portal.form,
        [
            ("customer", "cus_SynthPayer".to_owned()),
            ("return_url", format!("{ORIGIN_URL}/subscription")),
            ("locale", "zh".to_owned()),
        ]
    );
    for n in 1..=10 {
        renewed(&app, n).await;
    }
    let shop = browser.get(&app, "/subscription").await;
    assert!(shop.body.contains("已付 11 期"), "{}", shop.body);
    opened(&stripe, true);
    browser.post(&app, "/subscription/manage", &[]).await;
    let [_, _, portal] = <[Request; 3]>::try_from(stripe.taken()).unwrap();
    assert_eq!(portal.form.len(), 3);
    // The twelfth: cancelling now ends it with the period it pays for.
    renewed(&app, 11).await;
    let shop = browser.get(&app, "/subscription").await;
    assert!(shop.body.contains("首次订阅优惠的 12 期已经付满"));
    assert!(shop.body.contains("在 Stripe 管理或取消自动续费"));
    // Served, they are under the configuration that cancels, whatever the
    // default is.
    opened(&stripe, false);
    browser.post(&app, "/subscription/manage", &[]).await;
    let [_, portal] = <[Request; 2]>::try_from(stripe.taken()).unwrap();
    assert_eq!(
        portal.form.last(),
        Some(&("configuration", "bpc_1SynthCancel".to_owned()))
    );
}

#[tokio::test]
async fn a_failure_to_open_the_customer_portal_is_told_on_the_subscription_page() {
    let (app, stripe) = offering();
    let (mut browser, order) = ordered(&app).await;
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    stripe.taken();
    begun(&app, &order, "cs_test_intro1").await;
    // A checkout that names no customer could open nothing.
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    let failed = browser.post(&app, "/subscription/manage", &[]).await;
    assert_eq!(failed.location(), "/subscription?notice=manage_failed");
    stripe.fails();
    let failed = browser.post(&app, "/subscription/manage", &[]).await;
    assert_eq!(failed.location(), "/subscription?notice=manage_failed");
    stripe.taken();
    let told = browser.get(&app, failed.location()).await;
    assert!(told.body.contains("暂时打不开 Stripe 的订阅管理页面"));
    // An account with no subscription to the offer is sent back.
    let (mut other, _) = app.customer("bob@qq.com", "pilotuserb").await;
    let nothing = other.post(&app, "/subscription/manage", &[]).await;
    assert_eq!(nothing.location(), "/subscription");
    assert!(stripe.taken().is_empty());
}

#[tokio::test]
async fn a_portal_without_the_offer_has_neither_address() {
    let app = TestApp::shop();
    let (mut browser, _) = app.customer("alice@qq.com", "pilotusera").await;
    let order = browser.order(&app, "month-100").await;
    let posted = browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    assert_eq!(posted.status, StatusCode::METHOD_NOT_ALLOWED);
    let managed = browser.post(&app, "/subscription/manage", &[]).await;
    assert_eq!(managed.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_offer_its_subscribers_could_leave_at_once_is_neither_sold_nor_managed() {
    let unheld = || {
        [
            defaults(true, false),
            defaults(false, true),
            // The customer portal was never set up.
            StripeReply {
                status: 200,
                body: br#"{"object":"list","data":[],"has_more":false}"#.to_vec(),
            },
        ]
    };
    for default in unheld() {
        let (app, stripe) = offering();
        let (mut browser, order) = ordered(&app).await;
        stripe.answers(default);
        capture_logs();
        let refused = browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        assert_eq!(
            refused.location(),
            format!("/subscription/orders/{order}?notice=checkout_failed")
        );
        let log = logged();
        assert!(
            log.contains("lets a subscriber cancel or change their subscription"),
            "{log}"
        );
        // Nothing was opened.
        let [read] = <[Request; 1]>::try_from(stripe.taken()).unwrap();
        assert_eq!(read.path, DEFAULTS);
    }
    // A subscriber still held to the offer is not sent to the customer
    // portal under it either.
    for default in unheld() {
        let (app, stripe) = offering();
        let (mut browser, order) = ordered(&app).await;
        stripe.answers(holding());
        stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
        browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        stripe.taken();
        begun(&app, &order, "cs_test_intro1").await;
        stripe.answers(default);
        let refused = browser.post(&app, "/subscription/manage", &[]).await;
        assert_eq!(refused.location(), "/subscription?notice=manage_failed");
        let [read] = <[Request; 1]>::try_from(stripe.taken()).unwrap();
        assert_eq!(read.path, DEFAULTS);
    }
}

#[tokio::test]
async fn a_checkout_that_charges_other_than_offered_is_closed_at_once() {
    for (closing, said) in [
        (
            (|stripe: &ScriptedStripe| {
                stripe.answers(checkout("cs_test_intro1", "expired", NOW + 3_600));
            }) as fn(&ScriptedStripe),
            "it was closed",
        ),
        (
            |stripe: &ScriptedStripe| stripe.fails(),
            "closing it failed as well (the HTTP client failed: curl: (28) Connection timed out)",
        ),
    ] {
        let (app, stripe) = offering();
        let (mut browser, order) = ordered(&app).await;
        // Its coupon takes nothing off: the first period would cost what
        // every other does.
        stripe.answers(holding());
        stripe.answers(charging("cs_test_intro1", "open", NOW + 3_600, 1350));
        closing(&stripe);
        capture_logs();
        let failed = browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        assert_eq!(
            failed.location(),
            format!("/subscription/orders/{order}?notice=checkout_failed")
        );
        let log = logged();
        assert!(
            log.contains("charges Some(1350) now and Some(1350) a period"),
            "{log}"
        );
        assert!(log.contains("offer charges 800 and then 1350"), "{log}");
        assert!(log.contains(said), "{log}");
        let calls: Vec<(Method, String)> = stripe
            .taken()
            .into_iter()
            .map(|request| (request.method, request.path))
            .collect();
        assert_eq!(
            calls,
            [
                (Method::Get, DEFAULTS.to_owned()),
                (Method::Post, "/v1/checkout/sessions".to_owned()),
                (
                    Method::Post,
                    "/v1/checkout/sessions/cs_test_intro1/expire".to_owned()
                ),
            ]
        );
        // It was not kept as the order's: the next try opens another.
        stripe.answers(holding());
        stripe.answers(checkout("cs_test_intro2", "open", NOW + 3_600));
        let paying = browser
            .post(&app, &format!("/subscription/orders/{order}"), &[])
            .await;
        assert_eq!(paying.location(), page("cs_test_intro2"));
        let [_, opened] = <[Request; 2]>::try_from(stripe.taken()).unwrap();
        assert_eq!(opened.path, "/v1/checkout/sessions");
    }
}

#[tokio::test]
async fn the_checkout_of_an_order_no_longer_to_be_paid_this_way_is_closed() {
    let (app, stripe) = offering();
    let (mut browser, order) = ordered(&app).await;
    stripe.answers(holding());
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    stripe.taken();
    // A month paid since: the account may no longer take the offer, and
    // the checkout, still open in some tab, is closed.
    let month = browser.order(&app, "month-100").await;
    app.deliver_events(&["checkout-payment", "charge-payment"], &month)
        .await;
    stripe.answers(checkout("cs_test_intro1", "open", NOW + 3_600));
    stripe.answers(checkout("cs_test_intro1", "expired", NOW + 3_600));
    let refused = browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    assert_eq!(refused.location(), format!("/subscription/orders/{order}"));
    let calls: Vec<(Method, String)> = stripe
        .taken()
        .into_iter()
        .map(|request| (request.method, request.path))
        .collect();
    assert_eq!(
        calls,
        [
            (
                Method::Get,
                "/v1/checkout/sessions/cs_test_intro1".to_owned()
            ),
            (
                Method::Post,
                "/v1/checkout/sessions/cs_test_intro1/expire".to_owned()
            ),
        ]
    );
    // Closed already, it is only read.
    stripe.answers(checkout("cs_test_intro1", "expired", NOW + 3_600));
    let again = browser
        .post(&app, &format!("/subscription/orders/{order}"), &[])
        .await;
    assert_eq!(again.location(), format!("/subscription/orders/{order}"));
    let [read] = <[Request; 1]>::try_from(stripe.taken()).unwrap();
    assert_eq!(read.method, Method::Get);
}

#[tokio::test]
async fn the_offer_is_not_sold_while_a_subscription_bought_otherwise_may_renew() {
    let (app, file) = TestApp::shop_on_disk();
    let (mut browser, _) = app.customer("alice@qq.com", "pilotusera").await;
    let order = browser.order(&app, "month-100-auto").await;
    app.deliver_events(&["checkout-subscription"], &order).await;
    drop(app);
    let stripe = Arc::new(ScriptedStripe::default());
    let refused = start(&file, Some(selling_through(&stripe)));
    assert!(
        matches!(refused, Err(StartupError::RenewingOutsideOffer)),
        "{refused:?}"
    );
    assert_eq!(
        refused.unwrap_err().to_string(),
        "the catalogue sells the introductory offer, and a subscription bought on a Payment \
         Link may still renew (`orders` lists it): with the offer on sale, the subscription \
         page has no link to Stripe's customer portal, whose default configuration cannot \
         cancel, so its subscriber could not cancel it; sell the offer once it has ended, or \
         is set to end, or have it cancelled at Stripe"
    );
    // Its subscriber has cancelled it, and it ends with its period: the
    // offer may be sold.
    let app = TestApp::reopened(&file, Some(payments_on(catalogue())));
    app.deliver_events(&["subscription-ending"], &order).await;
    drop(app);
    assert!(start(&file, Some(selling_through(&stripe))).is_ok());
    assert!(stripe.taken().is_empty());
}
