//! Calls to Stripe's API, which only the introductory offer makes
//! (`docs/payments.md`, section 2.10).
//!
//! The portal opens a checkout for an order of the offer, asks Stripe
//! where a checkout it opened stands, closes one before it opens another
//! for the same order, reads whether the customer portal's default
//! configuration holds a subscriber to their subscription, and opens a
//! session of Stripe's customer portal for a subscriber; and once, for the
//! operator, it makes the customer portal configuration that lets a
//! subscription be cancelled. It does so with a restricted key
//! ([`ApiKey`]) that Stripe lets write Checkout Sessions and the customer
//! portal and nothing else. Stripe grants that per kind of object, not
//! per object: the key could read or close any checkout of the account,
//! a Payment Link's included, and open the customer portal for any
//! customer. The portal uses it for the checkouts it opened and for their
//! subscribers alone.
//!
//! This module writes the requests and reads the replies. A [`Transport`]
//! carries them, so nothing here touches the network, and the key never
//! leaves the transport. A reply is read for the few values the portal
//! acts on; a refusal keeps only what kind of refusal it is, never
//! Stripe's message, which may quote what was sent.

use std::fmt;

use serde::Deserialize;

use super::StripeId;
use crate::json::Malformation;
use crate::payment::catalogue::{Currency, Introductory};
use crate::payment::order::OrderId;
use crate::time::UnixTime;

/// Where Stripe's API is.
pub const API_ORIGIN: &str = "https://api.stripe.com";
/// The version of Stripe's API the requests are made at: of the release
/// whose shapes the portal reads ([`super::API_RELEASE`]), the version
/// its webhook endpoint was made with.
pub const API_VERSION: &str = "2026-10-28.endive";
/// The largest reply read, in bytes. A checkout is a few kilobytes.
pub const MAX_REPLY_BYTES: usize = 256 * 1024;
/// The longest Stripe lets the text above a checkout's button be.
pub const MAX_SUBMIT_MESSAGE_CHARS: usize = 1_200;
/// Where a checkout's page is.
const CHECKOUT_PAGES: &str = "https://checkout.stripe.com/";
/// Where a customer portal session's page is.
const PORTAL_PAGES: &str = "https://billing.stripe.com/";
/// The longest address of a page at Stripe that is taken.
const MAX_PAGE_CHARS: usize = 2_048;
/// The longest part of a refusal that is kept.
const MAX_REFUSAL_PART: usize = 64;

/// A restricted key of Stripe's (`rk_live_…` or `rk_test_…`). Its
/// `Debug` output is redacted, and it is shown to nothing but the
/// transport that sends it.
///
/// A secret key (`sk_…`) is refused: it can do anything on the account,
/// charge and refund included, and the portal needs only to open
/// checkouts and customer portal sessions.
#[derive(Clone)]
pub struct ApiKey {
    text: String,
    livemode: bool,
}

/// Text that is not a restricted key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ApiKeyError {
    /// A secret key, which can do anything on the account.
    #[error(
        "this is a secret key (sk_), which can charge and refund: create a restricted key \
         (rk_) with only Checkout Sessions and Customer portal write"
    )]
    Secret,
    /// Anything else.
    #[error("not a restricted key: one begins with rk_live_ or rk_test_ and is letters and digits")]
    Malformed,
}

impl ApiKey {
    /// Validates `text` as a restricted key.
    pub fn parse(text: &str) -> Result<Self, ApiKeyError> {
        if text.starts_with("sk_") {
            return Err(ApiKeyError::Secret);
        }
        let (livemode, rest) = match (text.strip_prefix("rk_live_"), text.strip_prefix("rk_test_"))
        {
            (Some(rest), _) => (true, rest),
            (None, Some(rest)) => (false, rest),
            (None, None) => return Err(ApiKeyError::Malformed),
        };
        let valid = (16..=240).contains(&rest.len())
            && rest.bytes().all(|byte| byte.is_ascii_alphanumeric());
        if valid {
            Ok(Self {
                text: text.to_owned(),
                livemode,
            })
        } else {
            Err(ApiKeyError::Malformed)
        }
    }

    /// Whether it is a key of live mode, which moves real money.
    #[must_use]
    pub const fn livemode(&self) -> bool {
        self.livemode
    }

    /// The key itself, for the transport that sends it to Stripe and for
    /// nothing else.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.text
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

/// How a request is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// It reads.
    Get,
    /// It makes something.
    Post,
}

/// A request to Stripe's API: a method, a path below [`API_ORIGIN`], and
/// for a `POST` the form it sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// How it is made.
    pub method: Method,
    /// The path, `/v1/…`.
    pub path: String,
    /// The form's fields, in order, not yet encoded.
    pub form: Vec<(&'static str, String)>,
}

/// Stripe's reply: its HTTP status and its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The HTTP status.
    pub status: u16,
    /// The body, at most [`MAX_REPLY_BYTES`].
    pub body: Vec<u8>,
}

/// What carries requests to Stripe and brings back the replies.
pub trait Transport: Send + Sync + fmt::Debug {
    /// Sends `request`, and gives Stripe's reply, whatever its status.
    fn send(&self, request: &Request) -> Result<Reply, TransportError>;
}

/// Why no reply came back from Stripe.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The program that makes the request could not be run.
    #[error("the HTTP client could not be run: {0}")]
    Unavailable(#[source] std::io::Error),
    /// It ran, and failed: Stripe could not be reached, or did not answer
    /// in time. What it said is its own words, about the connection.
    #[error("the HTTP client failed: {0}")]
    Failed(String),
    /// It ran, and what it gave back is not a reply.
    #[error("the HTTP client gave back something that is not a reply")]
    Garbled,
}

/// Why a call to Stripe did not do what it was for.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// No reply came back.
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// Stripe refused the request.
    #[error("{0}")]
    Refused(Refusal),
    /// Stripe said yes, with something that does not read as what was
    /// asked for.
    #[error("Stripe's reply does not read as asked for: {0}")]
    Unexpected(Malformation),
}

/// What kind of refusal Stripe gave: its status, and the type, code and
/// parameter it named, without its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The HTTP status: 400 for a request that is wrong, 401 for a key
    /// that is not one, 403 for a key without the permission, 429 when
    /// asked too often, 5xx when Stripe failed.
    pub status: u16,
    /// Stripe's type of error, such as `invalid_request_error`.
    pub kind: Option<String>,
    /// Stripe's code, such as `resource_missing`.
    pub code: Option<String>,
    /// The parameter it is about, such as `discounts[0][coupon]`.
    pub param: Option<String>,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Stripe refused the request with status {}", self.status)?;
        for (name, part) in [
            ("type", &self.kind),
            ("code", &self.code),
            ("param", &self.param),
        ] {
            if let Some(part) = part {
                write!(f, ", {name} {part}")?;
            }
        }
        Ok(())
    }
}

/// The language a page at Stripe is shown in: one of the portal's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    /// Simplified Chinese.
    Zh,
    /// English.
    En,
}

impl Locale {
    /// The locale as Stripe names it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }
}

/// A checkout for an order of the introductory offer.
#[derive(Debug, Clone, Copy)]
pub struct CheckoutRequest<'a> {
    /// The order: it rides to Stripe and back as the checkout's
    /// reference.
    pub order: &'a OrderId,
    /// The offer, as the catalogue has it now.
    pub offer: &'a Introductory,
    /// Where Stripe sends its payer back, paid or not: the order's page.
    pub return_url: &'a str,
    /// The language of the page.
    pub locale: Locale,
    /// When the checkout can no longer be paid: between 30 minutes and
    /// 24 hours from now, as Stripe allows.
    pub expires_at: UnixTime,
    /// What the page says above its button: the offer's terms in words,
    /// at most [`MAX_SUBMIT_MESSAGE_CHARS`].
    pub terms: &'a str,
}

impl CheckoutRequest<'_> {
    /// The request that opens the checkout: a subscription at the offer's
    /// price, with its coupon taken off the first invoice.
    #[must_use]
    pub fn request(&self) -> Request {
        let order = self.order.to_string();
        Request {
            method: Method::Post,
            path: "/v1/checkout/sessions".to_owned(),
            form: vec![
                ("mode", "subscription".to_owned()),
                // Only a card pays at once: a method that settles later
                // could leave a checkout complete and its order unpaid.
                ("allowed_payment_method_types[0]", "card".to_owned()),
                ("line_items[0][price]", self.offer.price.to_string()),
                ("line_items[0][quantity]", "1".to_owned()),
                ("discounts[0][coupon]", self.offer.coupon.clone()),
                ("client_reference_id", order.clone()),
                ("metadata[moorlight_order]", order.clone()),
                ("subscription_data[metadata][moorlight_order]", order),
                ("success_url", self.return_url.to_owned()),
                ("cancel_url", self.return_url.to_owned()),
                ("locale", self.locale.as_str().to_owned()),
                ("expires_at", self.expires_at.as_secs().to_string()),
                ("custom_text[submit][message]", self.terms.to_owned()),
            ],
        }
    }
}

/// The request that reads the checkout `session`.
#[must_use]
pub fn checkout_state(session: &StripeId) -> Request {
    Request {
        method: Method::Get,
        path: format!("/v1/checkout/sessions/{session}"),
        form: Vec::new(),
    }
}

/// The request that closes the checkout `session`, so that it can no
/// longer be paid. Stripe refuses it for a checkout that is not open: one
/// paid, or closed already.
#[must_use]
pub fn expire_checkout(session: &StripeId) -> Request {
    Request {
        method: Method::Post,
        path: format!("/v1/checkout/sessions/{session}/expire"),
        form: Vec::new(),
    }
}

/// The request that opens a session of the customer portal for
/// `customer`, under `configuration` or, without one, the account's
/// default; Stripe sends its user back to `return_url`.
#[must_use]
pub fn portal_session(
    customer: &StripeId,
    configuration: Option<&StripeId>,
    return_url: &str,
    locale: Locale,
) -> Request {
    let mut form = vec![
        ("customer", customer.to_string()),
        ("return_url", return_url.to_owned()),
        ("locale", locale.as_str().to_owned()),
    ];
    if let Some(configuration) = configuration {
        form.push(("configuration", configuration.to_string()));
    }
    Request {
        method: Method::Post,
        path: "/v1/billing_portal/sessions".to_owned(),
        form,
    }
}

/// The request that reads the account's default configuration of the
/// customer portal, the one a session opened without a configuration is
/// under.
#[must_use]
pub fn default_configuration() -> Request {
    Request {
        method: Method::Get,
        path: "/v1/billing_portal/configurations?is_default=true&limit=1".to_owned(),
        form: Vec::new(),
    }
}

/// The request that makes the configuration of the customer portal under
/// which a subscription can be cancelled, at the end of the period it is
/// in: a payer can change their card and see their invoices, and do
/// nothing else, and there is no page to sign in on.
#[must_use]
pub fn cancel_configuration(return_url: &str) -> Request {
    Request {
        method: Method::Post,
        path: "/v1/billing_portal/configurations".to_owned(),
        form: vec![
            ("features[subscription_cancel][enabled]", "true".to_owned()),
            (
                "features[subscription_cancel][mode]",
                "at_period_end".to_owned(),
            ),
            (
                "features[subscription_cancel][proration_behavior]",
                "none".to_owned(),
            ),
            ("features[subscription_update][enabled]", "false".to_owned()),
            ("features[customer_update][enabled]", "false".to_owned()),
            (
                "features[payment_method_update][enabled]",
                "true".to_owned(),
            ),
            ("features[invoice_history][enabled]", "true".to_owned()),
            ("login_page[enabled]", "false".to_owned()),
            ("default_return_url", return_url.to_owned()),
        ],
    }
}

/// Where a checkout stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutState {
    /// It can be paid.
    Open,
    /// It has been paid, or its payment is under way.
    Complete,
    /// It can no longer be paid.
    Expired,
    /// A state the portal does not know.
    Other,
}

/// A page at Stripe: an address of Stripe's own host for the kind of
/// page, of printable characters that need no escaping in a header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripePage(String);

impl StripePage {
    /// The address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `text` as an address below `prefix`.
    fn read(text: String, prefix: &str) -> Option<Self> {
        let valid = text.len() > prefix.len()
            && text.len() <= MAX_PAGE_CHARS
            && text.starts_with(prefix)
            && text.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&byte)
            });
        valid.then_some(Self(text))
    }
}

/// A checkout, as Stripe tells of one it opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// Its id.
    pub id: StripeId,
    /// Where it stands.
    pub state: CheckoutState,
    /// Its page, while it is open.
    pub page: Option<StripePage>,
    /// When it can no longer be paid.
    pub expires_at: UnixTime,
    /// What its line items cost before discounts, in the currency's
    /// hundredths: for a subscription, what each period costs.
    pub amount_subtotal: Option<u64>,
    /// What it charges now, discounts taken off.
    pub amount_total: Option<u64>,
    /// Its currency, if it is one the portal prices in.
    pub currency: Option<Currency>,
    /// The customer Stripe made for its payer, once it is complete: whom
    /// a customer portal session is opened for. The portal asks for it
    /// when it needs it and keeps it nowhere, as it keeps nothing else
    /// that names a payer at Stripe.
    pub customer: Option<StripeId>,
}

impl Checkout {
    /// Whether it charges what `offer` says: the first period's price now,
    /// and the later periods' price each period, in the offer's currency.
    /// One that does not was opened on a price or coupon at Stripe that is
    /// not the offer's.
    #[must_use]
    pub fn charges_as_offered(&self, offer: &Introductory) -> bool {
        self.amount_total == Some(offer.first_amount)
            && self.amount_subtotal == Some(offer.renewal_amount)
            && self.currency == Some(offer.currency)
    }
}

#[derive(Deserialize)]
struct WrittenCheckout {
    id: StripeId,
    status: Option<String>,
    url: Option<String>,
    expires_at: UnixTime,
    amount_subtotal: Option<u64>,
    amount_total: Option<u64>,
    currency: Option<String>,
    customer: Option<StripeId>,
}

#[derive(Deserialize)]
struct WrittenPortalSession {
    url: String,
}

#[derive(Deserialize)]
struct WrittenConfiguration {
    id: StripeId,
}

#[derive(Deserialize)]
struct WrittenConfigurations {
    data: Vec<WrittenDefault>,
}

#[derive(Deserialize)]
struct WrittenDefault {
    is_default: bool,
    features: WrittenFeatures,
}

#[derive(Deserialize)]
struct WrittenFeatures {
    subscription_cancel: WrittenFeature,
    subscription_update: WrittenFeature,
}

#[derive(Deserialize)]
struct WrittenFeature {
    enabled: bool,
}

#[derive(Deserialize)]
struct WrittenRefusal {
    error: WrittenError,
}

#[derive(Deserialize)]
struct WrittenError {
    #[serde(rename = "type")]
    kind: Option<String>,
    code: Option<String>,
    param: Option<String>,
}

/// Reads a checkout from `reply`: one just opened, or one asked after.
/// An open checkout has a page at Stripe's checkout host.
pub fn read_checkout(reply: &Reply) -> Result<Checkout, ApiError> {
    let written: WrittenCheckout = accepted(reply)?;
    let state = match written.status.as_deref() {
        Some("open") => CheckoutState::Open,
        Some("complete") => CheckoutState::Complete,
        Some("expired") => CheckoutState::Expired,
        _ => CheckoutState::Other,
    };
    let page = match written.url {
        Some(url) => Some(
            StripePage::read(url, CHECKOUT_PAGES)
                .ok_or(ApiError::Unexpected(Malformation::Shape))?,
        ),
        None => None,
    };
    if state == CheckoutState::Open && page.is_none() {
        return Err(ApiError::Unexpected(Malformation::Shape));
    }
    Ok(Checkout {
        id: written.id,
        state,
        page,
        expires_at: written.expires_at,
        amount_subtotal: written.amount_subtotal,
        amount_total: written.amount_total,
        currency: written.currency.as_deref().and_then(Currency::parse),
        customer: written.customer,
    })
}

/// Reads the page of a customer portal session from `reply`.
pub fn read_portal_session(reply: &Reply) -> Result<StripePage, ApiError> {
    let written: WrittenPortalSession = accepted(reply)?;
    StripePage::read(written.url, PORTAL_PAGES).ok_or(ApiError::Unexpected(Malformation::Shape))
}

/// Reads the id of a configuration of the customer portal from `reply`.
pub fn read_configuration(reply: &Reply) -> Result<StripeId, ApiError> {
    let written: WrittenConfiguration = accepted(reply)?;
    Ok(written.id)
}

/// Reads from `reply`, to [`default_configuration`], whether the default
/// configuration of the customer portal holds a subscriber to their
/// subscription: it lets them neither cancel it nor change it. An account
/// without one, whose customer portal was never set up, does not.
pub fn read_default_holds(reply: &Reply) -> Result<bool, ApiError> {
    let written: WrittenConfigurations = accepted(reply)?;
    match written.data.as_slice() {
        [] => Ok(false),
        [default] if default.is_default => Ok(!default.features.subscription_cancel.enabled
            && !default.features.subscription_update.enabled),
        _ => Err(ApiError::Unexpected(Malformation::Shape)),
    }
}

/// The body of `reply` as `T`, if Stripe said yes; its refusal, if it
/// said no.
fn accepted<T: for<'de> Deserialize<'de>>(reply: &Reply) -> Result<T, ApiError> {
    if (200..300).contains(&reply.status) {
        return serde_json::from_slice(&reply.body)
            .map_err(|error| ApiError::Unexpected(Malformation::of(&error)));
    }
    // A refusal that does not read as one is still a refusal, of a kind
    // not known.
    let written = serde_json::from_slice::<WrittenRefusal>(&reply.body).ok();
    let part = |part: Option<String>| part.filter(|text| plain(text));
    let (kind, code, param) = match written {
        Some(WrittenRefusal { error }) => (part(error.kind), part(error.code), part(error.param)),
        None => (None, None, None),
    };
    Err(ApiError::Refused(Refusal {
        status: reply.status,
        kind,
        code,
        param,
    }))
}

/// Whether `text` is short and made of what Stripe's types, codes and
/// parameter names are made of, and so safe to print.
fn plain(text: &str) -> bool {
    (1..=MAX_REFUSAL_PART).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.[]".contains(&byte))
}

#[cfg(test)]
mod tests;
