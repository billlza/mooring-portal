//! Languages and the text of every page.
//!
//! Each language is one value of [`Strings`], so a phrase missing from
//! either language is a compile error. Chinese is the default. Phrases with
//! a value take it through [`fill`] at a `{}` mark; phrases with several,
//! which the two languages put in different orders, take them through
//! [`fill_named`] at marks that name them, such as `{first}`.

mod en;
mod text;
mod zh;

use portal_core::translation::PageLanguage;
use serde::Deserialize;

pub(crate) use text::{Item, Strings};

/// A page language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Lang {
    /// Simplified Chinese, the default.
    Zh,
    /// English.
    En,
}

impl Lang {
    /// The language a `__Host-lang` cookie names; Chinese when there is no
    /// cookie or it names nothing known.
    pub(crate) fn from_cookie(value: Option<&str>) -> Self {
        match value {
            Some("en") => Self::En,
            _ => Self::Zh,
        }
    }

    /// The cookie and form value.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }

    /// The HTML `lang` attribute.
    pub(crate) const fn html_lang(self) -> &'static str {
        match self {
            Self::Zh => "zh-CN",
            Self::En => "en",
        }
    }

    /// The language, as the translations of users' messages are kept by
    /// it.
    pub(crate) const fn page_language(self) -> PageLanguage {
        match self {
            Self::Zh => PageLanguage::Chinese,
            Self::En => PageLanguage::English,
        }
    }

    /// The language the switch offers.
    pub(crate) const fn other(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Zh,
        }
    }

    /// The text of every page.
    pub(crate) const fn strings(self) -> &'static Strings {
        match self {
            Self::Zh => &zh::STRINGS,
            Self::En => &en::STRINGS,
        }
    }
}

/// `phrase` with its `{}` mark replaced by `value`.
pub(crate) fn fill(phrase: &str, value: impl std::fmt::Display) -> String {
    phrase.replacen("{}", &value.to_string(), 1)
}

/// `phrase` with every `{name}` mark replaced by the value `values` give
/// that name.
pub(crate) fn fill_named(phrase: &str, values: &[(&str, &dyn std::fmt::Display)]) -> String {
    values
        .iter()
        .fold(phrase.to_owned(), |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), &value.to_string())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_is_the_default() {
        assert_eq!(Lang::from_cookie(None), Lang::Zh);
        assert_eq!(Lang::from_cookie(Some("fr")), Lang::Zh);
        assert_eq!(Lang::from_cookie(Some("en")), Lang::En);
        assert_eq!(Lang::Zh.other(), Lang::En);
        assert_eq!(Lang::En.other(), Lang::Zh);
        assert_eq!(Lang::En.code(), "en");
        assert_eq!(Lang::Zh.html_lang(), "zh-CN");
        // A page reads the translations kept under its own language.
        for lang in [Lang::Zh, Lang::En] {
            assert_eq!(lang.page_language().code(), lang.code());
        }
    }

    #[test]
    fn phrases_take_their_value_once() {
        assert_eq!(fill("还剩 {} 天", 3), "还剩 3 天");
        assert_eq!(fill("{} and {}", 1), "1 and {}");
    }

    #[test]
    fn named_marks_take_their_values_wherever_they_are() {
        assert_eq!(
            fill_named("{b} then {a}, {b} again", &[("a", &1), ("b", &"two")]),
            "two then 1, two again"
        );
        // A mark no value names stays, so that a test finds it.
        assert_eq!(fill_named("{a} {c}", &[("a", &1)]), "1 {c}");
    }

    /// Every named phrase, filled with the names it is documented to take,
    /// uses each of them and is left with no mark.
    #[test]
    fn every_named_phrase_takes_the_names_it_is_given() {
        for lang in [Lang::Zh, Lang::En] {
            let p = &lang.strings().pay;
            let offer: [(&str, &dyn std::fmt::Display); 6] = [
                ("first", &"£8.00"),
                ("renewal", &"£13.50"),
                ("days", &30),
                ("traffic", &"100 GB"),
                ("periods", &12),
                ("total", &"£156.50"),
            ];
            for (phrase, names) in [
                (p.offer_terms, &["first", "renewal", "days", "traffic"][..]),
                (p.offer_commitment, &["periods", "total"][..]),
                (
                    p.checkout_terms,
                    &["first", "renewal", "days", "traffic", "periods", "total"][..],
                ),
            ] {
                for name in names {
                    assert!(
                        phrase.contains(&format!("{{{name}}}")),
                        "{lang:?}: {phrase}"
                    );
                }
                let filled = fill_named(phrase, &offer);
                assert!(!filled.contains(['{', '}']), "{lang:?}: {filled}");
            }
            let held: [(&str, &dyn std::fmt::Display); 2] = [("paid", &3), ("periods", &12)];
            for phrase in [p.held, p.held_served] {
                assert!(phrase.contains("{periods}"), "{lang:?}: {phrase}");
                assert!(!fill_named(phrase, &held).contains(['{', '}']), "{lang:?}");
            }
            assert!(p.held.contains("{paid}"), "{lang:?}");
        }
    }

    #[test]
    fn every_phrase_with_a_value_has_a_mark() {
        for lang in [Lang::Zh, Lang::En] {
            let t = lang.strings();
            for phrase in [
                t.auth.too_many_attempts,
                t.account.bound_since,
                t.subscription.awaiting_body,
                t.subscription.since,
                t.subscription.counted_through,
                t.subscription.quota_used,
                t.subscription.days_left_one,
                t.subscription.days_left_many,
                t.subscription.as_of,
                t.subscription.resets,
                t.download.checked,
                t.pay.note_refunded_part,
                t.rental.cpu,
                t.rental.gpu,
                t.rental.memory,
                t.rental.storage,
                t.rental.ethernet,
                t.rental.saving,
                t.rental.first_month_saving,
                t.rental.first_month,
                t.rental.placed,
            ] {
                assert_eq!(phrase.matches("{}").count(), 1, "{lang:?}: {phrase}");
            }
            // A plan's terms take its days, then its traffic; a pack's take
            // its traffic alone, since its days are not applied.
            for phrase in [t.pay.terms_month, t.pay.terms_month_auto] {
                assert_eq!(phrase.matches("{}").count(), 2, "{lang:?}: {phrase}");
                assert_eq!(fill(&fill(phrase, 30), "5 GB").matches("{}").count(), 0);
            }
            assert_eq!(t.pay.terms_traffic.matches("{}").count(), 1, "{lang:?}");
        }
    }
}
