//! The requests the portal makes of Stripe, and how their replies are
//! read.

use super::*;
use crate::payment::catalogue::Catalogue;

/// The introductory offer of a catalogue that makes one.
fn offer() -> Introductory {
    Catalogue::parse(
        r#"{"format":"mooring-portal-payments","version":1,"livemode":false,"currency":"gbp",
        "plans":[{"id":"month","kind":"month","days":30,"traffic_gb":100,"amount":1500,
        "payment_link":"https://buy.stripe.com/test_a","payment_link_id":"plink_1a"}],
        "manage_subscription_url":null,
        "introductory":{"id":"first-12","days":30,"traffic_gb":100,"first_amount":800,
        "renewal_amount":1350,"periods":12,"price":"price_1Synth","coupon":"FIRST-8",
        "cancel_portal_configuration":"bpc_1Synth"}}"#,
    )
    .unwrap()
    .introductory()
    .unwrap()
    .clone()
}

fn reply(status: u16, body: &str) -> Reply {
    Reply {
        status,
        body: body.as_bytes().to_vec(),
    }
}

fn id(text: &str) -> StripeId {
    StripeId::parse(text).unwrap()
}

#[test]
fn only_a_restricted_key_is_taken_and_it_is_never_printed() {
    let live = ApiKey::parse("rk_live_51SynthAbcdefghijklmnop").unwrap();
    assert!(live.livemode());
    assert_eq!(live.expose(), "rk_live_51SynthAbcdefghijklmnop");
    assert_eq!(format!("{live:?}"), "ApiKey(<redacted>)");
    let test = ApiKey::parse("rk_test_51SynthAbcdefghijklmnop").unwrap();
    assert!(!test.livemode());
    assert_eq!(
        ApiKey::parse("sk_live_51SynthAbcdefghijklmnop").unwrap_err(),
        ApiKeyError::Secret
    );
    assert_eq!(
        ApiKey::parse("sk_test_51SynthAbcdefghijklmnop").unwrap_err(),
        ApiKeyError::Secret
    );
    for bad in [
        "",
        "rk_live_",
        "rk_live_short",
        "pk_live_51SynthAbcdefghijklmnop",
        "rk_other_51SynthAbcdefghijklmnop",
        "rk_live_51Synth Abcdefghijklmnop",
        "rk_live_51Synth_Abcdefghijklmnop",
        "rk_live_51SynthAbcdefghijklmnop\n",
        &format!("rk_live_{}", "a".repeat(241)),
    ] {
        assert_eq!(
            ApiKey::parse(bad).unwrap_err(),
            ApiKeyError::Malformed,
            "{bad:?}"
        );
    }
    assert!(ApiKey::parse(&format!("rk_live_{}", "a".repeat(16))).is_ok());
    assert!(ApiKey::parse(&format!("rk_live_{}", "a".repeat(240))).is_ok());
    assert!(
        ApiKeyError::Secret
            .to_string()
            .contains("restricted key (rk_)")
    );
}

#[test]
fn a_checkout_is_a_subscription_at_the_price_less_the_coupon_once() {
    let offer = offer();
    let order = OrderId::parse("0123456789abcdefghjk").unwrap();
    let request = CheckoutRequest {
        order: &order,
        offer: &offer,
        return_url: "https://moorlight.app/subscription/orders/0123456789abcdefghjk",
        locale: Locale::Zh,
        expires_at: UnixTime::from_secs(1_800_000_000).unwrap(),
        terms: "首期 £8.00",
    }
    .request();
    assert_eq!(request.method, Method::Post);
    assert_eq!(request.path, "/v1/checkout/sessions");
    let field = |name: &str| -> Vec<&str> {
        request
            .form
            .iter()
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    };
    for (name, value) in [
        ("mode", "subscription"),
        ("allowed_payment_method_types[0]", "card"),
        ("line_items[0][price]", "price_1Synth"),
        ("line_items[0][quantity]", "1"),
        ("discounts[0][coupon]", "FIRST-8"),
        ("client_reference_id", "0123456789abcdefghjk"),
        ("metadata[moorlight_order]", "0123456789abcdefghjk"),
        (
            "subscription_data[metadata][moorlight_order]",
            "0123456789abcdefghjk",
        ),
        (
            "success_url",
            "https://moorlight.app/subscription/orders/0123456789abcdefghjk",
        ),
        (
            "cancel_url",
            "https://moorlight.app/subscription/orders/0123456789abcdefghjk",
        ),
        ("locale", "zh"),
        ("expires_at", "1800000000"),
        ("custom_text[submit][message]", "首期 £8.00"),
    ] {
        assert_eq!(field(name), [value], "{name}");
    }
    // Nothing about the payer goes to Stripe, and nothing else is asked.
    assert_eq!(request.form.len(), 13);
}

#[test]
fn the_other_requests_read_and_close_a_checkout_and_open_the_customer_portal() {
    let read = checkout_state(&id("cs_test_a1"));
    assert_eq!(
        read,
        Request {
            method: Method::Get,
            path: "/v1/checkout/sessions/cs_test_a1".to_owned(),
            form: Vec::new(),
        }
    );
    assert_eq!(
        expire_checkout(&id("cs_test_a1")),
        Request {
            method: Method::Post,
            path: "/v1/checkout/sessions/cs_test_a1/expire".to_owned(),
            form: Vec::new(),
        }
    );
    let held = portal_session(
        &id("cus_Synth"),
        None,
        "https://moorlight.app/subscription",
        Locale::En,
    );
    assert_eq!(held.method, Method::Post);
    assert_eq!(held.path, "/v1/billing_portal/sessions");
    assert_eq!(
        held.form,
        [
            ("customer", "cus_Synth".to_owned()),
            (
                "return_url",
                "https://moorlight.app/subscription".to_owned()
            ),
            ("locale", "en".to_owned()),
        ]
    );
    let free = portal_session(
        &id("cus_Synth"),
        Some(&id("bpc_1Synth")),
        "https://moorlight.app/subscription",
        Locale::Zh,
    );
    assert_eq!(
        free.form.last(),
        Some(&("configuration", "bpc_1Synth".to_owned()))
    );
    assert_eq!(free.form.len(), 4);
}

#[test]
fn the_cancelling_configuration_cancels_at_the_period_end_and_has_no_login_page() {
    let request = cancel_configuration("https://moorlight.app/subscription");
    assert_eq!(request.method, Method::Post);
    assert_eq!(request.path, "/v1/billing_portal/configurations");
    for field in [
        ("features[subscription_cancel][enabled]", "true"),
        ("features[subscription_cancel][mode]", "at_period_end"),
        ("features[subscription_cancel][proration_behavior]", "none"),
        ("features[subscription_update][enabled]", "false"),
        ("features[customer_update][enabled]", "false"),
        ("features[payment_method_update][enabled]", "true"),
        ("features[invoice_history][enabled]", "true"),
        ("login_page[enabled]", "false"),
        ("default_return_url", "https://moorlight.app/subscription"),
    ] {
        assert!(
            request.form.contains(&(field.0, field.1.to_owned())),
            "{field:?}"
        );
    }
    assert_eq!(request.form.len(), 9);
}

#[test]
fn a_checkout_is_read_for_its_state_page_and_end() {
    let open = read_checkout(&reply(
        200,
        r#"{"id":"cs_test_a1","object":"checkout.session","status":"open",
        "url":"https://checkout.stripe.com/c/pay/cs_test_a1#fidkdWxOYHwnPyd1blpxYHZxWjA0",
        "expires_at":1800000000,"customer_details":{"email":"payer@example.test"}}"#,
    ))
    .unwrap();
    assert_eq!(
        open,
        Checkout {
            id: id("cs_test_a1"),
            state: CheckoutState::Open,
            page: Some(StripePage(
                "https://checkout.stripe.com/c/pay/cs_test_a1#fidkdWxOYHwnPyd1blpxYHZxWjA0"
                    .to_owned()
            )),
            expires_at: UnixTime::from_secs(1_800_000_000).unwrap(),
            amount_subtotal: None,
            amount_total: None,
            currency: None,
            customer: None,
        }
    );
    assert!(!format!("{open:?}").contains("payer@example.test"));
    // A complete one says whose it is.
    let paid = read_checkout(&reply(
        200,
        r#"{"id":"cs_test_a1","status":"complete","url":null,"expires_at":1,"customer":"cus_Synth"}"#,
    ))
    .unwrap();
    assert_eq!(paid.customer, Some(id("cus_Synth")));
    // What it charges is read with it.
    let priced = read_checkout(&reply(
        200,
        r#"{"id":"cs_test_a1","status":"open","url":"https://checkout.stripe.com/c/pay/cs_test_a1",
        "expires_at":1,"amount_subtotal":1350,"amount_total":800,"currency":"gbp"}"#,
    ))
    .unwrap();
    assert_eq!(
        (priced.amount_subtotal, priced.amount_total, priced.currency),
        (Some(1350), Some(800), Currency::parse("gbp"))
    );
    for (status, state) in [
        ("complete", CheckoutState::Complete),
        ("expired", CheckoutState::Expired),
        ("something_new", CheckoutState::Other),
    ] {
        let read = read_checkout(&reply(
            200,
            &format!(r#"{{"id":"cs_test_a1","status":"{status}","url":null,"expires_at":1}}"#),
        ))
        .unwrap();
        assert_eq!((read.state, read.page), (state, None), "{status}");
    }
}

#[test]
fn a_page_elsewhere_than_stripes_is_not_taken() {
    for url in [
        "\"https://checkout.stripe.com.example/c/pay/cs\"",
        "\"https://checkout.stripe.com/\"",
        "\"http://checkout.stripe.com/c/pay/cs\"",
        "\"https://billing.stripe.com/p/session/x\"",
        "\"https://checkout.stripe.com/c/pay/cs test\"",
        "\"https://checkout.stripe.com/c/pay/cs\\\"x\"",
        "\"https://checkout.stripe.com/c/pay/cs<x>\"",
        "7",
    ] {
        let refused = read_checkout(&reply(
            200,
            &format!(r#"{{"id":"cs_test_a1","status":"open","url":{url},"expires_at":1}}"#),
        ));
        assert!(
            matches!(refused, Err(ApiError::Unexpected(_))),
            "{url}: {refused:?}"
        );
    }
    // An open checkout without a page could not be paid.
    assert!(matches!(
        read_checkout(&reply(
            200,
            r#"{"id":"cs_test_a1","status":"open","url":null,"expires_at":1}"#
        )),
        Err(ApiError::Unexpected(Malformation::Shape))
    ));
    let long = format!("https://checkout.stripe.com/{}", "a".repeat(2_048));
    assert!(
        read_checkout(&reply(
            200,
            &format!(r#"{{"id":"cs_test_a1","status":"open","url":"{long}","expires_at":1}}"#)
        ))
        .is_err()
    );
}

#[test]
fn a_portal_session_is_a_page_of_stripes_billing_host() {
    assert_eq!(
        read_portal_session(&reply(
            200,
            r#"{"id":"bps_1","url":"https://billing.stripe.com/p/session/test_YWNjdF8x","customer":"cus_Synth"}"#,
        ))
        .unwrap()
        .as_str(),
        "https://billing.stripe.com/p/session/test_YWNjdF8x"
    );
    assert!(matches!(
        read_portal_session(&reply(
            200,
            r#"{"url":"https://checkout.stripe.com/c/pay/cs"}"#
        )),
        Err(ApiError::Unexpected(Malformation::Shape))
    ));
    assert_eq!(
        read_configuration(&reply(200, r#"{"id":"bpc_1Synth","is_default":false}"#)).unwrap(),
        id("bpc_1Synth")
    );
    assert!(matches!(
        read_configuration(&reply(200, "{")),
        Err(ApiError::Unexpected(Malformation::Truncated))
    ));
}

#[test]
fn a_refusal_keeps_its_kind_and_never_its_message() {
    let refused = read_checkout(&reply(
        400,
        r#"{"error":{"type":"invalid_request_error","code":"resource_missing",
        "param":"discounts[0][coupon]","message":"No such coupon: 'FIRST-8'",
        "doc_url":"https://stripe.com/docs/error-codes/resource-missing"}}"#,
    ));
    let Err(ApiError::Refused(refusal)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(
        refusal,
        Refusal {
            status: 400,
            kind: Some("invalid_request_error".to_owned()),
            code: Some("resource_missing".to_owned()),
            param: Some("discounts[0][coupon]".to_owned()),
        }
    );
    assert_eq!(
        refusal.to_string(),
        "Stripe refused the request with status 400, type invalid_request_error, code \
         resource_missing, param discounts[0][coupon]"
    );
    // What cannot be printed safely is left out; a body that is no
    // refusal is still one, of an unknown kind.
    let odd = read_portal_session(&reply(
        403,
        r#"{"error":{"type":"invalid_request_error","code":"<script>","param":null}}"#,
    ));
    let Err(ApiError::Refused(refusal)) = odd else {
        panic!("{odd:?}");
    };
    assert_eq!(
        (refusal.kind.as_deref(), refusal.code, refusal.param),
        (Some("invalid_request_error"), None, None)
    );
    let Err(ApiError::Refused(bare)) = read_configuration(&reply(502, "<html>bad gateway")) else {
        panic!();
    };
    assert_eq!(
        bare.to_string(),
        "Stripe refused the request with status 502"
    );
    assert_eq!(Locale::Zh.as_str(), "zh");
}

#[test]
fn a_checkout_charges_as_offered_only_at_the_offers_prices_and_currency() {
    let offer = offer();
    let priced = |subtotal: Option<u64>, total: Option<u64>, currency: &str| Checkout {
        id: id("cs_test_a1"),
        state: CheckoutState::Open,
        page: None,
        expires_at: UnixTime::from_secs(1).unwrap(),
        amount_subtotal: subtotal,
        amount_total: total,
        currency: Currency::parse(currency),
        customer: None,
    };
    assert!(priced(Some(1350), Some(800), "gbp").charges_as_offered(&offer));
    for (subtotal, total, currency) in [
        // Another price: each period would cost other than offered.
        (Some(1500), Some(950), "gbp"),
        // Another coupon, or none.
        (Some(1350), Some(850), "gbp"),
        (Some(1350), Some(1350), "gbp"),
        // Another currency, or one the portal does not price in.
        (Some(1350), Some(800), "eur"),
        (Some(1350), Some(800), "xyz"),
        // Stripe said nothing of it.
        (None, Some(800), "gbp"),
        (Some(1350), None, "gbp"),
    ] {
        assert!(
            !priced(subtotal, total, currency).charges_as_offered(&offer),
            "{subtotal:?} {total:?} {currency}"
        );
    }
}

#[test]
fn the_default_configuration_holds_a_subscriber_only_if_it_can_neither_cancel_nor_change() {
    assert_eq!(
        default_configuration(),
        Request {
            method: Method::Get,
            path: "/v1/billing_portal/configurations?is_default=true&limit=1".to_owned(),
            form: Vec::new(),
        }
    );
    let configured = |cancel: bool, update: bool| {
        reply(
            200,
            &format!(
                r#"{{"object":"list","data":[{{"id":"bpc_1Default","is_default":true,
                "features":{{"subscription_cancel":{{"enabled":{cancel},"mode":"at_period_end"}},
                "subscription_update":{{"enabled":{update}}},
                "payment_method_update":{{"enabled":true}}}}}}],"has_more":false}}"#
            ),
        )
    };
    assert!(read_default_holds(&configured(false, false)).unwrap());
    for (cancel, update) in [(true, false), (false, true), (true, true)] {
        assert!(
            !read_default_holds(&configured(cancel, update)).unwrap(),
            "{cancel} {update}"
        );
    }
    // An account whose customer portal was never set up has none.
    assert!(!read_default_holds(&reply(200, r#"{"object":"list","data":[]}"#)).unwrap());
    // What is not the default, or not one configuration, is not read as one.
    let other = reply(
        200,
        r#"{"data":[{"is_default":false,"features":{"subscription_cancel":{"enabled":false},
        "subscription_update":{"enabled":false}}}]}"#,
    );
    let two = reply(
        200,
        r#"{"data":[{"is_default":true,"features":{"subscription_cancel":{"enabled":false},
        "subscription_update":{"enabled":false}}},{"is_default":true,"features":{
        "subscription_cancel":{"enabled":false},"subscription_update":{"enabled":false}}}]}"#,
    );
    let shapeless = reply(200, r#"{"data":[{"is_default":true,"features":{}}]}"#);
    for read in [other, two, shapeless] {
        assert!(matches!(
            read_default_holds(&read),
            Err(ApiError::Unexpected(_))
        ));
    }
    assert!(matches!(
        read_default_holds(&reply(403, r#"{"error":{"type":"invalid_request_error"}}"#)),
        Err(ApiError::Refused(Refusal { status: 403, .. }))
    ));
}
