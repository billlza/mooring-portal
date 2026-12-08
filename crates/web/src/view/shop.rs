//! What the pages say about plans and orders.
//!
//! A page states where an order stands as the store reads it, and no
//! more: "handed over" means Mooring has fetched the order, not that the
//! service is extended, which only the next snapshot can show.

use portal_core::payment::stripe::Renewal;
use portal_core::payment::{Catalogue, Introductory, OrderTerms, Plan, PlanKind, Sold};
use portal_core::snapshot::MooringUserId;
use portal_store::{AutoRenewal, Held, Order, Progress};

use super::Tone;
use crate::format::{beijing, bytes, money};
use crate::i18n::{Lang, Strings, fill, fill_named};

/// A plan on offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanView {
    /// The plan's id, as the order form names it.
    pub(crate) id: String,
    pub(crate) name: &'static str,
    pub(crate) terms: String,
    pub(crate) price: String,
    /// It renews by itself, and the account already has such a plan.
    pub(crate) blocked: bool,
}

/// What `terms` buy, in the language of `t`: the kind's name, and its
/// days and traffic. A pack's days are left out: Mooring counts a pack
/// only in the billing cycle it grants it in, and applies no days (the
/// operator's decision of 2026-11-12). An order of the introductory offer,
/// or a renewal of one, renews as any month does; its price is its own.
fn describe(terms: &OrderTerms, t: &Strings) -> (&'static str, String) {
    let traffic = bytes(terms.traffic_bytes);
    let period = |phrase: &str| fill(&fill(phrase, terms.days), &traffic);
    match (terms.kind, &terms.sold) {
        (PlanKind::MonthAuto, Sold::Introductory(_)) => {
            (t.pay.kind_introductory, period(t.pay.terms_month_auto))
        }
        (PlanKind::Month, _) => (t.pay.kind_month, period(t.pay.terms_month)),
        (PlanKind::MonthAuto, _) => (t.pay.kind_month_auto, period(t.pay.terms_month_auto)),
        (PlanKind::Traffic, _) => (t.pay.kind_traffic, fill(t.pay.terms_traffic, &traffic)),
    }
}

/// The values the offer's phrases take: its prices, its periods and what
/// each buys.
fn offer_values(offer: &Introductory) -> [(&'static str, String); 6] {
    [
        ("first", money(offer.first_amount, offer.currency)),
        ("renewal", money(offer.renewal_amount, offer.currency)),
        ("days", offer.days.to_string()),
        ("traffic", bytes(offer.traffic_bytes)),
        ("periods", offer.periods.to_string()),
        ("total", money(offer.committed_amount(), offer.currency)),
    ]
}

/// `phrase` with the offer's values in it.
fn offer_phrase(phrase: &str, offer: &Introductory) -> String {
    let values = offer_values(offer);
    let named: Vec<(&str, &dyn std::fmt::Display)> = values
        .iter()
        .map(|(name, value)| (*name, value as &dyn std::fmt::Display))
        .collect();
    fill_named(phrase, &named)
}

/// The introductory offer as a page shows it: to an account that may take
/// it, and to anyone on the plans page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfferView {
    /// Its id, as the order form names it.
    pub(crate) id: String,
    pub(crate) name: &'static str,
    /// The first period's price.
    pub(crate) price: String,
    /// What it costs and buys, period by period.
    pub(crate) terms: String,
    /// What its subscriber is held to, and when they may cancel.
    pub(crate) commitment: String,
    /// Who may take it.
    pub(crate) who: &'static str,
}

impl OfferView {
    /// `offer` in the language of `t`.
    pub(crate) fn of(offer: &Introductory, t: &Strings) -> Self {
        Self {
            id: offer.id.to_string(),
            name: t.pay.kind_introductory,
            price: money(offer.first_amount, offer.currency),
            terms: offer_phrase(t.pay.offer_terms, offer),
            commitment: offer_phrase(t.pay.offer_commitment, offer),
            who: t.pay.offer_who,
        }
    }
}

/// What the checkout of an order of `offer` says above its button at
/// Stripe, in the language of `t`: everything its payer is held to.
pub(crate) fn checkout_terms(offer: &Introductory, t: &Strings) -> String {
    offer_phrase(t.pay.checkout_terms, offer)
}

impl PlanView {
    /// `plan` as a page lists it; `renewing` says the account has a plan
    /// that renews by itself.
    pub(crate) fn of(plan: &Plan, renewing: bool, t: &Strings) -> Self {
        let terms = OrderTerms::of(plan);
        let (name, described) = describe(&terms, t);
        Self {
            id: plan.id.to_string(),
            name,
            terms: described,
            price: money(plan.amount, plan.currency),
            blocked: renewing && plan.kind.renews(),
        }
    }
}

/// An order as its owner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrderView {
    pub(crate) id: String,
    pub(crate) name: &'static str,
    pub(crate) terms: String,
    pub(crate) price: String,
    pub(crate) received: Option<String>,
    pub(crate) placed: String,
    pub(crate) paid: Option<String>,
    pub(crate) state: &'static str,
    pub(crate) tone: Tone,
    /// What its state means for its owner, and what has happened to the
    /// money since.
    pub(crate) notes: Vec<String>,
    /// A subscription's renewal made it; nobody placed it.
    pub(crate) renewal: bool,
}

impl OrderView {
    /// `order` in the language of `t`.
    pub(crate) fn of(order: &Order, t: &Strings) -> Self {
        let p = &t.pay;
        let (name, terms) = describe(&order.terms, t);
        let (state, tone, note) = match order.progress {
            Progress::Pending => (p.state_pending, Tone::Neutral, None),
            Progress::Superseded => (p.state_superseded, Tone::Neutral, Some(p.note_superseded)),
            Progress::Checking => (p.state_checking, Tone::Warn, Some(p.note_checking)),
            Progress::Granted { pulled: false } => {
                (p.state_granted, Tone::Good, Some(p.note_granted))
            }
            Progress::Granted { pulled: true } => (p.state_pulled, Tone::Good, Some(p.note_pulled)),
            // Why it waits is the operator's to explain: the reasons are
            // about the payment's inside, and one of them is a ban.
            Progress::Review(_) => (p.state_review, Tone::Warn, Some(p.note_review)),
            Progress::Returned => (p.state_returned, Tone::Neutral, Some(p.note_returned)),
        };
        let mut notes: Vec<String> = note.map(str::to_owned).into_iter().collect();
        if order.refunded_in_full {
            // A granted order gives no more from the refund on: Mooring
            // takes back what is not yet used (the operator's decision of
            // 2026-11-12). One never granted gave nothing.
            let gave = matches!(order.progress, Progress::Granted { .. });
            let note = if gave {
                p.note_taken_back
            } else {
                p.note_refunded_full
            };
            notes.push(note.to_owned());
        } else if order.refunded > 0 {
            let refunded = match order.received_currency {
                Some(currency) => money(order.refunded, currency),
                None => fill(p.unknown_currency_amount, order.refunded),
            };
            notes.push(fill(p.note_refunded_part, refunded));
        }
        if order.disputed {
            notes.push(p.note_disputed.to_owned());
        }
        Self {
            id: order.id.to_string(),
            name,
            terms,
            price: money(order.terms.amount, order.terms.currency),
            received: order
                .received_amount
                .map(|amount| match order.received_currency {
                    Some(currency) => money(amount, currency),
                    None => fill(p.unknown_currency_amount, amount),
                }),
            placed: beijing(order.created_at),
            paid: order.paid_at.map(beijing),
            state,
            tone,
            notes,
            renewal: order.renewal_of.is_some(),
        }
    }
}

/// What an order's page offers to do about its payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PayAction {
    /// Nothing: it is paid.
    None,
    /// Pay it, at this address on Stripe's site.
    Pay(String),
    /// Pay it on a checkout the portal opens at Stripe, by sending the
    /// order's own page a form: an order of the introductory offer, whose
    /// payer is held to what this says.
    Checkout(String),
    /// It can no longer be paid: it is of the introductory offer, which
    /// its account may no longer take.
    NotFirst,
    /// It can no longer be paid: the catalogue's terms for its plan, or
    /// the account's binding, are not what they were when it was placed.
    Stale,
}

impl PayAction {
    /// What to offer for `order`, of an account now bound to `bound_to`
    /// that may take the introductory offer if `introductory_open`.
    pub(crate) fn of(
        order: &Order,
        catalogue: &Catalogue,
        bound_to: Option<&MooringUserId>,
        introductory_open: bool,
        lang: Lang,
    ) -> Self {
        if order.progress != Progress::Pending {
            return Self::None;
        }
        if bound_to != Some(&order.user) {
            return Self::Stale;
        }
        match &order.terms.sold {
            Sold::OnLink(_) => {
                let standing = catalogue
                    .plan(order.terms.plan.as_str())
                    .filter(|plan| OrderTerms::of(plan) == order.terms);
                match standing {
                    // The order's id rides to Stripe and back as the
                    // payment's reference. Neither it nor the language
                    // needs escaping.
                    Some(plan) => Self::Pay(format!(
                        "{}?client_reference_id={}&locale={}",
                        plan.payment_link,
                        order.id,
                        lang.code()
                    )),
                    None => Self::Stale,
                }
            }
            Sold::Introductory(_) => match catalogue.introductory() {
                Some(offer) if OrderTerms::introductory(offer) == order.terms => {
                    if introductory_open {
                        Self::Checkout(offer_phrase(lang.strings().pay.offer_commitment, offer))
                    } else {
                        Self::NotFirst
                    }
                }
                _ => Self::Stale,
            },
        }
    }
}

/// How a subscriber to the introductory offer stands, and the way to the
/// page at Stripe the portal opens for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldView {
    /// How many of the periods they are held to are paid, and whether they
    /// may cancel.
    pub(crate) progress: String,
    /// What the way to the page says.
    pub(crate) button: &'static str,
}

impl HeldView {
    /// A subscriber `held` so far, in the language of `t`.
    pub(crate) fn of(held: Held, t: &Strings) -> Self {
        if held.served() {
            Self {
                progress: fill_named(t.pay.held_served, &[("periods", &held.periods)]),
                button: t.pay.manage,
            }
        } else {
            Self {
                progress: fill_named(
                    t.pay.held,
                    &[("paid", &held.paid), ("periods", &held.periods)],
                ),
                button: t.pay.manage_held,
            }
        }
    }
}

/// Where the account's plan that renews by itself is managed, at Stripe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Manage {
    /// Nowhere the page can send it: it has none, or the catalogue names
    /// no page for it.
    None,
    /// At the catalogue's page, where its payer signs in.
    SignIn(String),
    /// On a page the portal opens for a subscriber to the introductory
    /// offer.
    Opened(HeldView),
}

/// Account billing is available even after service is unbound.
pub(crate) struct BillingView {
    pub(crate) subscriptions: Vec<SubscriptionBill>,
    pub(crate) orders: Vec<OrderView>,
    pub(crate) order_pages: bool,
}

pub(crate) struct SubscriptionBill {
    pub(crate) order: String,
    pub(crate) state: &'static str,
    pub(crate) manage: Manage,
    pub(crate) open: bool,
}

impl BillingView {
    pub(crate) fn of(
        catalogue: Option<&Catalogue>,
        orders: &[Order],
        subscriptions: &[AutoRenewal],
        t: &Strings,
    ) -> Option<Self> {
        if orders.is_empty() && subscriptions.is_empty() {
            return None;
        }
        let subscriptions = subscriptions
            .iter()
            .map(|sub| {
                let open = sub.state != Renewal::Ended;
                let state = match sub.state {
                    Renewal::Active => t.pay.renewing_active,
                    Renewal::Ending => t.pay.renewing_ending,
                    Renewal::Ended => t.pay.renewing_ended,
                };
                let manage = if open {
                    match (sub.held, catalogue) {
                        (Some(held), Some(cat))
                            if sub.portal_checkout && cat.introductory().is_some() =>
                        {
                            Manage::Opened(HeldView::of(held, t))
                        }
                        (None, Some(cat)) => cat
                            .manage_url()
                            .map_or(Manage::None, |url| Manage::SignIn(url.to_owned())),
                        _ => Manage::None,
                    }
                } else {
                    Manage::None
                };
                SubscriptionBill {
                    order: sub.order.to_string(),
                    state,
                    manage,
                    open,
                }
            })
            .collect();
        Some(Self {
            subscriptions,
            orders: orders.iter().map(|o| OrderView::of(o, t)).collect(),
            order_pages: catalogue.is_some(),
        })
    }
}

/// Offers available to a bound account.
pub(crate) struct ShopView {
    pub(crate) plans: Vec<PlanView>,
    pub(crate) offer: Option<OfferView>,
    pub(crate) test_mode: bool,
}

impl ShopView {
    pub(crate) fn of(
        catalogue: &Catalogue,
        renewing: bool,
        introductory_open: bool,
        t: &Strings,
    ) -> Self {
        Self {
            plans: catalogue
                .plans()
                .iter()
                .map(|plan| PlanView::of(plan, renewing, t))
                .collect(),
            offer: catalogue
                .introductory()
                .filter(|_| introductory_open)
                .map(|offer| OfferView::of(offer, t)),
            test_mode: !catalogue.livemode(),
        }
    }
}

#[cfg(test)]
mod tests;
