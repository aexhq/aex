mod common;
use aex_server::{
    App,
    billing::{self, BillingSettings, Meter, Rate, Reservation, UsageReport},
    config::Config,
    identity, payments,
    store::now,
};
use serde_json::json;
use sqlx::Row;

async fn app() -> (tempfile::TempDir, App, String) {
    let dir = tempfile::tempdir().unwrap();
    let mut config: Config =
        serde_json::from_str(include_str!("../../../examples/config.json")).unwrap();
    config.data_dir = dir.path().into();
    config.billing = Some(serde_json::from_value(json!({
        "pricebook":{"id":"test-v1","rates":{
            "turn_ms":{"micro_usd":1,"units":3}, "sandbox_ms":{"micro_usd":2,"units":1},
            "attachment_byte_secs":{"micro_usd":1,"units":1000}, "egress_bytes":{"micro_usd":1,"units":1}}},
        "max_turn_secs":120,"payments":null
    })).unwrap());
    let app = App::open(
        config,
        "b".repeat(32),
        "o".repeat(32),
        common::database(dir.path()).await,
        "s".repeat(32),
    )
    .await
    .unwrap();
    let account = app.store.create_account(&app.config.limits).await.unwrap();
    billing::settings(
        &app,
        &account,
        BillingSettings {
            pricebook: "test-v1".into(),
            spend_limit_micro_usd: 1_000_000,
        },
    )
    .await
    .unwrap();
    (dir, app, account)
}
async fn reserve(
    app: &App,
    account: &str,
    id: &str,
    meter: Meter,
    units: i64,
    ceiling: Option<i64>,
) -> aex_server::error::Result<bool> {
    let mut tx = app.store.0.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    let result = billing::reserve_in(
        &mut tx,
        account,
        Reservation {
            id,
            resource: id,
            meter,
            max_units: units,
            max_cost: ceiling,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(result)
}

#[tokio::test]
async fn concurrent_reservations_cannot_spend_the_same_credit_and_cumulative_rating_preserves_fractions()
 {
    let (_dir, app, account) = app().await;
    billing::adjust(&app.store, &account, "grant", 10, "test credit")
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        reserve(&app, &account, "one", Meter::TurnMs, 30, Some(10)),
        reserve(&app, &account, "two", Meter::TurnMs, 30, Some(10))
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let id = if a.is_ok() { "one" } else { "two" };
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .available_micro_usd,
        0
    );
    for units in [1, 2, 4] {
        billing::meter(
            &app.store,
            &UsageReport {
                id: format!("{id}:{units}"),
                reservation: id.into(),
                units,
                terminal: false,
            },
        )
        .await
        .unwrap();
    }
    let report = UsageReport {
        id: "final".into(),
        reservation: id.into(),
        units: 8,
        terminal: true,
    };
    billing::meter(&app.store, &report).await.unwrap();
    billing::meter(&app.store, &report).await.unwrap();
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(
        (
            wallet.balance_micro_usd,
            wallet.reserved_micro_usd,
            wallet.spent_this_month_micro_usd
        ),
        (8, 0, 2)
    );
    assert!(
        billing::meter(
            &app.store,
            &UsageReport {
                id: "final".into(),
                reservation: id.into(),
                units: 9,
                terminal: true
            }
        )
        .await
        .is_err()
    );
    assert!(
        billing::meter(
            &app.store,
            &UsageReport {
                id: "late".into(),
                reservation: id.into(),
                units: 9,
                terminal: true
            }
        )
        .await
        .is_err()
    );
    let sum: i64 =
        sqlx::query_scalar("SELECT sum(delta)::bigint FROM credit_ledger WHERE account=$1")
            .bind(&account)
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(sum, wallet.balance_micro_usd);
    assert!(
        sqlx::query("UPDATE credit_ledger SET delta=0 WHERE account=$1")
            .bind(&account)
            .execute(&app.store.0)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM metered_usage")
            .execute(&app.store.0)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn price_acceptance_cost_ceiling_monthly_limit_and_immutable_prices_are_enforced() {
    let (_dir, app, account) = app().await;
    billing::adjust(&app.store, &account, "grant", 100, "test credit")
        .await
        .unwrap();
    assert!(
        reserve(&app, &account, "missing-ceiling", Meter::TurnMs, 3, None)
            .await
            .is_err()
    );
    assert!(
        reserve(&app, &account, "small-ceiling", Meter::TurnMs, 9, Some(2))
            .await
            .is_err()
    );
    billing::settings(
        &app,
        &account,
        BillingSettings {
            pricebook: "test-v1".into(),
            spend_limit_micro_usd: 2,
        },
    )
    .await
    .unwrap();
    assert!(
        reserve(&app, &account, "monthly-limit", Meter::TurnMs, 9, Some(10))
            .await
            .is_err()
    );
    assert!(
        billing::settings(
            &app,
            &account,
            BillingSettings {
                pricebook: "unpublished".into(),
                spend_limit_micro_usd: 10
            }
        )
        .await
        .is_err()
    );
    let mut changed = app.config.billing.clone().unwrap();
    changed
        .pricebook
        .rates
        .get_mut(&Meter::TurnMs)
        .unwrap()
        .micro_usd = 3;
    assert!(billing::initialize(&app.store, &changed).await.is_err());
    let preview = app.store.create_account(&app.config.limits).await.unwrap();
    assert!(
        !reserve(&app, &preview, "free", Meter::TurnMs, 9, None)
            .await
            .unwrap()
    );
    assert!(matches!(
        billing::wallet(&app, &preview).await.unwrap().mode,
        billing::BillingMode::Preview
    ));
    assert!(
        Rate {
            micro_usd: i64::MAX,
            units: 1
        }
        .rate(i64::MAX)
        .is_err()
    );
}

async fn pending_topup(app: &App, account: &str, id: &str) {
    sqlx::query("INSERT INTO topups(id,account,client_key,amount_cents,state,created) VALUES($1,$2,$1,1000,'creating',$3)")
        .bind(id).bind(account).bind(now()).execute(&app.store.0).await.unwrap();
}
fn checkout_event(
    account: &str,
    topup: &str,
    status: &str,
    id: &str,
    kind: &str,
) -> serde_json::Value {
    json!({"id":id,"type":kind,"data":{"object":{"id":format!("cs_{topup}"),"mode":"payment","amount_total":1000,"currency":"usd","payment_status":status,"payment_intent":format!("pi_{topup}"),"metadata":{"aex_topup":topup,"aex_account":account}}}})
}

#[tokio::test]
async fn concurrent_payment_replay_recovers_a_receipt_outage_without_repeating_credit() {
    let (directory, mut app, account) = app().await;
    pending_topup(&app, &account, "receipt-outage").await;
    let paid = checkout_event(
        &account,
        "receipt-outage",
        "paid",
        "evt_receipt_outage",
        "checkout.session.async_payment_succeeded",
    );
    sqlx::query("CREATE FUNCTION reject_payment_receipt_fixture() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected payment receipt outage'; END; $$")
        .execute(&app.store.0).await.unwrap();
    sqlx::query("CREATE TRIGGER payment_receipt_fixture BEFORE INSERT ON payment_events FOR EACH ROW EXECUTE FUNCTION reject_payment_receipt_fixture()")
        .execute(&app.store.0).await.unwrap();
    for outage in [true, false] {
        if !outage {
            sqlx::query("DROP TRIGGER payment_receipt_fixture ON payment_events")
                .execute(&app.store.0)
                .await
                .unwrap();
            sqlx::query("DROP FUNCTION reject_payment_receipt_fixture()")
                .execute(&app.store.0)
                .await
                .unwrap();
        }
        let start = std::sync::Arc::new(tokio::sync::Barrier::new(33));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let app = app.clone();
            let paid = paid.clone();
            let start = start.clone();
            tasks.spawn(async move {
                start.wait().await;
                payments::event(&app, &paid).await
            });
        }
        start.wait().await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(result) = tasks.join_next().await {
                assert_eq!(result.unwrap().is_err(), outage);
            }
        })
        .await
        .unwrap();
        let receipts: i64 =
            sqlx::query_scalar("SELECT count(*) FROM payment_events WHERE id='evt_receipt_outage'")
                .fetch_one(&app.store.0)
                .await
                .unwrap();
        assert_eq!(receipts, i64::from(!outage));
        let ledger: (i64, i64) = sqlx::query_as(
            "SELECT count(*),sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind='topup'",
        )
        .bind(&account)
        .fetch_one(&app.store.0)
        .await
        .unwrap();
        assert_eq!(ledger, (1, 10_000_000));
        assert_eq!(
            billing::wallet(&app, &account)
                .await
                .unwrap()
                .balance_micro_usd,
            10_000_000
        );
    }
    app.store.0.close().await;
    app.store = aex_server::store::Store::open(&common::database(directory.path()).await)
        .await
        .unwrap();
    payments::event(&app, &paid).await.unwrap();
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        10_000_000
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn paid_webhooks_credit_once_ignore_delayed_expiry_and_refunds_settle_only_at_terminal_state()
{
    let (_dir, app, account) = app().await;
    pending_topup(&app, &account, "payment").await;
    let unpaid = checkout_event(
        &account,
        "payment",
        "unpaid",
        "evt_unpaid",
        "checkout.session.completed",
    );
    payments::event(&app, &unpaid).await.unwrap();
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        0
    );
    let paid = checkout_event(
        &account,
        "payment",
        "paid",
        "evt_paid",
        "checkout.session.async_payment_succeeded",
    );
    let (a, b) = tokio::join!(payments::event(&app, &paid), payments::event(&app, &paid));
    a.unwrap();
    b.unwrap();
    payments::event(
        &app,
        &checkout_event(
            &account,
            "payment",
            "unpaid",
            "evt_expired",
            "checkout.session.expired",
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        10_000_000
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM topups WHERE id='payment'")
            .fetch_one(&app.store.0)
            .await
            .unwrap(),
        "paid"
    );
    // The persisted intent reserves funds before Stripe dispatch. Exercise reordered provider receipts.
    sqlx::query("INSERT INTO credit_refunds(id,account,topup,client_key,amount_cents,state,created) VALUES('refund_1',$1,'payment','r',500,'creating',$2)").bind(&account).bind(now()).execute(&app.store.0).await.unwrap();
    sqlx::query("UPDATE wallets SET reserved=5000000 WHERE account=$1")
        .bind(&account)
        .execute(&app.store.0)
        .await
        .unwrap();
    let event = |id: &str, status: &str| json!({"id":id,"type":"refund.updated","data":{"object":{"id":"re_1","amount":500,"currency":"usd","payment_intent":"pi_payment","status":status,"metadata":{"aex_refund":"refund_1"}}}});
    payments::event(&app, &event("refund_pending", "pending"))
        .await
        .unwrap();
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .reserved_micro_usd,
        5_000_000
    );
    payments::event(&app, &event("refund_succeeded", "succeeded"))
        .await
        .unwrap();
    payments::event(&app, &event("refund_old", "pending"))
        .await
        .unwrap();
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(
        (wallet.balance_micro_usd, wallet.reserved_micro_usd),
        (5_000_000, 0)
    );
    let row = sqlx::query("SELECT refunded_cents FROM topups WHERE id='payment'")
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    assert_eq!(row.get::<i64, _>("refunded_cents"), 500);
}

#[tokio::test]
async fn distinct_concurrent_refund_receipts_release_one_hold_and_preserve_terminal_state() {
    let (_directory, app, account) = app().await;
    pending_topup(&app, &account, "payment").await;
    payments::event(
        &app,
        &checkout_event(
            &account,
            "payment",
            "paid",
            "paid",
            "checkout.session.completed",
        ),
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO credit_refunds(id,account,topup,client_key,amount_cents,state,created) VALUES('refund_1',$1,'payment','r',500,'creating',$2)")
        .bind(&account).bind(now()).execute(&app.store.0).await.unwrap();
    sqlx::query("UPDATE wallets SET reserved=5000000 WHERE account=$1")
        .bind(&account)
        .execute(&app.store.0)
        .await
        .unwrap();
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(33));
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..32 {
        let app = app.clone();
        let start = start.clone();
        tasks.spawn(async move {
            let event = json!({"id":format!("refund_event_{index}"),"type":"refund.updated","data":{"object":{
                "id":"re_1","amount":500,"currency":"usd","payment_intent":"pi_payment",
                "status":if index % 2 == 0 {"pending"} else {"succeeded"},
                "metadata":{"aex_refund":"refund_1"}
            }}});
            start.wait().await;
            payments::event(&app, &event).await
        });
    }
    start.wait().await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
    })
    .await
    .unwrap();
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(
        (wallet.balance_micro_usd, wallet.reserved_micro_usd),
        (5_000_000, 0)
    );
    let financial: (i64, i64) = sqlx::query_as(
        "SELECT count(*),sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind='refund'",
    )
    .bind(&account)
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(financial, (1, -5_000_000));
    let state: (String, i64) = sqlx::query_as(
        "SELECT r.state,t.refunded_cents FROM credit_refunds r JOIN topups t ON t.id=r.topup WHERE r.id='refund_1'",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(state, ("succeeded".into(), 500));
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM payment_events WHERE kind='refund.updated'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(receipts, 32);
    app.store.0.close().await;
}

#[tokio::test]
async fn dispute_callbacks_preserve_negative_balances_suspend_new_spend_and_restore_once() {
    let (_dir, app, account) = app().await;
    pending_topup(&app, &account, "payment").await;
    payments::event(
        &app,
        &checkout_event(
            &account,
            "payment",
            "paid",
            "paid",
            "checkout.session.completed",
        ),
    )
    .await
    .unwrap();
    billing::adjust(
        &app.store,
        &account,
        "spent",
        -9_000_000,
        "test existing usage",
    )
    .await
    .unwrap();
    let dispute = |id: &str, kind: &str| json!({"id":id,"type":kind,"data":{"object":{"id":"dp_1","payment_intent":"pi_payment","amount":1000,"currency":"usd"}}});
    payments::event(
        &app,
        &dispute("withdrawn", "charge.dispute.funds_withdrawn"),
    )
    .await
    .unwrap();
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert!(wallet.suspended);
    assert_eq!(wallet.balance_micro_usd, -9_000_000);
    assert!(
        reserve(&app, &account, "denied", Meter::TurnMs, 3, Some(1))
            .await
            .is_err()
    );
    payments::event(
        &app,
        &dispute("restored", "charge.dispute.funds_reinstated"),
    )
    .await
    .unwrap();
    payments::event(
        &app,
        &dispute("withdrawn_again", "charge.dispute.funds_withdrawn"),
    )
    .await
    .unwrap();
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert!(!wallet.suspended);
    assert_eq!(wallet.balance_micro_usd, 1_000_000);
}

#[tokio::test]
async fn reordered_disputes_do_not_restore_funds_early_or_unsuspend_other_disputes() {
    let (_directory, app, account) = app().await;
    pending_topup(&app, &account, "payment").await;
    payments::event(
        &app,
        &checkout_event(
            &account,
            "payment",
            "paid",
            "paid",
            "checkout.session.completed",
        ),
    )
    .await
    .unwrap();
    for (event, dispute, restored, balance, suspended) in [
        ("restore-a", "dp_a", true, 10_000_000, false),
        ("withdraw-b", "dp_b", false, 0, true),
        ("withdraw-a", "dp_a", false, 0, true),
        ("withdraw-a-again", "dp_a", false, 0, true),
        ("restore-b", "dp_b", true, 10_000_000, false),
        ("restore-b-again", "dp_b", true, 10_000_000, false),
    ] {
        let kind = if restored {
            "charge.dispute.funds_reinstated"
        } else {
            "charge.dispute.funds_withdrawn"
        };
        payments::event(
            &app,
            &json!({"id":event,"type":kind,"data":{"object":{
                "id":dispute,"payment_intent":"pi_payment","amount":1000,"currency":"usd"
            }}}),
        )
        .await
        .unwrap();
        let wallet = billing::wallet(&app, &account).await.unwrap();
        assert_eq!(
            (wallet.balance_micro_usd, wallet.suspended),
            (balance, suspended),
            "{event}"
        );
    }
    let reversals: (i64, i64) = sqlx::query_as(
        "SELECT count(*),sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind IN ('reversal','adjustment')",
    )
    .bind(&account)
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(reversals, (4, 0));
    app.store.0.close().await;
}

#[tokio::test]
async fn workload_keys_read_billing_but_cannot_accept_prices_or_create_payments() {
    use axum::{
        body::Bytes,
        http::{HeaderMap, Method},
    };
    let (_dir, app, account) = app().await;
    let (_, key) = app
        .store
        .issue_key(&account, &app.config.limits)
        .await
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
    assert!(
        billing::handle(
            &app,
            &Method::GET,
            "/v1/billing",
            None,
            &headers,
            Bytes::new()
        )
        .await
        .is_ok()
    );
    for path in ["/v1/billing", "/v1/billing/topups", "/v1/billing/refunds"] {
        assert!(
            billing::handle(
                &app,
                &Method::POST,
                path,
                None,
                &headers,
                Bytes::from_static(b"{}")
            )
            .await
            .is_err()
        );
    }
    let foreign = identity::random("aex_account");
    headers.insert(
        "authorization",
        format!("Bearer {foreign}").parse().unwrap(),
    );
    assert!(
        billing::handle(
            &app,
            &Method::GET,
            "/v1/billing",
            None,
            &headers,
            Bytes::new()
        )
        .await
        .is_err()
    );
}

#[derive(Clone, Copy)]
enum TurnHistoryMode {
    Repeated,
    Cyclic,
    CyclicTerminal,
    Empty,
    Terminal,
}

async fn turn_history_progress(mode: TurnHistoryMode, since: &str, last_cursor: &'static str) {
    use aex_server::{
        brain_contract::{Event, EventList},
        turns,
    };
    use axum::{
        Json, Router,
        body::{Bytes, to_bytes},
        extract::{Path, Query},
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    use std::{collections::BTreeMap, sync::Arc};

    let cycle_reads = if since == "opaque/cycle" { 2 } else { 3 };
    let expected_reads = match mode {
        TurnHistoryMode::Cyclic | TurnHistoryMode::CyclicTerminal => cycle_reads,
        _ if last_cursor.is_empty() || since == last_cursor => 1,
        _ => 2,
    };
    struct History {
        mode: TurnHistoryMode,
        accepted: BTreeMap<String, Event>,
        reads: Vec<(String, String)>,
        dispatches: usize,
    }

    let (_dir, mut app, account) = app().await;
    let history = Arc::new(tokio::sync::Mutex::new(History {
        mode,
        accepted: BTreeMap::new(),
        reads: Vec::new(),
        dispatches: 0,
    }));
    let upstream = Router::new()
        .route(
            "/sessions/{session}",
            get({
                let history = history.clone();
                move |Path(session): Path<String>| {
                    let history = history.clone();
                    async move {
                        let running = history.lock().await.accepted.contains_key(&session);
                        Json(json!({
                            "id":session,"harness":"pi",
                            "config":{"model":"openai/gpt-4.1-mini","tools":[]},"descriptors":[],
                            "created_at":"2026-10-20T00:00:00Z","updated_at":"2026-10-20T00:00:00Z",
                            "status":if running {"running"} else {"idle"}
                        }))
                    }
                }
            }),
        )
        .route(
            "/sessions/{session}/events",
            get({
                let history = history.clone();
                move |Path(session): Path<String>, Query(query): Query<BTreeMap<String, String>>| {
                    let history = history.clone();
                    async move {
                        let after = query.get("after").cloned().unwrap_or_default();
                        let mut history = history.lock().await;
                        history.reads.push((session.clone(), after.clone()));
                        let calls = history
                            .reads
                            .iter()
                            .filter(|(id, _)| id == &session)
                            .count();
                        let mode = if session == "healthy" {
                            TurnHistoryMode::Terminal
                        } else {
                            history.mode
                        };
                        // End the old loop deterministically; rejection must precede this fallback.
                        if matches!(mode, TurnHistoryMode::Empty)
                            || (matches!(mode, TurnHistoryMode::Repeated) && calls > 2)
                            || (matches!(mode, TurnHistoryMode::Cyclic) && calls > cycle_reads)
                        {
                            return Json(EventList {
                                events: Vec::new(),
                                next_cursor: after,
                            });
                        }
                        let last_cursor = if matches!(
                            mode,
                            TurnHistoryMode::Cyclic | TurnHistoryMode::CyclicTerminal
                        ) && calls % 2 == 0
                        {
                            "opaque/cycle"
                        } else {
                            last_cursor
                        };
                        let accepted = history.accepted.get(&session).unwrap().clone();
                        let status =
                            |id: &str, cursor: &str, input: &str, status: &str, time: &str| Event {
                                id: id.into(),
                                cursor: Some(cursor.into()),
                                input_id: Some(input.into()),
                                r#type: "session.status".into(),
                                time: time.into(),
                                data: json!({"status":status}),
                            };
                        Json(EventList {
                            events: vec![
                                accepted.clone(),
                                status(
                                    "running",
                                    "opaque/running",
                                    &accepted.id,
                                    "running",
                                    "2026-10-20T00:00:01.000Z",
                                ),
                                status(
                                    "terminal",
                                    last_cursor,
                                    if matches!(mode, TurnHistoryMode::Terminal)
                                        || (matches!(mode, TurnHistoryMode::CyclicTerminal)
                                            && calls == cycle_reads)
                                    {
                                        &accepted.id
                                    } else {
                                        "another-input"
                                    },
                                    "idle",
                                    "2026-10-20T00:00:01.009Z",
                                ),
                            ],
                            next_cursor: last_cursor.into(),
                        })
                    }
                }
            })
            .post({
                let history = history.clone();
                move |Path(session): Path<String>, Json(input): Json<serde_json::Value>| {
                    let history = history.clone();
                    async move {
                        let accepted = Event {
                            id: format!("input-{session}"),
                            cursor: Some("opaque/input".into()),
                            time: "2026-10-20T00:00:00Z".into(),
                            r#type: "user.message".into(),
                            data: input,
                            input_id: None,
                        };
                        let mut history = history.lock().await;
                        history.dispatches += 1;
                        history.accepted.insert(session, accepted.clone());
                        (StatusCode::ACCEPTED, Json(accepted))
                    }
                }
            }),
        );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Arc::make_mut(&mut app.config);
    config.brain_url = format!("http://{}", socket.local_addr().unwrap());
    config.limits.minimum_free_disk_bytes = 1;
    app.brain = aex_server::brain::Brain::new(config, "b".repeat(32)).unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
    app.store
        .report_usage(now(), Default::default())
        .await
        .unwrap();
    billing::adjust(&app.store, &account, "grant", 100_000, "test credit")
        .await
        .unwrap();
    let (_, key) = app
        .store
        .issue_key(&account, &app.config.limits)
        .await
        .unwrap();
    let principal = app.store.principal(&key).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("prefer", "respond-async".parse().unwrap());
    headers.insert("x-aex-max-cost-micro-usd", "40000".parse().unwrap());
    let submit = |session| {
        turns::send(
            &app,
            &principal,
            session,
            &headers,
            Bytes::from_static(br#"{"type":"user.message","text":"read","key":"once"}"#),
        )
    };
    for session in ["session", "healthy"] {
        sqlx::query("INSERT INTO sessions(id,account,created,brain_cursor) VALUES($1,$2,$3,$4)")
            .bind(session)
            .bind(&account)
            .bind(now())
            .bind(since)
            .execute(&app.store.0)
            .await
            .unwrap();
    }
    let accepted = submit("session").await.unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let receipt = to_bytes(accepted.into_body(), 4096).await.unwrap();
    let operation: String =
        sqlx::query_scalar("SELECT active_key FROM sessions WHERE id='session'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    let before = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(before.reserved_micro_usd, 40_000);
    let result = turns::reconcile(&app, "session").await;
    match mode {
        TurnHistoryMode::Repeated | TurnHistoryMode::Cyclic => {
            let error = result.expect_err("non-advancing history must reject before another read");
            assert_eq!(error.1.code, "conflict");
            assert_eq!(error.1.message, "turn history cursor did not advance");
            assert_eq!(history.lock().await.reads.len(), expected_reads);
        }
        TurnHistoryMode::Empty => {
            assert!(!result.unwrap());
            assert_eq!(history.lock().await.reads.len(), 1);
        }
        TurnHistoryMode::Terminal | TurnHistoryMode::CyclicTerminal => {
            assert!(result.unwrap());
            if matches!(mode, TurnHistoryMode::CyclicTerminal) {
                assert_eq!(history.lock().await.reads.len(), expected_reads);
            }
        }
    }
    assert_eq!(
        history.lock().await.reads[0],
        ("session".into(), since.into())
    );
    if !matches!(
        mode,
        TurnHistoryMode::Terminal | TurnHistoryMode::CyclicTerminal
    ) {
        let wallet = billing::wallet(&app, &account).await.unwrap();
        assert_eq!(wallet.balance_micro_usd, before.balance_micro_usd);
        assert_eq!(wallet.reserved_micro_usd, before.reserved_micro_usd);
        let pending: (String, String) = sqlx::query_as(
            "SELECT s.active_key,t.outcome FROM sessions s JOIN brain_turns t ON t.operation=s.active_key WHERE s.id='session'",
        )
        .fetch_one(&app.store.0)
        .await
        .unwrap();
        assert_eq!(pending, (operation, "pending".into()));
    }
    let reads_before = history.lock().await.reads.len();
    let replay = submit("session").await.unwrap();
    assert_eq!(replay.status(), StatusCode::ACCEPTED);
    assert_eq!(to_bytes(replay.into_body(), 4096).await.unwrap(), receipt);
    assert_eq!(history.lock().await.reads.len(), reads_before);
    assert_eq!(history.lock().await.dispatches, 1);

    let settled = if matches!(mode, TurnHistoryMode::Repeated | TurnHistoryMode::Cyclic) {
        history.lock().await.reads.clear();
        assert_eq!(
            submit("healthy").await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(turns::maintain(&app).await.unwrap(), 1);
        let history = history.lock().await;
        assert_eq!(
            history
                .reads
                .iter()
                .filter(|(id, _)| id == "session")
                .count(),
            expected_reads
        );
        assert_eq!(
            history
                .reads
                .iter()
                .filter(|(id, _)| id == "healthy")
                .count(),
            1
        );
        assert_eq!(history.dispatches, 2);
        drop(history);
        let wallet = billing::wallet(&app, &account).await.unwrap();
        assert_eq!(wallet.reserved_micro_usd, 40_000);
        assert_eq!(wallet.balance_micro_usd, before.balance_micro_usd - 3);
        2
    } else {
        1
    };
    history.lock().await.mode = TurnHistoryMode::Terminal;
    assert!(turns::reconcile(&app, "session").await.unwrap());
    assert!(turns::reconcile(&app, "session").await.unwrap());
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(wallet.reserved_micro_usd, 0);
    assert_eq!(
        wallet.balance_micro_usd,
        before.balance_micro_usd - 3 * settled
    );
    assert_eq!(history.lock().await.dispatches, settled as usize);
    let outcome: String =
        sqlx::query_scalar("SELECT outcome FROM brain_turns WHERE session='session'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(outcome, "settled");
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn turn_reconciliation_nonadvancing_first_page_preserves_pending_work() {
    turn_history_progress(
        TurnHistoryMode::Repeated,
        "opaque/stalled",
        "opaque/stalled",
    )
    .await;
}

#[tokio::test]
async fn turn_reconciliation_nonadvancing_later_page_preserves_pending_work() {
    turn_history_progress(TurnHistoryMode::Repeated, "", "opaque/stalled").await;
}

#[tokio::test]
async fn turn_reconciliation_rejects_empty_cursor_before_rereading() {
    turn_history_progress(TurnHistoryMode::Repeated, "opaque/stalled", "").await;
}

#[tokio::test]
async fn turn_reconciliation_rejects_a_nonadjacent_cursor_cycle() {
    turn_history_progress(TurnHistoryMode::Cyclic, "", "opaque/stalled").await;
}

#[tokio::test]
async fn turn_reconciliation_rejects_a_cycle_to_the_original_cursor() {
    turn_history_progress(TurnHistoryMode::Cyclic, "opaque/cycle", "opaque/stalled").await;
}

#[tokio::test]
async fn turn_reconciliation_terminal_evidence_wins_over_a_cursor_cycle() {
    turn_history_progress(TurnHistoryMode::CyclicTerminal, "", "opaque/stalled").await;
}

#[tokio::test]
async fn turn_reconciliation_empty_history_waits_for_correlated_terminal_evidence() {
    turn_history_progress(TurnHistoryMode::Empty, "opaque/stalled", "opaque/stalled").await;
}

#[tokio::test]
async fn turn_reconciliation_terminal_evidence_wins_over_nonadvancing_cursor() {
    turn_history_progress(
        TurnHistoryMode::Terminal,
        "opaque/stalled",
        "opaque/stalled",
    )
    .await;
}

#[tokio::test]
async fn async_turns_retain_holds_through_dispatch_and_replay_without_dispatching_or_charging_twice()
 {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let (_dir, mut app, account) = app().await;
    let phase = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(tokio::sync::Notify::new());
    let accept = Arc::new(tokio::sync::Notify::new());
    let status_phase = phase.clone();
    let event_phase = phase.clone();
    let handler_phase = phase.clone();
    let handler_calls = calls.clone();
    let handler_received = received.clone();
    let handler_accept = accept.clone();
    let accepted = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let history = accepted.clone();
    let upstream=Router::new().route("/sessions/ses_billing",get(move || {let phase=status_phase.load(Ordering::SeqCst);async move {Json(json!({"id":"ses_billing","harness":"pi","config":{"model":"openai/gpt-4.1-mini","tools":[]},"descriptors":[],"created_at":"2026-10-20T00:00:00Z","updated_at":"2026-10-20T00:00:00Z","status":if (1..=2).contains(&phase){"running"}else{"idle"}}))}}))
    .route("/sessions/ses_billing/events",get(move |axum::extract::Query(query):axum::extract::Query<std::collections::BTreeMap<String,String>>|{let phase=event_phase.load(Ordering::SeqCst);let history=history.clone();async move {
        let accepted=history.lock().await;let mut events=Vec::new();
        let event=|id:&str,input:&str,status:&str,ms:&str|json!({"id":id,"cursor":format!("opaque/{id}"),"type":"session.status","input_id":input,"time":format!("2026-10-20T00:00:01.{ms}Z"),"data":{"status":status}});
        if phase>=1 {events.extend([accepted[0].clone(),event("running1","input1","running","000")]);}
        if phase>=2 {events.push(event("done1","input1","idle","008"));}
        if phase>=4 {events.extend([accepted[1].clone(),event("running2","input2","running","010"),event("done2","input2","idle","014")]);}
        let after=query.get("after").cloned().unwrap_or_default();let position=if after.is_empty(){0}else{events.iter().position(|event|event["cursor"]==after).unwrap()+1};let next=events.last().map(|event|event["cursor"].as_str().unwrap().to_owned()).unwrap_or(after);
        Json(json!({"events":events.into_iter().skip(position).collect::<Vec<_>>(),"next_cursor":next}))
    }}).post(move |Json(input):Json<serde_json::Value>|{
        let phase=handler_phase.clone();let calls=handler_calls.clone();let received=handler_received.clone();let accept=handler_accept.clone();let accepted=accepted.clone();async move {
            let index=calls.fetch_add(1,Ordering::SeqCst);let event=json!({"id":format!("input{}",index+1),"cursor":format!("opaque/input{}",index+1),"time":"2026-10-20T00:00:01Z","type":"user.message","data":input});
            if index==0 {received.notify_one();accept.notified().await;accepted.lock().await.push(event.clone());phase.store(1,Ordering::SeqCst);}else{assert_eq!(phase.load(Ordering::SeqCst),3);accepted.lock().await.push(event.clone());phase.store(4,Ordering::SeqCst);}
            (StatusCode::ACCEPTED,Json(event))
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Arc::make_mut(&mut app.config);
    config.brain_url = format!("http://{}", socket.local_addr().unwrap());
    config.limits.minimum_free_disk_bytes = 1;
    app.brain = aex_server::brain::Brain::new(config, "b".repeat(32)).unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
    app.store
        .report_usage(now(), Default::default())
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions(id,account,created) VALUES('ses_billing',$1,$2)")
        .bind(&account)
        .bind(now())
        .execute(&app.store.0)
        .await
        .unwrap();
    billing::adjust(&app.store, &account, "grant", 100_000, "test credit")
        .await
        .unwrap();
    let (_, key) = app
        .store
        .issue_key(&account, &app.config.limits)
        .await
        .unwrap();
    let principal = app.store.principal(&key).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("prefer", "respond-async".parse().unwrap());
    headers.insert("idempotency-key", "send-once".parse().unwrap());
    headers.insert("x-aex-max-cost-micro-usd", "40000".parse().unwrap());
    let input = Bytes::from_static(br#"{"type":"user.message","text":"run","key":"send-once"}"#);
    let owned_app = app.clone();
    let owned_principal = principal.clone();
    let owned_headers = headers.clone();
    let owned_input = input.clone();
    let submit = tokio::spawn(async move {
        aex_server::turns::send(
            &owned_app,
            &owned_principal,
            "ses_billing",
            &owned_headers,
            owned_input,
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), received.notified())
        .await
        .unwrap();
    assert!(
        aex_server::turns::reconcile(&app, "ses_billing")
            .await
            .is_err()
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .reserved_micro_usd,
        40_000
    );
    accept.notify_one();
    assert_eq!(
        submit.await.unwrap().unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert!(
        !aex_server::turns::reconcile(&app, "ses_billing")
            .await
            .unwrap()
    );
    let replay = aex_server::turns::send(&app, &principal, "ses_billing", &headers, input.clone())
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::ACCEPTED);
    phase.store(2, Ordering::SeqCst);
    // The submitted turn is terminal even though a background activation keeps the session running.
    assert!(
        aex_server::turns::reconcile(&app, "ses_billing")
            .await
            .unwrap()
    );
    assert!(
        aex_server::turns::reconcile(&app, "ses_billing")
            .await
            .unwrap()
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        99_998
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .reserved_micro_usd,
        0
    );
    assert_eq!(
        aex_server::turns::send(&app, &principal, "ses_billing", &headers, input.clone())
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let next = Bytes::from_static(br#"{"type":"user.message","text":"run","key":"next-turn"}"#);
    assert_eq!(
        aex_server::turns::send(&app, &principal, "ses_billing", &headers, next.clone())
            .await
            .unwrap_err()
            .0,
        StatusCode::CONFLICT,
        "new work requires an idle session"
    );
    phase.store(3, Ordering::SeqCst);
    assert_eq!(
        aex_server::turns::send(&app, &principal, "ses_billing", &headers, next)
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    assert!(
        aex_server::turns::reconcile(&app, "ses_billing")
            .await
            .unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .reserved_micro_usd,
        0
    );
    server.abort();
}
