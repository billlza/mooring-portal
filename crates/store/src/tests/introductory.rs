//! The introductory offer: who may take it, the checkouts the portal
//! opens for its orders, its first payment and renewals at their two
//! prices, how far a subscriber is through the periods they are held to,
//! and version 10 of the database, which keeps all of it.

use portal_core::payment::stripe::{BillingReason, CheckoutSession, EventKind, Renewal, StripeId};
use portal_core::payment::{OrderId, ReviewReason};
use rusqlite::Connection;

use super::paying::*;
use super::*;
use crate::schema::MIGRATIONS;
use crate::{AccountId, Held, OpenMode, OrderError, Progress, StoreError};

const MONTH: u64 = 30 * 86_400;

/// The checkout `cs_n`, which the portal opened.
fn opened(n: u8) -> StripeId {
    sid(&format!("cs_{n}"))
}

/// A customer bound to `pilotusera` with an order of the offer, `oid(1)`,
/// for which the portal opened the checkout `cs_1`.
fn ordered() -> (Store, Account, OrderId) {
    let mut store = shop();
    let account = customer(&mut store, "a@qq.com", 1, "pilotusera");
    let order = place(&mut store, 1, &intro(), 1);
    assert!(
        store
            .record_checkout(account.id, &order, &opened(1))
            .unwrap()
    );
    (store, account, order)
}

/// What Stripe says when the subscription `sub_1` of the offer begins:
/// £8 on the checkout `cs_1`, paid by `pi_1` with card 1.
fn beginning(order: OrderId) -> [portal_core::payment::stripe::Event; 4] {
    [
        event(1, 60, completed(1, order, &intro())),
        event(2, 61, invoiced("in_1", "sub_1", BillingReason::Create, 800)),
        event(3, 62, invoice_paid_by("in_1", "pi_1")),
        event(4, 63, charged("pi_1", 1)),
    ]
}

/// What Stripe says when `sub_1` renews for the `n`th time, at `amount`.
fn renewal(n: u32, amount: u64) -> [portal_core::payment::stripe::Event; 3] {
    let invoice = format!("in_r{n}");
    let payment = format!("pi_r{n}");
    let after = u64::from(n) * MONTH;
    [
        event(
            100 + 3 * n,
            after,
            invoiced(&invoice, "sub_1", BillingReason::Cycle, amount),
        ),
        event(101 + 3 * n, after + 1, invoice_paid_by(&invoice, &payment)),
        event(102 + 3 * n, after + 2, charged(&payment, 1)),
    ]
}

#[test]
fn the_offer_is_for_a_bound_user_who_never_paid_for_a_month() {
    let mut store = shop();
    let unbound = register(&mut store, "u@qq.com", 9);
    store
        .start_session(&session(&unbound, 9, NOW, 1_000_000))
        .unwrap();
    assert!(!store.introductory_open(unbound.id).unwrap());
    assert!(matches!(
        store.place_order(&digest(9), &intro(), oid(9), at(NOW)),
        Err(OrderError::Unbound)
    ));
    let account = customer(&mut store, "a@qq.com", 1, "pilotusera");
    assert!(store.introductory_open(account.id).unwrap());
    // A month ordered and not paid, or a pack paid, changes nothing.
    let month_order = place(&mut store, 1, &month(), 1);
    let pack_order = place(&mut store, 1, &pack(), 2);
    record_all(
        &mut store,
        &[
            event(1, 10, completed(1, pack_order, &pack())),
            event(2, 11, charged("pi_1", 1)),
        ],
    );
    assert!(store.introductory_open(account.id).unwrap());
    let offer = place(&mut store, 1, &intro(), 3);
    assert_ne!(offer, month_order);
    // A month paid for the user, even one the operator must look at,
    // closes the offer to them.
    let short = CheckoutSession {
        amount_total: Some(1),
        ..checkout(3, month_order, &month())
    };
    record_all(
        &mut store,
        &[event(3, 20, EventKind::CheckoutCompleted(short))],
    );
    assert_eq!(
        progress(&store, &account, month_order),
        Progress::Review(ReviewReason::Amount)
    );
    assert!(!store.introductory_open(account.id).unwrap());
    assert!(matches!(
        store.place_order(&digest(1), &intro(), oid(4), at(NOW)),
        Err(OrderError::NotFirst)
    ));
}

#[test]
fn a_subscription_bought_on_a_payment_link_renews_outside_the_offer_until_set_to_end() {
    let mut store = shop();
    assert!(!store.renewing_outside_offer().unwrap());
    // The offer's own subscriptions are not outside it.
    let (mut store_with_offer, _, order) = ordered();
    record_all(&mut store_with_offer, &beginning(order));
    assert!(!store_with_offer.renewing_outside_offer().unwrap());
    // A renewing month bought on its Payment Link is, while it renews.
    customer(&mut store, "b@qq.com", 2, "pilotuserb");
    let renewing = place(&mut store, 2, &auto(), 5);
    record_all(&mut store, &[event(1, 10, completed(5, renewing, &auto()))]);
    assert!(store.renewing_outside_offer().unwrap());
    // Set to end with its period, it needs no way to cancel.
    record_all(
        &mut store,
        &[event(2, 20, subscription("sub_5", Renewal::Ending))],
    );
    assert!(!store.renewing_outside_offer().unwrap());
    // Its subscriber changed their mind: it renews again.
    record_all(
        &mut store,
        &[event(3, 30, subscription("sub_5", Renewal::Active))],
    );
    assert!(store.renewing_outside_offer().unwrap());
    record_all(
        &mut store,
        &[event(4, 40, subscription("sub_5", Renewal::Ended))],
    );
    assert!(!store.renewing_outside_offer().unwrap());
}

#[test]
fn the_offer_follows_the_mooring_user_not_the_account() {
    let mut store = shop();
    let first = customer(&mut store, "a@qq.com", 1, "pilotusera");
    let paid = place(&mut store, 1, &month(), 1);
    record_all(
        &mut store,
        &[
            event(1, 10, completed(1, paid, &month())),
            event(2, 11, charged("pi_1", 1)),
        ],
    );
    // The user moves to another account: their month went with them.
    store.unbind(&first.code).unwrap();
    let second = customer(&mut store, "b@qq.com", 2, "pilotusera");
    assert!(!store.introductory_open(second.id).unwrap());
    assert!(matches!(
        store.place_order(&digest(2), &intro(), oid(2), at(NOW)),
        Err(OrderError::NotFirst)
    ));
    // The first account, bound to a user who never paid, may take it.
    store
        .bind(&first.code, &user("pilotuserb"), at(NOW))
        .unwrap();
    assert!(store.introductory_open(first.id).unwrap());
}

#[test]
fn a_subscriber_may_not_take_the_offer_beside_a_renewing_plan() {
    let mut store = shop();
    let account = customer(&mut store, "a@qq.com", 1, "pilotusera");
    let renewing = place(&mut store, 1, &auto(), 1);
    record_all(&mut store, &[event(1, 10, completed(1, renewing, &auto()))]);
    // Its month is paid as well, so either refusal would do; the
    // subscription is said first.
    assert!(!store.introductory_open(account.id).unwrap());
    assert!(matches!(
        store.place_order(&digest(1), &intro(), oid(2), at(NOW)),
        Err(OrderError::Renewing)
    ));
}

#[test]
fn an_order_keeps_the_checkout_the_portal_opened_last() {
    let (mut store, account, order) = ordered();
    assert_eq!(
        store.opened_checkout(account.id, &order).unwrap(),
        Some(opened(1))
    );
    // Another in its place.
    assert!(
        store
            .record_checkout(account.id, &order, &opened(2))
            .unwrap()
    );
    assert_eq!(
        store.opened_checkout(account.id, &order).unwrap(),
        Some(opened(2))
    );
    // Nobody else's, and no order of a Payment Link's, takes one.
    let other = customer(&mut store, "b@qq.com", 2, "pilotuserb");
    assert_eq!(store.opened_checkout(other.id, &order).unwrap(), None);
    assert!(!store.record_checkout(other.id, &order, &opened(3)).unwrap());
    let month_order = place(&mut store, 1, &month(), 4);
    assert!(
        !store
            .record_checkout(account.id, &month_order, &opened(4))
            .unwrap()
    );
    assert_eq!(
        store.opened_checkout(account.id, &month_order).unwrap(),
        None
    );
    assert!(
        !store
            .record_checkout(account.id, &oid(30), &opened(5))
            .unwrap()
    );
    // A paid order takes no more.
    let paid = CheckoutSession {
        id: sid("cs_2"),
        ..checkout(2, order, &intro())
    };
    record_all(
        &mut store,
        &[event(1, 10, EventKind::CheckoutCompleted(paid))],
    );
    assert!(
        !store
            .record_checkout(account.id, &order, &opened(6))
            .unwrap()
    );
    assert_eq!(
        store.opened_checkout(account.id, &order).unwrap(),
        Some(opened(2))
    );
}

#[test]
fn the_first_period_is_granted_when_paid_on_the_checkout_opened_at_its_price() {
    let (mut store, account, order) = ordered();
    record_all(&mut store, &beginning(order));
    assert_eq!(
        progress(&store, &account, order),
        Progress::Granted { pulled: false }
    );
    let granted = order_of(&store, &account, order);
    assert_eq!(
        (granted.terms.amount, granted.terms.kind),
        (800, intro().kind)
    );
    assert_eq!(granted.terms, intro());
    // The offer is taken: the user has paid for a month now.
    assert!(!store.introductory_open(account.id).unwrap());
}

#[test]
fn a_payment_on_a_checkout_the_portal_did_not_open_last_waits() {
    for (opened_last, paid_on) in [(Some(2), 1), (None, 1)] {
        let mut store = shop();
        let account = customer(&mut store, "a@qq.com", 1, "pilotusera");
        let order = place(&mut store, 1, &intro(), 1);
        if let Some(n) = opened_last {
            store
                .record_checkout(account.id, &order, &opened(n))
                .unwrap();
        }
        record_all(
            &mut store,
            &[event(1, 10, completed(paid_on, order, &intro()))],
        );
        assert_eq!(
            progress(&store, &account, order),
            Progress::Review(ReviewReason::Link),
            "{opened_last:?}"
        );
    }
    // A checkout at the price of a later period is not the first's.
    let (mut store, account, order) = ordered();
    let dear = CheckoutSession {
        amount_total: Some(1350),
        ..checkout(1, order, &intro())
    };
    record_all(
        &mut store,
        &[event(1, 10, EventKind::CheckoutCompleted(dear))],
    );
    assert_eq!(
        progress(&store, &account, order),
        Progress::Review(ReviewReason::Amount)
    );
}

#[test]
fn each_later_period_is_granted_at_the_renewal_price_and_counted() {
    let (mut store, account, order) = ordered();
    record_all(&mut store, &beginning(order));
    let renewed = store.renewals_of(account.id).unwrap();
    assert_eq!(renewed.len(), 1);
    assert_eq!(
        renewed[0].held,
        Some(Held {
            paid: 1,
            periods: 12
        })
    );
    let committed = store.committed_subscription(account.id).unwrap().unwrap();
    assert_eq!(committed.began_with, sid("cs_1"));
    assert_eq!(committed.state, Renewal::Active);
    assert!(!committed.held.served());
    for n in 1..=11 {
        record_all(&mut store, &renewal(n, 1350));
        let made = OrderId::for_renewal(&sid(&format!("in_r{n}")));
        let order_made = order_of(&store, &account, made);
        assert_eq!(
            order_made.progress,
            Progress::Granted { pulled: false },
            "{n}"
        );
        assert_eq!(order_made.terms, intro().renewed(), "{n}");
        assert_eq!(order_made.renewal_of, Some(order));
        let held = store
            .committed_subscription(account.id)
            .unwrap()
            .unwrap()
            .held;
        assert_eq!(held.paid, n + 1);
        // Served once the twelfth period is paid: cancelled then, the
        // subscription ends with it.
        assert_eq!(held.served(), n == 11, "{n}");
    }
    // A renewal at the first period's price is not one.
    record_all(&mut store, &renewal(12, 800));
    let cheap = OrderId::for_renewal(&sid("in_r12"));
    assert_eq!(
        progress(&store, &account, cheap),
        Progress::Review(ReviewReason::Amount)
    );
    assert_eq!(
        store
            .committed_subscription(account.id)
            .unwrap()
            .unwrap()
            .held
            .paid,
        13
    );
    // Ending, and then ended, as Stripe tells.
    record_all(
        &mut store,
        &[event(
            500,
            13 * MONTH,
            subscription("sub_1", Renewal::Ending),
        )],
    );
    assert_eq!(
        store
            .committed_subscription(account.id)
            .unwrap()
            .unwrap()
            .state,
        Renewal::Ending
    );
    record_all(
        &mut store,
        &[event(
            501,
            14 * MONTH,
            subscription("sub_1", Renewal::Ended),
        )],
    );
    assert_eq!(store.committed_subscription(account.id).unwrap(), None);
    assert_eq!(store.renewals_of(account.id).unwrap(), []);
}

#[test]
fn mooring_is_told_of_the_offer_as_a_month_that_renews_at_each_price_paid() {
    let (mut store, _, order) = ordered();
    record_all(&mut store, &beginning(order));
    record_all(&mut store, &renewal(1, 1350));
    store.set_pull_token(&digest(77), at(NOW)).unwrap();
    let pulled = store
        .pull_entitlements(&digest(77), 0, 10, at(NOW + 5 * MONTH))
        .unwrap();
    let granted: Vec<_> = pulled
        .entries
        .iter()
        .map(|entry| (entry.order, entry.terms.kind.as_str(), entry.terms.amount))
        .collect();
    assert_eq!(
        granted,
        [
            (order, "month_auto", 800),
            (OrderId::for_renewal(&sid("in_r1")), "month_auto", 1350),
        ]
    );
}

#[test]
fn an_accounts_checkouts_go_with_it() {
    let (mut store, account, order) = ordered();
    store.delete_account(&account.code).unwrap();
    assert_eq!(store.opened_checkout(account.id, &order).unwrap(), None);
    let left: i64 = store
        .conn
        .query_row("SELECT count(*) FROM checkouts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn what_is_stored_of_the_offer_is_checked_as_it_is_read() {
    let (store, account, order) = ordered();
    for (page, renewal_amount, periods) in [
        ("introductory", None, Some(12)),
        ("introductory", Some(1350), None),
        ("plink_1month", Some(1350), Some(12)),
        ("introductory", Some(1350), Some(-1)),
        ("introductory", Some(-1), Some(12)),
    ] {
        // The table's own checks refuse what is not positive; a broken
        // file could hold it all the same.
        store
            .conn
            .execute_batch("PRAGMA ignore_check_constraints = 1")
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE orders SET payment_link_id = ?2, renewal_amount = ?3, periods = ?4
                 WHERE id = ?1",
                rusqlite::params![order.as_str(), page, renewal_amount, periods],
            )
            .unwrap();
        store
            .conn
            .execute_batch("PRAGMA ignore_check_constraints = 0")
            .unwrap();
        assert!(
            matches!(
                store.order_of(account.id, &order),
                Err(StoreError::Corrupt { .. })
            ),
            "{page} {renewal_amount:?} {periods:?}"
        );
    }
    store
        .conn
        .execute(
            "UPDATE checkouts SET session = 'cs 1' WHERE order_id = ?1",
            [order.as_str()],
        )
        .unwrap();
    assert!(matches!(
        store.opened_checkout(account.id, &order),
        Err(StoreError::Corrupt { .. })
    ));
}

/// The steps `docs/deploy.md` gives to take a version 10 database back to
/// version 9, for the program before the introductory offer.
pub(super) const ROLLBACK_TO_9: &str = "DROP TABLE checkouts;
                             ALTER TABLE orders DROP COLUMN periods;
                             ALTER TABLE orders DROP COLUMN renewal_amount;
                             PRAGMA user_version = 9;";

#[test]
fn version_10_comes_of_version_9_with_its_orders_and_goes_back_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let version_9 = dir.path().join("version-9.db");
    {
        let conn = Connection::open(&version_9).unwrap();
        for sql in &MIGRATIONS[..9] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();
    }
    // The portal opens only a file of its owner's.
    let upgraded = new_file(&dir);
    {
        let conn = Connection::open(&upgraded).unwrap();
        for sql in &MIGRATIONS[..9] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();
        conn.execute(
            "INSERT INTO accounts (code, email, password_hash, created_at, password_changed_at)
             VALUES ('0000-0000-0001', 'a@qq.com', ?1, ?2, ?2)",
            rusqlite::params![hash("first").as_str(), NOW.cast_signed()],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO bindings (account_id, mooring_user, bound_at)
                 VALUES (1, 'pilotusera', 1);
             INSERT INTO payment_mode (id, livemode) VALUES (1, 0);
             INSERT INTO orders (id, account_id, mooring_user, plan, plan_kind, days,
                 traffic_bytes, amount, currency, payment_link_id, created_at, state, paid_at,
                 session, payment_intent)
                 VALUES ('11111111111111111111', 1, 'pilotusera', 'month', 'month', 30,
                         100000000000, 800, 'gbp', 'plink_1month', 5, 'paid', 6, 'cs_9', 'pi_9');",
        )
        .unwrap();
    }
    let store = Store::open(&upgraded, OpenMode::Existing).unwrap();
    let version: i64 = store
        .conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(usize::try_from(version).unwrap(), MIGRATIONS.len());
    assert_eq!(MIGRATIONS.len(), 11);
    // An order of before is one on a Payment Link, and its month counts.
    let account = AccountId(1);
    let kept = store.order_of(account, &oid(1)).unwrap().unwrap();
    assert_eq!(kept.terms, month());
    assert!(!store.introductory_open(account).unwrap());
    drop(store);
    // Back, as `docs/deploy.md` says, with nothing of the offer in it.
    let conn = Connection::open(&upgraded).unwrap();
    conn.execute_batch(ROLLBACK_TO_10).unwrap();
    conn.execute_batch(ROLLBACK_TO_9).unwrap();
    drop(conn);
    assert_eq!(schema(&upgraded), schema(&version_9));
    let store = Store::open(&upgraded, OpenMode::Existing).unwrap();
    assert_eq!(
        store.order_of(account, &oid(1)).unwrap().unwrap().terms,
        month()
    );
}

#[test]
fn a_checkout_returning_after_binding_or_first_payment_changed_is_not_delivered() {
    let (mut store, account, order) = ordered();
    store.unbind(&account.code).unwrap();
    assert!(
        !store
            .record_checkout(account.id, &order, &opened(2))
            .unwrap()
    );
    store
        .bind(&account.code, &user("pilotusera"), at(NOW))
        .unwrap();
    let other = place(&mut store, 1, &month(), 2);
    record_all(&mut store, &[event(3, 3, completed(3, other, &month()))]);
    assert!(
        !store
            .record_checkout(account.id, &order, &opened(2))
            .unwrap()
    );
    assert_eq!(
        store.opened_checkout(account.id, &order).unwrap(),
        Some(opened(1))
    );
}
