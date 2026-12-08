mod common;

use aex_server::brain_contract::{Event, ModelRequest, ModelUsage};
use aex_server::{
    App,
    billing::{self, BillingSettings},
    config::Config,
    model_usage,
};
use serde_json::json;
use sqlx::Row;

#[tokio::test]
async fn contended_receipt_commit_is_unique_and_survives_pool_reopen() {
    let (directory, app, account) = app(100).await;
    session(&app, &account, "contended").await;
    record(
        &app,
        "contended",
        &request(1, "same-call", "started", usage(None, None)),
    )
    .await;
    let receipt = request(2, "same-call", "completed", usage(Some(12), Some(0)));
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(65));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..64 {
        let app = app.clone();
        let receipt = receipt.clone();
        let start = start.clone();
        tasks.spawn(async move {
            start.wait().await;
            model_usage::record(&app, "contended", "cursor:1", &receipt).await
        });
    }
    start.wait().await;
    let committed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut committed = 0;
        while let Some(result) = tasks.join_next().await {
            committed += usize::from(result.unwrap().unwrap());
        }
        committed
    })
    .await
    .unwrap();
    assert_eq!(committed, 1);
    assert!(
        !model_usage::record(&app, "contended", "cursor:1", &receipt)
            .await
            .unwrap()
    );
    app.store.0.close().await;
    let reopened = aex_server::store::Store::open(&common::database(directory.path()).await)
        .await
        .unwrap();
    let totals = model_usage::totals(&reopened, &account).await.unwrap();
    assert_eq!(totals.reported_input_tokens, 12);
    assert_eq!(totals.charged_micro_usd, 4);
    let ledger: (i64, i64) = sqlx::query_as(
        "SELECT count(*),sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind='usage'",
    )
    .bind(&account)
    .fetch_one(&reopened.0)
    .await
    .unwrap();
    assert_eq!(ledger, (1, -4));
    let cursor: String =
        sqlx::query_scalar("SELECT brain_cursor FROM sessions WHERE id='contended'")
            .fetch_one(&reopened.0)
            .await
            .unwrap();
    assert_eq!(cursor, "cursor:2");
    reopened.0.close().await;
}

fn token_config(directory: &std::path::Path) -> Config {
    let mut config: Config =
        serde_json::from_str(include_str!("../../../examples/config.json")).unwrap();
    config.data_dir = directory.into();
    config.billing = Some(serde_json::from_value(json!({"pricebook":{"id":"tokens-v1","rates":{
        "model_tokens":{"micro_usd":1,"units":3}, "sandbox_ms":{"micro_usd":1,"units":1},
        "attachment_byte_secs":{"micro_usd":1,"units":1000}, "egress_bytes":{"micro_usd":1,"units":1}
    }},"max_turn_secs":120,"payments":null})).unwrap());
    config
}

async fn app(limit: i64) -> (tempfile::TempDir, App, String) {
    let directory = tempfile::tempdir().unwrap();
    let app = App::open(
        token_config(directory.path()),
        "b".repeat(32),
        "o".repeat(32),
        common::database(directory.path()).await,
        "s".repeat(32),
    )
    .await
    .unwrap();
    let account = app.store.create_account(&app.config.limits).await.unwrap();
    billing::settings(
        &app,
        &account,
        BillingSettings {
            pricebook: "tokens-v1".into(),
            spend_limit_micro_usd: limit,
        },
    )
    .await
    .unwrap();
    billing::adjust(&app.store, &account, "fund", 100, "test funding")
        .await
        .unwrap();
    (directory, app, account)
}

async fn session(app: &App, account: &str, id: &str) {
    sqlx::query("INSERT INTO sessions(id,account,created,model_observed_at,runtime) VALUES($1,$2,0,$3,'brain')")
        .bind(id)
        .bind(account)
        .bind(model_usage::now_ms())
        .execute(&app.store.0)
        .await
        .unwrap();
}

async fn brain_server(app: &mut App, routes: axum::Router) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = (*app.config).clone();
    config.brain_url = format!("http://{}", listener.local_addr().unwrap());
    app.brain = aex_server::brain::Brain::new(&config, "b".repeat(32)).unwrap();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() })
}

fn brain_summary(id: &str, status: &str) -> serde_json::Value {
    json!({
        "id": id, "status": status, "harness": "pi",
        "config": {"model": "openai/gpt-4.1-mini", "tools": []}, "descriptors": [],
        "created_at": "2026-10-20T00:00:00Z", "updated_at": "2026-10-20T00:00:00Z"
    })
}

#[tokio::test]
async fn estimation_completes_with_only_one_pool_connection_available() {
    use axum::{Json, Router, routing::get};
    use std::time::Duration;

    let (_directory, mut app, account) = app(100).await;
    session(&app, &account, "pool-pressure").await;
    let server = brain_server(
        &mut app,
        Router::new().route(
            "/sessions/pool-pressure/events",
            get(|| async { Json(json!({"events": [], "next_cursor": ""})) }),
        ),
    )
    .await;
    let mut held = Vec::new();
    for _ in 0..7 {
        held.push(app.store.0.acquire().await.unwrap());
    }
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        model_usage::reconcile(&app, "pool-pressure"),
    )
    .await;
    drop(held);
    server.abort();
    let _ = server.await;
    result
        .expect("estimation attempted a nested pool checkout")
        .unwrap();
    app.store.0.close().await;
}

#[tokio::test]
async fn partial_receipts_do_not_renew_freshness_and_retry_keeps_committed_charges() {
    use axum::{Json, Router, extract::Query, http::StatusCode, routing::get};
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    let (_directory, mut app, account) = app(100).await;
    session(&app, &account, "partial").await;
    sqlx::query("UPDATE sessions SET model_observed_at=0 WHERE id='partial'")
        .execute(&app.store.0)
        .await
        .unwrap();
    let recovered = Arc::new(AtomicBool::new(false));
    let receipt = request(1, "partial", "completed", usage(Some(3), Some(0)));
    let read = recovered.clone();
    let routes = Router::new().route(
        "/sessions/partial/events",
        get(move |Query(query): Query<BTreeMap<String, String>>| {
            let available = read.load(Ordering::SeqCst);
            let receipt = receipt.clone();
            async move {
                if query.get("after").is_none_or(String::is_empty) {
                    return (
                        StatusCode::OK,
                        Json(json!({"events": [receipt], "next_cursor": "cursor:1"})),
                    );
                }
                assert_eq!(query["after"], "cursor:1");
                if available {
                    (
                        StatusCode::OK,
                        Json(json!({"events": [], "next_cursor": "cursor:1"})),
                    )
                } else {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": "temporarily unavailable"})),
                    )
                }
            }
        }),
    );
    let server = brain_server(&mut app, routes).await;
    assert!(model_usage::reconcile(&app, "partial").await.is_err());
    let saved: (String, i64) =
        sqlx::query_as("SELECT brain_cursor,model_observed_at FROM sessions WHERE id='partial'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(saved, ("cursor:1".into(), 0));
    let before = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (before.reported_input_tokens, before.charged_micro_usd),
        (3, 1)
    );
    recovered.store(true, Ordering::SeqCst);
    model_usage::reconcile(&app, "partial").await.unwrap();
    let observed: i64 =
        sqlx::query_scalar("SELECT model_observed_at FROM sessions WHERE id='partial'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert!(observed > 0);
    let after = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (after.reported_input_tokens, after.charged_micro_usd),
        (3, 1)
    );
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
}

async fn model_usage_cursor_cycle(resume: bool) {
    use aex_server::brain_contract::EventList;
    use axum::{Json, Router, extract::Query, routing::get};
    use std::{collections::BTreeMap, sync::Arc};

    let (_directory, mut app, account) = app(100).await;
    session(&app, &account, "cycle").await;
    let receipt = request(1, "cycle", "completed", usage(Some(3), Some(0)));
    let second = event(2, "assistant.message", json!({"text":"observed"}));
    if resume {
        assert!(record(&app, "cycle", &receipt).await);
    }
    sqlx::query("UPDATE sessions SET model_observed_at=0 WHERE id='cycle'")
        .execute(&app.store.0)
        .await
        .unwrap();
    let reads = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let recovered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server = brain_server(
        &mut app,
        Router::new().route(
            "/sessions/cycle/events",
            get({
                let reads = reads.clone();
                let recovered = recovered.clone();
                move |Query(query): Query<BTreeMap<String, String>>| {
                    let reads = reads.clone();
                    let recovered = recovered.clone();
                    let receipt = receipt.clone();
                    let second = second.clone();
                    async move {
                        let after = query.get("after").cloned().unwrap_or_default();
                        let mut reads = reads.lock().await;
                        reads.push(after.clone());
                        let events = if recovered.load(std::sync::atomic::Ordering::SeqCst) {
                            match after.as_str() {
                                "cursor:1" => vec![second],
                                "cursor:2" => Vec::new(),
                                _ => panic!("unexpected recovered cursor: {after}"),
                            }
                        } else if reads.len() > if resume { 2 } else { 3 } {
                            // Bound the old loop without accepting its successful fallback.
                            Vec::new()
                        } else if after == "cursor:1" {
                            vec![second]
                        } else {
                            assert!(after.is_empty() || after == "cursor:2");
                            vec![receipt]
                        };
                        let next_cursor = events
                            .last()
                            .and_then(|event| event.cursor.clone())
                            .unwrap_or(after);
                        Json(EventList {
                            events,
                            next_cursor,
                        })
                    }
                }
            }),
        ),
    )
    .await;
    let error = model_usage::reconcile(&app, "cycle")
        .await
        .expect_err("cyclic history must reject before another read");
    assert_eq!(error.1.code, "conflict");
    assert_eq!(error.1.message, "model usage cursor did not advance");
    let expected = if resume {
        vec!["cursor:1", "cursor:2"]
    } else {
        vec!["", "cursor:1", "cursor:2"]
    };
    assert_eq!(*reads.lock().await, expected);
    let observed: i64 =
        sqlx::query_scalar("SELECT model_observed_at FROM sessions WHERE id='cycle'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(observed, 0);
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (totals.reported_input_tokens, totals.charged_micro_usd),
        (3, 1)
    );
    recovered.store(true, std::sync::atomic::Ordering::SeqCst);
    model_usage::reconcile(&app, "cycle").await.unwrap();
    let saved: (String, i64) =
        sqlx::query_as("SELECT brain_cursor,model_observed_at FROM sessions WHERE id='cycle'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(saved.0, "cursor:2");
    assert!(saved.1 > 0);
    let ledger: (i64, i64) = sqlx::query_as(
        "SELECT count(*),sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind='usage'",
    )
    .bind(&account)
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(ledger, (1, -1));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    app.store.0.close().await;
}

#[tokio::test]
async fn reconciliation_rejects_a_nonadjacent_cursor_cycle_without_renewing_freshness() {
    model_usage_cursor_cycle(false).await;
}

#[tokio::test]
async fn reconciliation_rejects_a_cycle_to_the_original_cursor_without_repeating_charges() {
    model_usage_cursor_cycle(true).await;
}

#[tokio::test]
async fn reconciliation_resumes_after_a_concurrent_cursor_winner() {
    use aex_server::brain_contract::EventList;
    use axum::{Json, Router, extract::Query, routing::get};
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    let (_directory, mut app, account) = app(100).await;
    session(&app, &account, "winner").await;
    let events = vec![
        request(1, "winner", "started", usage(None, None)),
        request(2, "winner", "completed", usage(Some(3), Some(0))),
    ];
    let reads = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let server = brain_server(
        &mut app,
        Router::new().route(
            "/sessions/winner/events",
            get({
                let reads = reads.clone();
                let entered = entered.clone();
                let release = release.clone();
                let events = events.clone();
                move |Query(query): Query<BTreeMap<String, String>>| {
                    let reads = reads.clone();
                    let entered = entered.clone();
                    let release = release.clone();
                    let events = events.clone();
                    async move {
                        let after = query.get("after").cloned().unwrap_or_default();
                        reads.lock().await.push(after.clone());
                        if after.is_empty() {
                            entered.add_permits(1);
                            release.acquire().await.unwrap().forget();
                            Json(EventList {
                                events,
                                next_cursor: "cursor:2".into(),
                            })
                        } else {
                            assert_eq!(after, "cursor:2");
                            Json(EventList {
                                events: Vec::new(),
                                next_cursor: after,
                            })
                        }
                    }
                }
            }),
        ),
    )
    .await;
    let catchup = tokio::spawn({
        let app = app.clone();
        async move { model_usage::reconcile(&app, "winner").await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    for event in &events {
        assert!(record(&app, "winner", event).await);
    }
    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), catchup)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(*reads.lock().await, ["", "cursor:2"]);
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (totals.reported_input_tokens, totals.charged_micro_usd),
        (3, 1)
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    app.store.0.close().await;
}

#[tokio::test]
async fn passive_history_work_tracks_pages_and_financial_boundaries() {
    use aex_server::brain_contract::EventList;
    use axum::{Json, Router, extract::Query, routing::get};
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    let (_directory, mut app, account) = app(100).await;
    session(&app, &account, "passive").await;
    sqlx::raw_sql(
        "CREATE TABLE cursor_commits(
            ordinal bigserial PRIMARY KEY,cursor text NOT NULL,
            tokens bigint NOT NULL,charged bigint NOT NULL,closed boolean NOT NULL);
        CREATE FUNCTION capture_cursor_commit() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            INSERT INTO cursor_commits(cursor,tokens,charged,closed) VALUES(
                NEW.brain_cursor,
                COALESCE((SELECT tokens FROM model_usage_totals WHERE account=NEW.account AND pricebook='tokens-v1'),0),
                COALESCE((SELECT charged FROM model_usage_totals WHERE account=NEW.account AND pricebook='tokens-v1'),0),
                NEW.model_complete);
            RETURN NEW;
        END $$;
        CREATE TRIGGER capture_cursor_commit AFTER UPDATE OF brain_cursor ON sessions
            FOR EACH ROW EXECUTE FUNCTION capture_cursor_commit();",
    ).execute(&app.store.0).await.unwrap();
    let mut events = Vec::new();
    for tokens in [3, 6, 3] {
        events.push(request(
            events.len() as u64 + 1,
            "passive",
            "completed",
            usage(Some(tokens), Some(0)),
        ));
        for _ in 0..128 {
            events.push(event(
                events.len() as u64 + 1,
                "assistant.message",
                json!({"text":"observed"}),
            ));
        }
    }
    events.push(event(
        events.len() as u64 + 1,
        "session.status",
        json!({"status":"closed"}),
    ));
    let events = Arc::new(events);
    let reads = Arc::new(AtomicUsize::new(0));
    let server = brain_server(
        &mut app,
        Router::new().route(
            "/sessions/passive/events",
            get({
                let reads = reads.clone();
                move |Query(query): Query<BTreeMap<String, String>>| {
                    let events = events.clone();
                    let reads = reads.clone();
                    async move {
                        assert!(reads.fetch_add(1, Ordering::SeqCst) < 14);
                        let after = query.get("after").cloned().unwrap_or_default();
                        let position = if after.is_empty() {
                            0
                        } else {
                            after.strip_prefix("cursor:").unwrap().parse().unwrap()
                        };
                        let page: Vec<_> = events.iter().skip(position).take(32).cloned().collect();
                        let next_cursor = page
                            .last()
                            .and_then(|event| event.cursor.clone())
                            .unwrap_or(after);
                        Json(EventList {
                            events: page,
                            next_cursor,
                        })
                    }
                }
            }),
        ),
    )
    .await;
    model_usage::reconcile(&app, "passive").await.unwrap();
    let commits: Vec<(String, i64, i64, bool)> =
        sqlx::query_as("SELECT cursor,tokens,charged,closed FROM cursor_commits ORDER BY ordinal")
            .fetch_all(&app.store.0)
            .await
            .unwrap();
    let money: (i64, i64) = sqlx::query_as(
        "SELECT count(*),sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind='usage'",
    )
    .bind(&account)
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM model_usage_receipts")
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    app.store.0.close().await;
    assert_eq!(money, (3, -1));
    assert_eq!(receipts, 3);
    for expected in [
        ("cursor:1", 3, 1, false),
        ("cursor:130", 6, 2, false),
        ("cursor:259", 3, 1, false),
        ("cursor:388", 3, 1, true),
    ] {
        let actual = commits.iter().find(|row| row.0 == expected.0).unwrap();
        assert_eq!((actual.0.as_str(), actual.1, actual.2, actual.3), expected);
    }
    for (cursor, tokens, charged, closed) in &commits {
        let sequence: u64 = cursor.strip_prefix("cursor:").unwrap().parse().unwrap();
        let expected = if (130..259).contains(&sequence) {
            (6, 2)
        } else {
            (3, 1)
        };
        assert_eq!((*tokens, *charged), expected);
        assert_eq!(*closed, sequence == 388);
    }
    let pages = reads.load(Ordering::SeqCst) - 1;
    println!(
        "passive history: pages={pages}, cursor_commits={}",
        commits.len()
    );
    assert!(
        commits.len() <= pages + 2 * receipts as usize + 1,
        "passive messages must not each require a cursor commit"
    );
}

#[tokio::test]
async fn passive_history_preserves_valid_prefix_before_invalid_cursor_and_recovers() {
    use aex_server::brain_contract::EventList;
    use axum::{Json, Router, extract::Query, http::StatusCode, routing::get};
    use std::collections::BTreeMap;

    for invalid in [None, Some(""), Some("cursor:3"), Some("cursor:\0invalid")] {
        let (_directory, mut app, account) = app(100).await;
        session(&app, &account, "prefix").await;
        assert!(
            record(
                &app,
                "prefix",
                &request(1, "prefix", "completed", usage(Some(3), Some(0)))
            )
            .await
        );
        sqlx::query("UPDATE sessions SET model_observed_at=0 WHERE id='prefix'")
            .execute(&app.store.0)
            .await
            .unwrap();
        let mut malformed = event(4, "assistant.message", json!({"text":"malformed"}));
        malformed.cursor = invalid.map(str::to_owned);
        let corrected = request(5, "prefix", "completed", usage(Some(6), Some(0)));
        let server = brain_server(
            &mut app,
            Router::new().route(
                "/sessions/prefix/events",
                get(move |Query(query): Query<BTreeMap<String, String>>| {
                    let malformed = malformed.clone();
                    let corrected = corrected.clone();
                    async move {
                        let after = query["after"].clone();
                        let events = match after.as_str() {
                            "cursor:1" => vec![
                                event(2, "assistant.message", json!({"text":"first"})),
                                event(3, "assistant.message", json!({"text":"second"})),
                                malformed,
                                corrected,
                            ],
                            "cursor:3" => vec![corrected],
                            "cursor:5" => Vec::new(),
                            _ => panic!("unexpected history cursor: {after}"),
                        };
                        let next_cursor = events
                            .last()
                            .and_then(|event| event.cursor.clone())
                            .unwrap_or(after);
                        Json(EventList {
                            events,
                            next_cursor,
                        })
                    }
                }),
            ),
        )
        .await;
        let error = model_usage::reconcile(&app, "prefix").await.unwrap_err();
        assert_eq!(
            error.0,
            match invalid {
                Some("" | "cursor:3") => StatusCode::CONFLICT,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            }
        );
        let saved: (String, i64) =
            sqlx::query_as("SELECT brain_cursor,model_observed_at FROM sessions WHERE id='prefix'")
                .fetch_one(&app.store.0)
                .await
                .unwrap();
        assert_eq!(saved, ("cursor:3".into(), 0));
        let totals = model_usage::totals(&app.store, &account).await.unwrap();
        assert_eq!(
            (totals.reported_input_tokens, totals.charged_micro_usd),
            (3, 1)
        );
        model_usage::reconcile(&app, "prefix").await.unwrap();
        let totals = model_usage::totals(&app.store, &account).await.unwrap();
        assert_eq!(
            (totals.reported_input_tokens, totals.charged_micro_usd),
            (6, 2)
        );
        let saved: (String, i64) =
            sqlx::query_as("SELECT brain_cursor,model_observed_at FROM sessions WHERE id='prefix'")
                .fetch_one(&app.store.0)
                .await
                .unwrap();
        assert_eq!(saved.0, "cursor:5");
        assert!(saved.1 > 0);
        let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM model_usage_receipts")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
        assert_eq!(receipts, 2);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        app.store.0.close().await;
    }
}

#[tokio::test]
async fn passive_history_preserves_financial_evidence_after_same_page_cursor_cycles() {
    use aex_server::brain_contract::EventList;
    use axum::{Json, Router, extract::Query, routing::get};
    use std::collections::BTreeMap;

    let (_directory, mut app, account) = app(100).await;
    session(&app, &account, "page-cycle").await;
    assert!(
        record(
            &app,
            "page-cycle",
            &request(1, "page-cycle", "completed", usage(Some(3), Some(0)))
        )
        .await
    );
    let server = brain_server(
        &mut app,
        Router::new().route(
            "/sessions/page-cycle/events",
            get(|Query(query): Query<BTreeMap<String, String>>| async move {
                let after = query["after"].clone();
                let events = match after.as_str() {
                    "cursor:1" => {
                        let mut events: Vec<_> = (2..=5)
                            .map(|sequence| {
                                event(sequence, "assistant.message", json!({"text":"observed"}))
                            })
                            .collect();
                        events[2].cursor = Some("cursor:2".into());
                        events[3].cursor = Some("cursor:1".into());
                        events.push(request(
                            6,
                            "page-cycle",
                            "completed",
                            usage(Some(6), Some(0)),
                        ));
                        events
                    }
                    "cursor:6" => Vec::new(),
                    _ => panic!("unexpected history cursor: {after}"),
                };
                let next_cursor = events
                    .last()
                    .and_then(|event| event.cursor.clone())
                    .unwrap_or(after);
                Json(EventList {
                    events,
                    next_cursor,
                })
            }),
        ),
    )
    .await;
    model_usage::reconcile(&app, "page-cycle").await.unwrap();
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (totals.reported_input_tokens, totals.charged_micro_usd),
        (6, 2)
    );
    let saved: (String, i64) =
        sqlx::query_as("SELECT brain_cursor,model_observed_at FROM sessions WHERE id='page-cycle'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(saved.0, "cursor:6");
    assert!(saved.1 > 0);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    app.store.0.close().await;
}

#[tokio::test]
async fn passive_history_resumes_after_a_concurrent_financial_cursor_winner() {
    use aex_server::brain_contract::EventList;
    use axum::{Json, Router, extract::Query, routing::get};
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    let (_directory, mut app, account) = app(100).await;
    session(&app, &account, "passive-winner").await;
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let reads = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let initial = vec![
        event(1, "assistant.message", json!({"text":"first"})),
        event(2, "assistant.message", json!({"text":"second"})),
    ];
    let server = brain_server(
        &mut app,
        Router::new().route(
            "/sessions/passive-winner/events",
            get({
                let entered = entered.clone();
                let release = release.clone();
                let reads = reads.clone();
                let initial = initial.clone();
                move |Query(query): Query<BTreeMap<String, String>>| {
                    let entered = entered.clone();
                    let release = release.clone();
                    let reads = reads.clone();
                    let initial = initial.clone();
                    async move {
                        let after = query.get("after").cloned().unwrap_or_default();
                        reads.lock().await.push(after.clone());
                        let events = match after.as_str() {
                            "" => {
                                entered.add_permits(1);
                                release.acquire().await.unwrap().forget();
                                initial
                            }
                            "cursor:3" => vec![
                                request(4, "winner", "completed", usage(Some(6), Some(0))),
                                event(5, "assistant.message", json!({"text":"later"})),
                                event(6, "session.status", json!({"status":"closed"})),
                            ],
                            "cursor:6" => Vec::new(),
                            _ => panic!("unexpected history cursor: {after}"),
                        };
                        let next_cursor = events
                            .last()
                            .and_then(|event| event.cursor.clone())
                            .unwrap_or(after);
                        Json(EventList {
                            events,
                            next_cursor,
                        })
                    }
                }
            }),
        ),
    )
    .await;
    let catchup = tokio::spawn({
        let app = app.clone();
        async move { model_usage::reconcile(&app, "passive-winner").await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    for event in &initial {
        assert!(record(&app, "passive-winner", event).await);
    }
    assert!(
        record(
            &app,
            "passive-winner",
            &request(3, "winner", "completed", usage(Some(3), Some(0)))
        )
        .await
    );
    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), catchup)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(*reads.lock().await, ["", "cursor:3", "cursor:6"]);
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (totals.reported_input_tokens, totals.charged_micro_usd),
        (6, 2)
    );
    let saved: (String, bool) = sqlx::query_as(
        "SELECT brain_cursor,model_complete FROM sessions WHERE id='passive-winner'",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(saved, ("cursor:6".into(), true));
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM model_usage_receipts")
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    assert_eq!(receipts, 2);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    app.store.0.close().await;
}

#[tokio::test]
async fn enforcement_isolates_a_locked_account_and_an_unavailable_session() {
    use axum::{Json, Router, extract::Path, http::StatusCode, routing::get};
    use std::{
        collections::BTreeSet,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    let (_directory, mut app, account) = app(100).await;
    let mut accounts = Vec::new();
    for _ in 0..2 {
        let next = app.store.create_account(&app.config.limits).await.unwrap();
        billing::settings(
            &app,
            &next,
            BillingSettings {
                pricebook: "tokens-v1".into(),
                spend_limit_micro_usd: 100,
            },
        )
        .await
        .unwrap();
        accounts.push(next);
    }
    for (id, owner) in [
        ("ses_00_complete", &account),
        ("ses_a_locked", &accounts[0]),
        ("ses_b_unavailable", &account),
        ("ses_c_same", &account),
        ("ses_d_other", &accounts[1]),
    ] {
        session(&app, owner, id).await;
    }
    sqlx::query("UPDATE sessions SET model_complete=true WHERE id='ses_00_complete'")
        .execute(&app.store.0)
        .await
        .unwrap();
    sqlx::query("UPDATE wallets SET suspended=true WHERE account=$1")
        .bind(&account)
        .execute(&app.store.0)
        .await
        .unwrap();
    let interrupted = Arc::new(Mutex::new(BTreeSet::new()));
    let unavailable = Arc::new(AtomicUsize::new(0));
    let completed_reads = Arc::new(AtomicUsize::new(0));
    let changed = Arc::new(tokio::sync::Notify::new());
    let current = interrupted.clone();
    let failures = unavailable.clone();
    let failed = changed.clone();
    let completed = completed_reads.clone();
    let stopped = interrupted.clone();
    let notify = changed.clone();
    let routes = Router::new()
        .route(
            "/sessions/{id}",
            get(move |Path(id): Path<String>| {
                let unavailable = failures.clone();
                let failed = failed.clone();
                let completed = completed.clone();
                let interrupted = current.clone();
                async move {
                    if id == "ses_00_complete" {
                        completed.fetch_add(1, Ordering::SeqCst);
                        return (StatusCode::OK, Json(brain_summary(&id, "closed")));
                    }
                    if id == "ses_b_unavailable" {
                        unavailable.fetch_add(1, Ordering::SeqCst);
                        failed.notify_one();
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error": "unavailable"})),
                        );
                    }
                    let status = if interrupted.lock().unwrap().contains(&id) {
                        "idle"
                    } else {
                        "running"
                    };
                    (StatusCode::OK, Json(brain_summary(&id, status)))
                }
            }),
        )
        .route(
            "/sessions/{id}/events",
            get(|| async { Json(json!({"events": [], "next_cursor": ""})) }).post(
                move |Path(id): Path<String>, Json(input): Json<serde_json::Value>| {
                    assert_eq!(input, json!({"type": "user.interrupt"}));
                    assert!(matches!(id.as_str(), "ses_c_same" | "ses_d_other"));
                    stopped.lock().unwrap().insert(id);
                    notify.notify_one();
                    async { Json(json!({})) }
                },
            ),
        );
    let server = brain_server(&mut app, routes).await;
    let mut held = app.store.0.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(&accounts[0])
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let observer = tokio::spawn(model_usage::run(app.clone(), stop.clone()));
    let progress = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if interrupted.lock().unwrap().len() == 2 && unavailable.load(Ordering::SeqCst) > 0 {
                break;
            }
            changed.notified().await;
        }
    })
    .await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(1), observer)
        .await
        .expect("observer shutdown waited for a blocked dependency")
        .unwrap();
    held.rollback().await.unwrap();
    server.abort();
    let _ = server.await;
    progress.expect("one account or upstream failure blocked independent enforcement");
    assert!(unavailable.load(Ordering::SeqCst) > 0);
    assert_eq!(completed_reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        *interrupted.lock().unwrap(),
        ["ses_c_same".into(), "ses_d_other".into()].into()
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn observer_reclaims_pool_capacity_while_an_account_stays_locked() {
    use axum::{Json, Router, extract::Path, routing::get};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    let (_directory, mut app, account) = app(100).await;
    for index in 0..8 {
        session(&app, &account, &format!("ses_a_locked_{index}")).await;
    }
    let healthy = app.store.create_account(&app.config.limits).await.unwrap();
    billing::settings(
        &app,
        &healthy,
        BillingSettings {
            pricebook: "tokens-v1".into(),
            spend_limit_micro_usd: 100,
        },
    )
    .await
    .unwrap();
    session(&app, &healthy, "ses_z_healthy").await;
    let interrupted = Arc::new(AtomicBool::new(false));
    let stopped = interrupted.clone();
    let server = brain_server(
        &mut app,
        Router::new()
            .route(
                "/sessions/{id}",
                get(|Path(id): Path<String>| async move { Json(brain_summary(&id, "running")) }),
            )
            .route(
                "/sessions/{id}/events",
                get(|| async { Json(json!({"events": [], "next_cursor": ""})) }).post(
                    move |Path(id): Path<String>, Json(input): Json<serde_json::Value>| {
                        assert_eq!(id, "ses_z_healthy");
                        assert_eq!(input, json!({"type": "user.interrupt"}));
                        stopped.store(true, Ordering::SeqCst);
                        async { Json(json!({})) }
                    },
                ),
            ),
    )
    .await;
    let mut held = app.store.0.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(&account)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let observer = tokio::spawn(model_usage::run(app.clone(), stop.clone()));
    let started = tokio::time::Instant::now();
    let capacity = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let query = tokio::time::timeout(
                Duration::from_secs(2),
                sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&app.store.0),
            )
            .await;
            if !matches!(query, Ok(Ok(1))) {
                return Err(format!("independent query lost pool capacity: {query:?}"));
            }
            if started.elapsed() >= Duration::from_secs(6) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(1), observer)
        .await
        .expect("observer shutdown waited for database locks")
        .unwrap();
    held.rollback().await.unwrap();
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
    assert!(
        matches!(capacity, Ok(Ok(()))),
        "timed-out observations kept the pool checked out: {capacity:?}"
    );
    assert!(
        interrupted.load(Ordering::SeqCst),
        "a locked account starved independent enforcement"
    );
}

#[tokio::test]
async fn observer_bounds_work_visits_later_pages_and_recovers_from_stalled_readers() {
    use axum::{Json, Router, extract::Path, routing::get};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    let (_directory, mut app, account) = app(100).await;
    for index in 0..40 {
        session(&app, &account, &format!("observe-{index:02}")).await;
    }
    sqlx::query("UPDATE sessions SET model_observed_at=0")
        .execute(&app.store.0)
        .await
        .unwrap();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let permits = release.clone();
    let (started, mut requests) = tokio::sync::watch::channel(0usize);
    let routes = Router::new()
        .route(
            "/sessions/{id}",
            get(|Path(id): Path<String>| async move { Json(brain_summary(&id, "idle")) }),
        )
        .route(
            "/sessions/{id}/events",
            get(move |Path(id): Path<String>| {
                let release = permits.clone();
                let started = started.clone();
                async move {
                    started.send_modify(|count| *count += 1);
                    if id.as_str() < "observe-04" {
                        release.acquire().await.unwrap().forget();
                    }
                    Json(json!({"events": [], "next_cursor": ""}))
                }
            }),
        );
    let server = brain_server(&mut app, routes).await;
    let stop = tokio_util::sync::CancellationToken::new();
    let observer = tokio::spawn(model_usage::run(app.clone(), stop.clone()));
    let began = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), async {
        while *requests.borrow_and_update() < 4 {
            requests.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        *requests.borrow(),
        4,
        "observation spawned unbounded work behind blocked dependencies"
    );
    tokio::time::timeout(
        Duration::from_secs(1),
        app.store.session_account("observe-39"),
    )
    .await
    .expect("background work exhausted foreground database access")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let ready: i64 =
                sqlx::query_scalar("SELECT count(*) FROM sessions WHERE model_observed_at>0")
                    .fetch_one(&app.store.0)
                    .await
                    .unwrap();
            if ready == 36 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stalled readers starved later discovery pages");
    let timeout_progress = began.elapsed().as_millis();
    let stale: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sessions WHERE id<'observe-04' AND model_observed_at=0",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(stale, 4);
    release.add_permits(64);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let ready: i64 =
                sqlx::query_scalar("SELECT count(*) FROM sessions WHERE model_observed_at>0")
                    .fetch_one(&app.store.0)
                    .await
                    .unwrap();
            if ready == 40 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("recovered readers did not resume observation");
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(1), observer)
        .await
        .unwrap()
        .unwrap();
    release.add_permits(64);
    server.abort();
    let _ = server.await;
    println!(
        "observer pressure: sessions=40 initially_active=4 timeout_progress_ms={timeout_progress} recovery_ms={}",
        began.elapsed().as_millis()
    );
    app.store.0.close().await;
}

fn event(sequence: u64, kind: &str, data: serde_json::Value) -> Event {
    Event {
        id: format!("{sequence:032x}"),
        cursor: Some(format!("cursor:{sequence}")),
        time: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
        r#type: kind.into(),
        data,
        input_id: None,
    }
}
fn usage(input: Option<i64>, output: Option<i64>) -> ModelUsage {
    ModelUsage {
        availability: if input.is_some() && output.is_some() {
            "reported"
        } else {
            "partial"
        }
        .into(),
        input_tokens: input,
        output_tokens: output,
        input_cache: "included".into(),
        output_reasoning: "included".into(),
        semantics: "snapshot".into(),
        ..Default::default()
    }
}
fn request(sequence: u64, id: &str, state: &str, usage: ModelUsage) -> Event {
    let mut request_id = [0; 16];
    request_id[..id.len()].copy_from_slice(id.as_bytes());
    event(
        sequence,
        "model.request",
        serde_json::to_value(ModelRequest {
            request_id: format!("{:032x}", u128::from_be_bytes(request_id)),
            state: state.into(),
            usage,
            harness: "pi".into(),
            provider: "openai".into(),
            model: "gpt-4.1-mini".into(),
            purpose: "primary".into(),
            boundary: "request".into(),
            attempts: "unobserved".into(),
            ..Default::default()
        })
        .unwrap(),
    )
}
async fn record(app: &App, id: &str, event: &Event) -> bool {
    let after: String = sqlx::query_scalar("SELECT brain_cursor FROM sessions WHERE id=$1")
        .bind(id)
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    model_usage::record(app, id, &after, event).await.unwrap()
}

#[tokio::test]
async fn switching_execution_meters_waits_for_legacy_holds_and_usage_is_account_scoped() {
    let (_dir, app, account) = app(100).await;
    let mut config = (*app.config).clone();
    let billing = config.billing.as_mut().unwrap();
    billing.pricebook.id = "legacy".into();
    let rate = billing
        .pricebook
        .rates
        .remove(&billing::Meter::ModelTokens)
        .unwrap();
    billing.pricebook.rates.insert(billing::Meter::TurnMs, rate);
    billing::initialize(&app.store, billing).await.unwrap();
    let mut legacy = app.clone();
    legacy.config = std::sync::Arc::new(config);
    billing::settings(
        &legacy,
        &account,
        BillingSettings {
            pricebook: "legacy".into(),
            spend_limit_micro_usd: 100,
        },
    )
    .await
    .unwrap();
    let mut tx = app.store.0.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(&account)
        .execute(&mut *tx)
        .await
        .unwrap();
    billing::reserve_in(
        &mut tx,
        &account,
        billing::Reservation {
            id: "legacy-turn",
            resource: "ses_legacy",
            meter: billing::Meter::TurnMs,
            max_units: 3,
            max_cost: Some(1),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(
        billing::settings(
            &app,
            &account,
            BillingSettings {
                pricebook: "tokens-v1".into(),
                spend_limit_micro_usd: 100
            }
        )
        .await
        .is_err()
    );
    billing::meter(
        &app.store,
        &billing::UsageReport {
            id: "legacy-ended".into(),
            reservation: "legacy-turn".into(),
            units: 0,
            terminal: true,
        },
    )
    .await
    .unwrap();
    billing::settings(
        &app,
        &account,
        BillingSettings {
            pricebook: "tokens-v1".into(),
            spend_limit_micro_usd: 100,
        },
    )
    .await
    .unwrap();
    session(&app, &account, "ses_owned").await;
    let other = app.store.create_account(&app.config.limits).await.unwrap();
    let (_, own_key) = app
        .store
        .issue_key(&account, &app.config.limits)
        .await
        .unwrap();
    let (_, other_key) = app
        .store
        .issue_key(&other, &app.config.limits)
        .await
        .unwrap();
    let own = aex_server::account::handle(
        &app,
        &axum::http::Method::GET,
        "/v1/usage/ses_owned",
        &own_key,
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();
    assert_eq!(own.status(), 200);
    let denied = aex_server::account::handle(
        &app,
        &axum::http::Method::GET,
        "/v1/usage/ses_owned",
        &other_key,
        axum::body::Bytes::new(),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(denied.0, 404);
}

#[tokio::test]
async fn background_observation_stops_work_and_settles_actual_usage_without_a_submitted_turn() {
    use axum::{Json, Router, extract::Query, routing::get};
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let (_dir, mut app, account) = app(4).await;
    session(&app, &account, "ses_stream").await;
    let cancelled = Arc::new(AtomicBool::new(false));
    let count = Arc::new(AtomicUsize::new(0));
    let read = cancelled.clone();
    let metadata = cancelled.clone();
    let write = cancelled.clone();
    let calls = count.clone();
    let started = request(1, "background", "started", usage(None, None));
    let terminal = request(2, "background", "failed", usage(Some(30), Some(0)));
    let closed = event(3, "session.status", json!({"status":"closed"}));
    let upstream=Router::new().route("/sessions/ses_stream/events",get(move |Query(query):Query<std::collections::BTreeMap<String,String>>| {
        let mut events=vec![started.clone()];if read.load(Ordering::SeqCst){let mut terminal=terminal.clone();terminal.data["unmeasured"]=json!(["retry count unavailable"]);events.extend([terminal,closed.clone()]);}
        let after=query.get("after").cloned().unwrap_or_default();
        let position=if after.is_empty(){0}else{events.iter().position(|event|event.cursor.as_ref()==Some(&after)).unwrap()+1};
        let next=events.last().and_then(|event|event.cursor.clone()).unwrap_or(after);
        async move {Json(json!({"events":events.into_iter().skip(position).collect::<Vec<_>>(),"next_cursor":next}))}
    }).post(move |Json(input):Json<serde_json::Value>| {assert_eq!(input["type"],"user.interrupt");calls.fetch_add(1,Ordering::SeqCst);write.store(true,Ordering::SeqCst);async {Json(json!({}))}}))
    .route("/sessions/ses_stream",get(move || {let closed=metadata.load(Ordering::SeqCst);async move {Json(json!({"id":"ses_stream","status":if closed{"closed"}else{"running"},"harness":"pi","config":{"model":"openai/gpt-4.1-mini","tools":[]},"descriptors":[],"created_at":"2026-10-20T00:00:00Z","updated_at":"2026-10-20T00:00:00Z"}))}}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = (*app.config).clone();
    config.brain_url = format!("http://{}", listener.local_addr().unwrap());
    app.brain = aex_server::brain::Brain::new(&config, "b".repeat(32)).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let stop = tokio_util::sync::CancellationToken::new();
    let observer = tokio::spawn(model_usage::run(app.clone(), stop.clone()));
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let complete: bool =
                sqlx::query_scalar("SELECT model_complete FROM sessions WHERE id='ses_stream'")
                    .fetch_one(&app.store.0)
                    .await
                    .unwrap();
            if complete {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.cancel();
    observer.await.unwrap();
    server.abort();
    let usage = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(usage.reported_input_tokens, 30);
    assert_eq!(usage.rated_micro_usd, 10);
    assert_eq!(usage.charged_micro_usd, 4);
    assert_eq!(usage.pending_estimate_micro_usd, 0);
    assert_eq!(usage.unmeasured_calls, 1);
}

#[tokio::test]
async fn concurrent_receipts_replay_once_and_absorb_excess_without_double_counting_subsets() {
    let (_dir, app, account) = app(4).await;
    for id in ["ses_one", "ses_two", "ses_three"] {
        session(&app, &account, id).await;
        record(
            &app,
            id,
            &request(1, "request", "started", usage(None, None)),
        )
        .await;
    }
    let mut reported = usage(Some(4), Some(2));
    reported.cache_read_tokens = Some(3);
    reported.reasoning_tokens = Some(1);
    let receipt = request(2, "request", "completed", reported);
    let (a, b, c) = tokio::join!(
        model_usage::record(&app, "ses_one", "cursor:1", &receipt),
        model_usage::record(&app, "ses_two", "cursor:1", &receipt),
        model_usage::record(&app, "ses_three", "cursor:1", &receipt)
    );
    assert!(a.unwrap() && b.unwrap() && c.unwrap());
    assert!(
        !model_usage::record(&app, "ses_one", "cursor:1", &receipt)
            .await
            .unwrap()
    );
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(totals.reported_input_tokens, 12);
    assert_eq!(totals.reported_output_tokens, 6);
    assert_eq!(totals.rated_micro_usd, 6);
    assert_eq!(totals.charged_micro_usd, 4);
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(wallet.balance_micro_usd, 96);
    assert_eq!(wallet.spent_this_month_micro_usd, 4);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM credit_ledger WHERE account=$1 AND kind='usage'")
            .bind(&account)
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(count, 3);
}

#[tokio::test]
async fn cumulative_rating_covers_background_calls_and_retains_unknown_usage() {
    let (_dir, app, account) = app(100).await;
    session(&app, &account, "ses_background").await;
    record(
        &app,
        "ses_background",
        &event(1, "session.status", json!({"status":"idle"})),
    )
    .await;
    for start in [2, 4, 6] {
        let id = format!("request-{start}");
        record(
            &app,
            "ses_background",
            &request(start, &id, "started", usage(None, None)),
        )
        .await;
        record(
            &app,
            "ses_background",
            &request(start + 1, &id, "completed", usage(Some(1), Some(0))),
        )
        .await;
    }
    record(
        &app,
        "ses_background",
        &request(8, "partial", "started", usage(None, None)),
    )
    .await;
    record(
        &app,
        "ses_background",
        &request(9, "partial", "failed", usage(None, Some(2))),
    )
    .await;
    let mut compaction = request(10, "compaction", "started", usage(None, None));
    compaction.data["purpose"] = json!("compaction");
    record(&app, "ses_background", &compaction).await;
    record(
        &app,
        "ses_background",
        &event(11, "session.status", json!({"status":"interrupted"})),
    )
    .await;
    let mut end = request(12, "compaction", "completed", usage(Some(7), Some(3)));
    end.data["purpose"] = json!("compaction");
    record(&app, "ses_background", &end).await;
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(totals.reported_input_tokens, 10);
    assert_eq!(totals.reported_output_tokens, 5);
    assert_eq!(totals.unmeasured_calls, 1);
    assert_eq!(totals.charged_micro_usd, 5);
    let rows=sqlx::query("SELECT input_tokens,terminal FROM brain_model_usage WHERE session='ses_background' ORDER BY request_id").fetch_all(&app.store.0).await.unwrap();
    assert_eq!(rows.len(), 5);
    assert!(
        rows.iter()
            .any(|row| row.get::<Option<i64>, _>("input_tokens").is_none())
    );
}

#[tokio::test]
async fn delayed_observation_uses_the_price_at_call_start_and_retains_receipts_after_deletion() {
    let (_dir, app, account) = app(100).await;
    session(&app, &account, "ses_prices").await;
    let start = request(1, "priced", "started", usage(None, None));
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let mut config = (*app.config).clone();
    let billing = config.billing.as_mut().unwrap();
    billing.pricebook.id = "tokens-v2".into();
    billing
        .pricebook
        .rates
        .get_mut(&billing::Meter::ModelTokens)
        .unwrap()
        .micro_usd = 30;
    billing::initialize(&app.store, billing).await.unwrap();
    let mut next = app.clone();
    next.config = std::sync::Arc::new(config);
    billing::settings(
        &next,
        &account,
        BillingSettings {
            pricebook: "tokens-v2".into(),
            spend_limit_micro_usd: 100,
        },
    )
    .await
    .unwrap();
    record(&app, "ses_prices", &start).await;
    record(
        &app,
        "ses_prices",
        &request(2, "priced", "completed", usage(Some(3), Some(0))),
    )
    .await;
    record(
        &app,
        "ses_prices",
        &event(3, "session.status", json!({"status":"closed"})),
    )
    .await;
    app.store.finish_delete("ses_prices").await.unwrap();
    model_usage::reconcile(&app, "ses_prices").await.unwrap();
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        1
    );
}

#[tokio::test]
async fn physical_retries_replace_logical_totals_and_concurrent_cursor_replay_never_charges_twice()
{
    let (_dir, app, account) = app(100).await;
    session(&app, &account, "retries").await;
    let mut logical = request(1, "r", "started", usage(None, None));
    logical.data["attempts"] = json!("observed");
    record(&app, "retries", &logical).await;
    for (seq, tokens) in [(2, 3), (4, 6)] {
        for (sequence, state, reported) in [
            (seq, "started", usage(None, None)),
            (seq + 1, "completed", usage(Some(tokens), Some(0))),
        ] {
            let mut receipt = request(sequence, "r", state, reported);
            receipt.data["attempt_id"] = json!(format!("{seq:032x}"));
            receipt.data["attempts"] = json!("observed");
            record(&app, "retries", &receipt).await;
        }
    }
    let mut completed = request(6, "r", "completed", usage(Some(6), Some(0)));
    completed.data["attempts"] = json!("observed");
    record(&app, "retries", &completed).await;
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(totals.reported_input_tokens, 9);
    assert_eq!(totals.rated_micro_usd, 3);
    let closed = event(7, "session.status", json!({"status":"closed"}));
    let (a, b) = tokio::join!(
        model_usage::record(&app, "retries", "cursor:6", &closed),
        model_usage::record(&app, "retries", "cursor:6", &closed)
    );
    assert_ne!(a.unwrap(), b.unwrap());
}

#[tokio::test]
async fn correction_replaces_terminal_quantities_and_appends_wallet_credit() {
    let (_directory, app, account) = app(100).await;
    session(&app, &account, "corrected").await;
    for event in [
        request(1, "r", "started", usage(None, None)),
        request(2, "r", "completed", usage(Some(12), Some(0))),
        request(3, "r", "completed", usage(Some(3), Some(0))),
    ] {
        record(&app, "corrected", &event).await;
    }
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            totals.reported_input_tokens,
            totals.rated_micro_usd,
            totals.charged_micro_usd
        ),
        (3, 1, 1)
    );
    let deltas: Vec<i64> = sqlx::query_scalar(
        "SELECT delta FROM credit_ledger WHERE account=$1 AND kind='usage' ORDER BY id",
    )
    .bind(&account)
    .fetch_all(&app.store.0)
    .await
    .unwrap();
    assert_eq!(deltas, [-4, 3]);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        99
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_physical_evidence_retracts_an_already_charged_logical_request() {
    let (_directory, app, account) = app(100).await;
    session(&app, &account, "physical-after").await;
    record(
        &app,
        "physical-after",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    record(
        &app,
        "physical-after",
        &request(2, "r", "completed", usage(Some(9), Some(0))),
    )
    .await;
    for (sequence, state, usage) in [
        (3, "started", usage(None, None)),
        (4, "completed", usage(Some(3), Some(0))),
    ] {
        let mut event = request(sequence, "r", state, usage);
        event.data["attempt_id"] = json!(format!("{:032x}", 1));
        event.data["attempts"] = json!("observed");
        record(&app, "physical-after", &event).await;
    }
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            totals.reported_input_tokens,
            totals.rated_micro_usd,
            totals.charged_micro_usd
        ),
        (3, 1, 1)
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        99
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_refunds_fractional_rounding_across_requests_and_sessions() {
    let (_directory, app, account) = app(100).await;
    for (id, count) in [("round-a", 2), ("round-b", 1)] {
        session(&app, &account, id).await;
        record(&app, id, &request(1, "r", "started", usage(None, None))).await;
        record(
            &app,
            id,
            &request(2, "r", "completed", usage(Some(count), Some(0))),
        )
        .await;
    }
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        1
    );
    record(
        &app,
        "round-a",
        &request(3, "r", "completed", usage(Some(0), Some(0))),
    )
    .await;
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            totals.reported_input_tokens,
            totals.rated_micro_usd,
            totals.charged_micro_usd
        ),
        (1, 0, 0)
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        100
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_absorption_and_credit_bounds_survive_topups() {
    let (_directory, app, account) = app(4).await;
    session(&app, &account, "absorbed").await;
    record(
        &app,
        "absorbed",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    for (sequence, tokens, rated, paid) in [(2, 30, 10, 4), (3, 21, 7, 4), (4, 9, 3, 3)] {
        record(
            &app,
            "absorbed",
            &request(sequence, "r", "completed", usage(Some(tokens), Some(0))),
        )
        .await;
        let totals = model_usage::totals(&app.store, &account).await.unwrap();
        assert_eq!(
            (totals.rated_micro_usd, totals.charged_micro_usd),
            (rated, paid)
        );
    }
    billing::adjust(
        &app.store,
        &account,
        "topup",
        100,
        "additional fixture funds",
    )
    .await
    .unwrap();
    billing::settings(
        &app,
        &account,
        BillingSettings {
            pricebook: "tokens-v1".into(),
            spend_limit_micro_usd: 100,
        },
    )
    .await
    .unwrap();
    record(
        &app,
        "absorbed",
        &request(5, "r", "completed", usage(Some(9), Some(0))),
    )
    .await;
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        197
    );
    record(
        &app,
        "absorbed",
        &request(6, "r", "completed", usage(Some(18), Some(0))),
    )
    .await;
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!((totals.rated_micro_usd, totals.charged_micro_usd), (6, 6));
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        194
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_partial_unknown_and_measured_zero_remain_distinct() {
    let (_directory, app, account) = app(100).await;
    session(&app, &account, "partial-correct").await;
    record(
        &app,
        "partial-correct",
        &request(1, "r", "started", usage(Some(3), Some(0))),
    )
    .await;
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        0
    );
    record(
        &app,
        "partial-correct",
        &request(2, "r", "completed", usage(Some(6), Some(0))),
    )
    .await;
    record(
        &app,
        "partial-correct",
        &request(3, "r", "completed", usage(None, Some(3))),
    )
    .await;
    let partial = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            partial.reported_output_tokens,
            partial.charged_micro_usd,
            partial.unmeasured_calls
        ),
        (3, 1, 1)
    );
    let mut unknown = usage(None, None);
    unknown.availability = "unknown".into();
    record(
        &app,
        "partial-correct",
        &request(4, "r", "completed", unknown),
    )
    .await;
    let unknown = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (unknown.charged_micro_usd, unknown.unmeasured_calls),
        (0, 1)
    );
    let quantities: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT input_tokens,output_tokens FROM brain_model_usage WHERE session='partial-correct'",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(quantities, (None, None));
    record(
        &app,
        "partial-correct",
        &request(5, "r", "completed", usage(Some(0), Some(0))),
    )
    .await;
    let zero = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!((zero.charged_micro_usd, zero.unmeasured_calls), (0, 0));
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        100
    );
    app.store.0.close().await;
}

async fn offer(app: &App, account: &str, id: &str, micro_usd: i64, limit: i64) -> App {
    let mut config = (*app.config).clone();
    let billing = config.billing.as_mut().unwrap();
    billing.pricebook.id = id.into();
    billing
        .pricebook
        .rates
        .get_mut(&billing::Meter::ModelTokens)
        .unwrap()
        .micro_usd = micro_usd;
    billing::initialize(&app.store, billing).await.unwrap();
    let mut next = app.clone();
    next.config = std::sync::Arc::new(config);
    billing::settings(
        &next,
        account,
        BillingSettings {
            pricebook: id.into(),
            spend_limit_micro_usd: limit,
        },
    )
    .await
    .unwrap();
    next
}

#[tokio::test]
async fn correction_preserves_each_basis_price_across_logical_physical_selection() {
    let (_directory, app, account) = app(2).await;
    session(&app, &account, "switch-books").await;
    record(
        &app,
        "switch-books",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    record(
        &app,
        "switch-books",
        &request(2, "r", "completed", usage(Some(6), Some(0))),
    )
    .await;
    let app = offer(&app, &account, "second", 2, 2).await;
    for (sequence, state, reported) in [
        (3, "started", usage(None, None)),
        (4, "completed", usage(Some(3), Some(0))),
    ] {
        let mut event = request(sequence, "r", state, reported);
        event.data["attempt_id"] = json!(format!("{:032x}", 1));
        event.data["attempts"] = json!("observed");
        record(&app, "switch-books", &event).await;
        if state == "started" {
            let totals = model_usage::totals(&app.store, &account).await.unwrap();
            assert_eq!(
                (totals.reported_input_tokens, totals.charged_micro_usd),
                (0, 0)
            );
            assert_eq!(
                billing::wallet(&app, &account)
                    .await
                    .unwrap()
                    .balance_micro_usd,
                100
            );
        }
    }
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        98
    );
    let app = offer(&app, &account, "third", 30, 100).await;
    let mut corrected = request(5, "r", "completed", usage(Some(6), Some(0)));
    corrected.data["attempt_id"] = json!(format!("{:032x}", 1));
    corrected.data["attempts"] = json!("observed");
    record(&app, "switch-books", &corrected).await;
    record(
        &app,
        "switch-books",
        &request(6, "r", "completed", usage(Some(300), Some(0))),
    )
    .await;
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            totals.reported_input_tokens,
            totals.rated_micro_usd,
            totals.charged_micro_usd
        ),
        (6, 4, 4)
    );
    let buckets: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT pricebook,tokens,rated,charged FROM model_usage_totals WHERE account=$1 ORDER BY pricebook",
    ).bind(&account).fetch_all(&app.store.0).await.unwrap();
    assert_eq!(
        buckets,
        vec![("second".into(), 6, 4, 4), ("tokens-v1".into(), 0, 0, 0)]
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_credits_other_pricebooks_before_sharing_debit_headroom() {
    let (_directory, app, account) = app(2).await;
    session(&app, &account, "cross-book").await;
    record(
        &app,
        "cross-book",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    record(
        &app,
        "cross-book",
        &request(2, "r", "completed", usage(Some(6), Some(0))),
    )
    .await;
    let app = offer(&app, &account, "a-second", 2, 2).await;
    let mut physical = request(3, "r", "completed", usage(Some(3), Some(0)));
    physical.data["attempt_id"] = json!(format!("{:032x}", 1));
    physical.data["attempts"] = json!("observed");
    record(&app, "cross-book", &physical).await;
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            totals.reported_input_tokens,
            totals.rated_micro_usd,
            totals.charged_micro_usd
        ),
        (3, 2, 2)
    );
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(
        (wallet.balance_micro_usd, wallet.spent_this_month_micro_usd),
        (98, 2)
    );
    let deltas: Vec<i64> = sqlx::query_scalar(
        "SELECT delta FROM credit_ledger WHERE account=$1 AND kind='usage' ORDER BY id",
    )
    .bind(&account)
    .fetch_all(&app.store.0)
    .await
    .unwrap();
    assert_eq!(deltas, [-2, 2, -2]);
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_contention_replay_and_conflicting_identity_survive_pool_reopen() {
    use std::sync::Arc;
    let (directory, app, account) = app(100).await;
    session(&app, &account, "replay-correct").await;
    let original = request(2, "r", "completed", usage(Some(12), Some(0)));
    record(
        &app,
        "replay-correct",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    record(&app, "replay-correct", &original).await;
    let corrected = request(3, "r", "completed", usage(Some(3), Some(0)));
    let barrier = Arc::new(tokio::sync::Barrier::new(33));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let (app, event, barrier) = (app.clone(), corrected.clone(), barrier.clone());
        tasks.spawn(async move {
            barrier.wait().await;
            model_usage::record(&app, "replay-correct", "cursor:2", &event)
                .await
                .unwrap()
        });
    }
    barrier.wait().await;
    let mut accepted = 0;
    while let Some(result) = tasks.join_next().await {
        accepted += usize::from(result.unwrap());
    }
    assert_eq!(accepted, 1);
    app.store.0.close().await;
    let mut app = app;
    app.store = aex_server::store::Store::open(&common::database(directory.path()).await)
        .await
        .unwrap();
    let mut replay = original;
    replay.cursor = Some("restored:4".into());
    assert!(record(&app, "replay-correct", &replay).await);
    let mut conflict = corrected;
    conflict.cursor = Some("restored:5".into());
    conflict.data["usage"]["input_tokens"] = json!(30);
    assert!(
        model_usage::record(&app, "replay-correct", "restored:4", &conflict)
            .await
            .is_err()
    );
    for mut invalid in [
        request(6, "r", "failed", usage(Some(3), Some(0))),
        request(7, "r", "completed", usage(Some(3), Some(0))),
    ] {
        if invalid.id == format!("{:032x}", 7) {
            invalid.input_id = Some(format!("{:032x}", 1));
        }
        assert!(
            model_usage::record(&app, "replay-correct", "restored:4", &invalid)
                .await
                .is_err()
        );
    }
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (totals.reported_input_tokens, totals.charged_micro_usd),
        (3, 1)
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        99
    );
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT count(*),sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind='usage'",
    )
    .bind(&account)
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(rows, (2, -1));
    assert!(
        sqlx::query("UPDATE model_usage_receipts SET payload='{}' WHERE session='replay-correct'")
            .execute(&app.store.0)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM model_usage_receipts WHERE session='replay-correct'")
            .execute(&app.store.0)
            .await
            .is_err()
    );
    let cursor: String =
        sqlx::query_scalar("SELECT brain_cursor FROM sessions WHERE id='replay-correct'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(cursor, "restored:4");
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_rolls_back_projection_receipt_money_and_cursor_together() {
    let (_directory, app, account) = app(100).await;
    session(&app, &account, "atomic-correct").await;
    record(
        &app,
        "atomic-correct",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    record(
        &app,
        "atomic-correct",
        &request(2, "r", "completed", usage(Some(12), Some(0))),
    )
    .await;
    sqlx::raw_sql(
        "CREATE FUNCTION fail_correction_cursor() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW.brain_cursor='cursor:3' THEN RAISE EXCEPTION 'fixture commit failure'; END IF; RETURN NEW; END $$;
        CREATE TRIGGER fail_correction_cursor BEFORE UPDATE OF brain_cursor ON sessions FOR EACH ROW EXECUTE FUNCTION fail_correction_cursor();",
    ).execute(&app.store.0).await.unwrap();
    let corrected = request(3, "r", "completed", usage(Some(3), Some(0)));
    assert!(
        model_usage::record(&app, "atomic-correct", "cursor:2", &corrected)
            .await
            .is_err()
    );
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (totals.reported_input_tokens, totals.charged_micro_usd),
        (12, 4)
    );
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM model_usage_receipts WHERE session='atomic-correct'",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(receipts, 2);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        96
    );
    sqlx::query("DROP TRIGGER fail_correction_cursor ON sessions")
        .execute(&app.store.0)
        .await
        .unwrap();
    assert!(
        model_usage::record(&app, "atomic-correct", "cursor:2", &corrected)
            .await
            .unwrap()
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        99
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_rejects_negative_inconsistent_and_overflowing_quantities() {
    let (_directory, app, account) = app(100).await;
    session(&app, &account, "invalid-correct").await;
    record(
        &app,
        "invalid-correct",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    let mut inconsistent = usage(None, Some(0));
    inconsistent.availability = "reported".into();
    let mut unknown = usage(Some(0), Some(0));
    unknown.availability = "unknown".into();
    let mut delta = usage(Some(3), Some(0));
    delta.semantics = "delta".into();
    let mut excluded = usage(Some(i64::MAX), Some(0));
    excluded.input_cache = "excluded".into();
    excluded.cache_read_tokens = Some(1);
    for (index, invalid) in [
        usage(Some(-1), Some(0)),
        usage(Some(i64::MAX), Some(1)),
        inconsistent,
        unknown,
        delta,
        excluded,
    ]
    .into_iter()
    .enumerate()
    {
        let event = request(100 + index as u64, "r", "completed", invalid);
        assert!(
            model_usage::record(&app, "invalid-correct", "cursor:1", &event)
                .await
                .is_err()
        );
    }
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM model_usage_receipts WHERE session='invalid-correct'",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(receipts, 1);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        100
    );
    record(
        &app,
        "invalid-correct",
        &request(2, "r", "completed", usage(Some(3), Some(0))),
    )
    .await;
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        1
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_respects_existing_holds_and_suspension_without_suppressing_credits() {
    let (_directory, app, account) = app(100).await;
    session(&app, &account, "held-correct").await;
    let mut tx = app.store.0.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(&account)
        .execute(&mut *tx)
        .await
        .unwrap();
    billing::reserve_in(
        &mut tx,
        &account,
        billing::Reservation {
            id: "held-compute",
            resource: "held-correct",
            meter: billing::Meter::SandboxMs,
            max_units: 95,
            max_cost: Some(95),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    record(
        &app,
        "held-correct",
        &request(1, "r", "started", usage(None, None)),
    )
    .await;
    record(
        &app,
        "held-correct",
        &request(2, "r", "completed", usage(Some(30), Some(0))),
    )
    .await;
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        5
    );
    record(
        &app,
        "held-correct",
        &request(3, "r", "completed", usage(Some(6), Some(0))),
    )
    .await;
    sqlx::query("UPDATE wallets SET suspended=TRUE WHERE account=$1")
        .bind(&account)
        .execute(&app.store.0)
        .await
        .unwrap();
    record(
        &app,
        "held-correct",
        &request(4, "r", "completed", usage(Some(9), Some(0))),
    )
    .await;
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        2
    );
    record(
        &app,
        "held-correct",
        &request(5, "r", "completed", usage(Some(3), Some(0))),
    )
    .await;
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(
        (
            wallet.balance_micro_usd,
            wallet.reserved_micro_usd,
            wallet.spent_this_month_micro_usd
        ),
        (99, 95, 1)
    );
    assert!(wallet.suspended);
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_monthly_net_credits_do_not_create_a_per_update_charge_cap() {
    for split in [false, true] {
        let (_directory, app, account) = app(100).await;
        session(&app, &account, "monthly-correct").await;
        // Seed the original debit in the previous month without editing its ledger row.
        sqlx::raw_sql(
            "CREATE FUNCTION previous_month_usage() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN IF NEW.kind='usage' THEN NEW.created=extract(epoch FROM
            (date_trunc('month',transaction_timestamp() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'))::bigint-1;
            END IF; RETURN NEW; END $$;
            CREATE TRIGGER previous_month_usage BEFORE INSERT ON credit_ledger FOR EACH ROW EXECUTE FUNCTION previous_month_usage();",
        ).execute(&app.store.0).await.unwrap();
        record(
            &app,
            "monthly-correct",
            &request(1, "r", "started", usage(None, None)),
        )
        .await;
        record(
            &app,
            "monthly-correct",
            &request(2, "r", "completed", usage(Some(6), Some(0))),
        )
        .await;
        sqlx::query("DROP TRIGGER previous_month_usage ON credit_ledger")
            .execute(&app.store.0)
            .await
            .unwrap();
        billing::settings(
            &app,
            &account,
            BillingSettings {
                pricebook: "tokens-v1".into(),
                spend_limit_micro_usd: 1,
            },
        )
        .await
        .unwrap();
        record(
            &app,
            "monthly-correct",
            &request(3, "r", "completed", usage(Some(0), Some(0))),
        )
        .await;
        assert_eq!(
            billing::wallet(&app, &account)
                .await
                .unwrap()
                .spent_this_month_micro_usd,
            -2
        );
        if split {
            record(
                &app,
                "monthly-correct",
                &request(4, "r", "completed", usage(Some(3), Some(0))),
            )
            .await;
        }
        record(
            &app,
            "monthly-correct",
            &request(5, "r", "completed", usage(Some(6), Some(0))),
        )
        .await;
        let wallet = billing::wallet(&app, &account).await.unwrap();
        assert_eq!(
            (wallet.balance_micro_usd, wallet.spent_this_month_micro_usd),
            (98, 0)
        );
        assert_eq!(
            model_usage::totals(&app.store, &account)
                .await
                .unwrap()
                .charged_micro_usd,
            2
        );
        record(
            &app,
            "monthly-correct",
            &request(6, "r", "completed", usage(Some(12), Some(0))),
        )
        .await;
        let wallet = billing::wallet(&app, &account).await.unwrap();
        assert_eq!(
            (wallet.balance_micro_usd, wallet.spent_this_month_micro_usd),
            (97, 1)
        );
        app.store.0.close().await;
    }
}

#[tokio::test]
async fn correction_independent_session_churn_matches_a_full_evidence_rebuild() {
    let (_directory, app, account) = app(100).await;
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..8 {
        let id = format!("churn-{index}");
        session(&app, &account, &id).await;
        let app = app.clone();
        tasks.spawn(async move {
            let mut events = vec![
                request(1, "r", "started", usage(None, None)),
                request(2, "r", "completed", usage(Some((index + 1) * 3), Some(0))),
            ];
            for (sequence, attempt, state, count) in [
                (3, 1, "started", None),
                (4, 1, "completed", Some(3)),
                (5, 2, "started", None),
                (6, 2, "completed", Some(6)),
                (8, 1, "completed", Some(4)),
            ] {
                let mut event = request(sequence, "r", state, usage(count, count.map(|_| 0)));
                event.data["attempt_id"] = json!(format!("{attempt:032x}"));
                event.data["attempts"] = json!("observed");
                events.push(event);
            }
            events.push(request(7, "r", "completed", usage(Some(300), Some(0))));
            events.sort_by_key(|event| event.id.clone());
            for event in events {
                assert!(record(&app, &id, &event).await);
            }
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
    let rows = sqlx::query(
        "SELECT session,request_id,attempt_id,terminal,input_tokens,output_tokens FROM brain_model_usage",
    ).fetch_all(&app.store.0).await.unwrap();
    let mut families =
        std::collections::BTreeMap::<(String, String), Vec<(bool, bool, i64)>>::new();
    for row in rows {
        families
            .entry((row.get("session"), row.get("request_id")))
            .or_default()
            .push((
                !row.get::<String, _>("attempt_id").is_empty(),
                row.get("terminal"),
                row.get::<Option<i64>, _>("input_tokens").unwrap_or(0)
                    + row.get::<Option<i64>, _>("output_tokens").unwrap_or(0),
            ));
    }
    let rebuilt: i64 = families
        .values()
        .map(|observations| {
            let physical = observations.iter().any(|(physical, _, _)| *physical);
            observations
                .iter()
                .filter(|(attempt, terminal, _)| *attempt == physical && *terminal)
                .map(|(_, _, tokens)| tokens)
                .sum::<i64>()
        })
        .sum();
    assert_eq!(rebuilt, 80);
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            totals.reported_input_tokens,
            totals.rated_micro_usd,
            totals.charged_micro_usd
        ),
        (rebuilt, rebuilt / 3, rebuilt / 3)
    );
    let debits: i64 = sqlx::query_scalar(
        "SELECT -sum(delta)::bigint FROM credit_ledger WHERE account=$1 AND kind='usage'",
    )
    .bind(&account)
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(debits, rebuilt / 3);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd
            + debits,
        100
    );
    app.store.0.close().await;
}

async fn opening_usage(
    preview: bool,
) -> (
    tempfile::TempDir,
    aex_server::store::Store,
    String,
    Vec<Event>,
) {
    let directory = tempfile::tempdir().unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect(&common::database(directory.path()).await)
        .await
        .unwrap();
    let mut migrations = sqlx::migrate!();
    migrations
        .migrations
        .to_mut()
        .retain(|migration| migration.version < 14);
    migrations.run(&pool).await.unwrap();
    let store = aex_server::store::Store(pool);
    let config = token_config(directory.path());
    billing::initialize(&store, config.billing.as_ref().unwrap())
        .await
        .unwrap();
    let account = store.create_account(&config.limits).await.unwrap();
    let events = vec![
        request(1, "old", "started", usage(None, None)),
        request(2, "old", "completed", usage(Some(12), Some(0))),
        request(3, "old", "completed", usage(Some(3), Some(0))),
    ];
    let started = time::OffsetDateTime::parse(
        &events[0].time,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let started_ms = i64::try_from(started.unix_timestamp_nanos() / 1_000_000).unwrap();
    if !preview {
        sqlx::query("INSERT INTO wallets(account,pricebook,accepted_at,balance,spend_limit) VALUES($1,'tokens-v1',0,0,100)")
            .bind(&account).execute(&store.0).await.unwrap();
        sqlx::query("INSERT INTO model_price_history(account,pricebook,effective_ms) VALUES($1,'tokens-v1',0)")
            .bind(&account).execute(&store.0).await.unwrap();
        billing::adjust(&store, &account, "fund", 100, "opening fixture funds")
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions(id,account,created,runtime,state,model_complete) VALUES('retained',$1,0,'retained','deleted',TRUE)")
            .bind(&account).execute(&store.0).await.unwrap();
        sqlx::query("INSERT INTO model_usage(session,sequence,account,pricebook,started_ms,terminal,complete,input_tokens,output_tokens,rated,charged)
            VALUES('retained',1,$1,'tokens-v1',0,TRUE,TRUE,3,0,1,1)")
            .bind(&account).execute(&store.0).await.unwrap();
        sqlx::query(
            "INSERT INTO credit_ledger(account,kind,reference,delta,description,created)
            VALUES($1,'usage','model:retained:1',-1,'retained opening usage',0),
            ($1,'usage',$2,-4,'Brain opening usage',0)",
        )
        .bind(&account)
        .bind(format!(
            "brain:opening:{}:",
            events[0].data["request_id"].as_str().unwrap()
        ))
        .execute(&store.0)
        .await
        .unwrap();
        sqlx::query("UPDATE wallets SET balance=95 WHERE account=$1")
            .bind(&account)
            .execute(&store.0)
            .await
            .unwrap();
        sqlx::query("INSERT INTO model_usage_totals(account,pricebook,tokens,rated) VALUES($1,'tokens-v1',15,5)")
            .bind(&account).execute(&store.0).await.unwrap();
    }
    sqlx::query("INSERT INTO sessions(id,account,created,runtime,brain_cursor,model_observed_at) VALUES('opening',$1,0,'brain','cursor:3',$2)")
        .bind(&account).bind(model_usage::now_ms()).execute(&store.0).await.unwrap();
    sqlx::query("INSERT INTO brain_model_usage(session,request_id,attempt_id,account,pricebook,started_ms,terminal,complete,evidence,input_tokens,output_tokens,rated,charged)
        VALUES('opening',$1,'',$2,$3,$4,TRUE,TRUE,$5,12,0,$6,$6)")
        .bind(events[0].data["request_id"].as_str().unwrap()).bind(&account)
        .bind((!preview).then_some("tokens-v1")).bind(started_ms)
        .bind(serde_json::to_string(&events[1].data).unwrap()).bind(if preview { 0i64 } else { 4 })
        .execute(&store.0).await.unwrap();
    (directory, store, account, events)
}

async fn upgrade_usage(directory: &std::path::Path, store: aex_server::store::Store) -> App {
    store.0.close().await;
    App::open(
        token_config(directory),
        "b".repeat(32),
        "o".repeat(32),
        common::database(directory).await,
        "s".repeat(32),
    )
    .await
    .unwrap()
}

async fn opening_history(app: &mut App, events: Vec<Event>) -> tokio::task::JoinHandle<()> {
    use axum::{Json, Router, extract::Query, routing::get};
    brain_server(app, Router::new().route("/sessions/opening/events",
        get(move |Query(query): Query<std::collections::BTreeMap<String, String>>| {
            let events = events.clone();
            async move {
                assert_eq!(query["limit"], "100");
                if query.get("after").is_none_or(String::is_empty) {
                    Json(json!({"next_cursor":events.last().and_then(|event| event.cursor.clone()),"events":events}))
                } else {
                    assert_eq!(query["after"], events.last().unwrap().cursor.as_deref().unwrap());
                    Json(json!({"events":[],"next_cursor":query["after"]}))
                }
            }
        }))).await
}

async fn cutover_review(app: &App, account: &str) -> aex_server::error::Result<serde_json::Value> {
    aex_server::operator::execute(
        app,
        aex_server::operator::Operation::ReviewModelUsage {
            account: account.into(),
        },
    )
    .await
}

async fn cutover_accept(
    app: &App,
    account: &str,
    fingerprint: &str,
) -> aex_server::error::Result<serde_json::Value> {
    aex_server::operator::execute(
        app,
        aex_server::operator::Operation::AcceptModelUsage {
            account: account.into(),
            fingerprint: fingerprint.into(),
        },
    )
    .await
}

#[tokio::test]
async fn cutover_preserves_history_requires_drain_and_accepts_only_the_current_report_once() {
    let (directory, store, account, events) = opening_usage(false).await;
    let before: serde_json::Value =
        sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(l) ORDER BY l.id) FROM credit_ledger l")
            .fetch_one(&store.0)
            .await
            .unwrap();
    let mut app = upgrade_usage(directory.path(), store).await;
    let server = opening_history(&mut app, events.clone()).await;
    assert!(model_usage::totals(&app.store, &account).await.is_err());
    assert!(
        model_usage::record(
            &app,
            "opening",
            "cursor:3",
            &request(4, "old", "completed", usage(Some(6), Some(0)))
        )
        .await
        .is_err()
    );
    app.accepting
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(cutover_review(&app, &account).await.is_err());
    aex_server::operator::execute(&app, aex_server::operator::Operation::Drain)
        .await
        .unwrap();
    let permit = app.requests.clone().acquire_owned().await.unwrap();
    assert!(cutover_review(&app, &account).await.is_err());
    drop(permit);
    assert_eq!(
        cutover_review(&app, &account).await.unwrap()["state"],
        "replaying"
    );
    assert!(cutover_accept(&app, &account, "unreviewed").await.is_err());
    assert_eq!(
        cutover_review(&app, &account).await.unwrap()["complete"],
        true
    );
    let report = cutover_review(&app, &account).await.unwrap();
    assert_eq!(cutover_review(&app, &account).await.unwrap(), report);
    assert_eq!(report["report"]["adjustments"][0]["tokens_before"], 15);
    assert_eq!(report["report"]["adjustments"][0]["tokens_after"], 6);
    assert_eq!(report["report"]["adjustments"][0]["charged_after"], 2);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        95
    );
    assert!(
        cutover_accept(&app, &account, "wrong-report")
            .await
            .is_err()
    );
    billing::adjust(
        &app.store,
        &account,
        "later-funds",
        1,
        "change the reviewed balance",
    )
    .await
    .unwrap();
    assert!(
        cutover_accept(&app, &account, report["fingerprint"].as_str().unwrap())
            .await
            .is_err()
    );
    let report = cutover_review(&app, &account).await.unwrap();
    let fingerprint = report["fingerprint"].as_str().unwrap();
    let accepted = cutover_accept(&app, &account, fingerprint).await.unwrap();
    assert_eq!(
        cutover_accept(&app, &account, fingerprint).await.unwrap(),
        accepted
    );
    assert_eq!(cutover_review(&app, &account).await.unwrap(), accepted);
    assert!(
        cutover_accept(&app, &account, "another-report")
            .await
            .is_err()
    );
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (
            totals.reported_input_tokens,
            totals.rated_micro_usd,
            totals.charged_micro_usd
        ),
        (6, 2, 2)
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        99
    );
    let original_ids = before
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_i64().unwrap())
        .collect::<Vec<_>>();
    let preserved: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(l) ORDER BY l.id) FROM credit_ledger l WHERE id=ANY($1)",
    )
    .bind(original_ids)
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(preserved, before);
    assert!(
        sqlx::query("DELETE FROM model_usage_opening_brain")
            .execute(&app.store.0)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE model_usage SET charged=0")
            .execute(&app.store.0)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM model_usage_cutovers")
            .execute(&app.store.0)
            .await
            .is_err()
    );
    let retained: (String, String, bool) =
        sqlx::query_as("SELECT state,runtime,model_complete FROM sessions WHERE id='retained'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(retained, ("deleted".into(), "retained".into(), true));
    let mut replay = events[1].clone();
    replay.cursor = Some("restored:4".into());
    assert!(record(&app, "opening", &replay).await);
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        2
    );
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        99
    );
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
}

#[tokio::test]
async fn cutover_blocks_missing_checkpoints_missing_bases_and_nonadvancing_history() {
    for fault in ["checkpoint", "basis", "cursor"] {
        let (directory, store, account, mut events) = opening_usage(false).await;
        match fault {
            "checkpoint" => {
                events.pop();
            }
            "basis" => events = vec![event(3, "session.status", json!({"status":"idle"}))],
            "cursor" => events[1].cursor = events[0].cursor.clone(),
            _ => unreachable!(),
        }
        let mut app = upgrade_usage(directory.path(), store).await;
        let server = opening_history(&mut app, events).await;
        if fault != "cursor" {
            assert!(cutover_review(&app, &account).await.is_ok());
        }
        if fault == "basis" {
            assert!(cutover_review(&app, &account).await.is_ok());
        }
        assert!(cutover_review(&app, &account).await.is_err(), "{fault}");
        assert!(
            cutover_accept(&app, &account, "missing-evidence")
                .await
                .is_err()
        );
        assert!(model_usage::totals(&app.store, &account).await.is_err());
        let cursor: String =
            sqlx::query_scalar("SELECT brain_cursor FROM sessions WHERE id='opening'")
                .fetch_one(&app.store.0)
                .await
                .unwrap();
        assert_eq!(cursor, "cursor:3");
        assert_eq!(
            billing::wallet(&app, &account)
                .await
                .unwrap()
                .balance_micro_usd,
            95
        );
        server.abort();
        let _ = server.await;
        app.store.0.close().await;
    }
}

#[tokio::test]
async fn cutover_rejects_unreconciled_opening_wallet_quantities_and_receipts() {
    for fault in [
        "wallet",
        "tokens",
        "receipt",
        "price",
        "legacy-quantity",
        "missing-zero-receipt",
    ] {
        let (directory, store, account, events) = opening_usage(false).await;
        let sql = match fault {
            "wallet" => "UPDATE wallets SET balance=94",
            "tokens" => "UPDATE model_usage_totals SET tokens=16",
            "receipt" => "UPDATE brain_model_usage SET charged=3",
            "price" => "UPDATE brain_model_usage SET pricebook=NULL",
            "legacy-quantity" => "UPDATE model_usage SET input_tokens=-1,output_tokens=4",
            "missing-zero-receipt" => "INSERT INTO model_usage(session,sequence,account,pricebook,started_ms,terminal,complete,input_tokens,output_tokens)
                SELECT session,sequence+1,account,pricebook,started_ms,TRUE,TRUE,0,0 FROM model_usage",
            _ => unreachable!(),
        };
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&store.0)
            .await
            .unwrap();
        let mut app = upgrade_usage(directory.path(), store).await;
        let server = opening_history(&mut app, events).await;
        cutover_review(&app, &account).await.unwrap();
        cutover_review(&app, &account).await.unwrap();
        assert!(
            cutover_review(&app, &account).await.is_err(),
            "unreconciled {fault} was accepted for review"
        );
        assert!(model_usage::totals(&app.store, &account).await.is_err());
        server.abort();
        let _ = server.await;
        app.store.0.close().await;
    }
}

#[tokio::test]
async fn cutover_preserves_unpriced_preview_work_after_accepting_a_paid_offer() {
    let (directory, store, account, events) = opening_usage(true).await;
    let mut app = upgrade_usage(directory.path(), store).await;
    billing::settings(
        &app,
        &account,
        BillingSettings {
            pricebook: "tokens-v1".into(),
            spend_limit_micro_usd: 100,
        },
    )
    .await
    .unwrap();
    billing::adjust(&app.store, &account, "fund", 100, "new paid offer")
        .await
        .unwrap();
    let server = opening_history(&mut app, events).await;
    cutover_review(&app, &account).await.unwrap();
    cutover_review(&app, &account).await.unwrap();
    let report = cutover_review(&app, &account).await.unwrap();
    assert_eq!(report["report"]["adjustments"], json!([]));
    cutover_accept(&app, &account, report["fingerprint"].as_str().unwrap())
        .await
        .unwrap();
    record(
        &app,
        "opening",
        &request(4, "old", "completed", usage(Some(6), Some(0))),
    )
    .await;
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        100
    );
    record(
        &app,
        "opening",
        &request(5, "new", "started", usage(None, None)),
    )
    .await;
    record(
        &app,
        "opening",
        &request(6, "new", "completed", usage(Some(3), Some(0))),
    )
    .await;
    let totals = model_usage::totals(&app.store, &account).await.unwrap();
    assert_eq!(
        (totals.reported_input_tokens, totals.charged_micro_usd),
        (9, 1)
    );
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
}

#[tokio::test]
async fn cutover_migration_failure_leaves_the_previous_schema_and_money_intact() {
    let (_directory, store, account, _events) = opening_usage(false).await;
    sqlx::query("UPDATE brain_model_usage SET charged=6")
        .execute(&store.0)
        .await
        .unwrap();
    assert!(sqlx::migrate!().run(&store.0).await.is_err());
    let charged: i64 =
        sqlx::query_scalar("SELECT charged FROM brain_model_usage WHERE session='opening'")
            .fetch_one(&store.0)
            .await
            .unwrap();
    assert_eq!(charged, 6);
    let version: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&store.0)
        .await
        .unwrap();
    assert_eq!(version, 13);
    let balance: i64 = sqlx::query_scalar("SELECT balance FROM wallets WHERE account=$1")
        .bind(account)
        .fetch_one(&store.0)
        .await
        .unwrap();
    assert_eq!(balance, 95);
    store.0.close().await;
}

#[tokio::test]
async fn cutover_acceptance_rolls_back_all_changes_and_recovers_after_reopen() {
    let (directory, store, account, mut events) = opening_usage(false).await;
    events.push(event(4, "session.status", json!({"status":"closed"})));
    let mut app = upgrade_usage(directory.path(), store).await;
    let server = opening_history(&mut app, events).await;
    cutover_review(&app, &account).await.unwrap();
    cutover_review(&app, &account).await.unwrap();
    let report = cutover_review(&app, &account).await.unwrap();
    sqlx::raw_sql(
        "CREATE FUNCTION fail_cutover_acceptance() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'fixture acceptance failure'; END $$;
        CREATE TRIGGER fail_cutover_acceptance BEFORE UPDATE OF accepted_fingerprint ON model_usage_cutovers
        FOR EACH ROW EXECUTE FUNCTION fail_cutover_acceptance();",
    ).execute(&app.store.0).await.unwrap();
    assert!(
        cutover_accept(&app, &account, report["fingerprint"].as_str().unwrap())
            .await
            .is_err()
    );
    let state: (String, bool) =
        sqlx::query_as("SELECT brain_cursor,model_complete FROM sessions WHERE id='opening'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(state, ("cursor:3".into(), false));
    assert!(model_usage::totals(&app.store, &account).await.is_err());
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        95
    );
    sqlx::query("DROP TRIGGER fail_cutover_acceptance ON model_usage_cutovers")
        .execute(&app.store.0)
        .await
        .unwrap();
    let report = cutover_review(&app, &account).await.unwrap();
    let fingerprint = report["fingerprint"].as_str().unwrap();
    let accepted = cutover_accept(&app, &account, fingerprint).await.unwrap();
    app.store.0.close().await;
    app.store = aex_server::store::Store::open(&common::database(directory.path()).await)
        .await
        .unwrap();
    assert_eq!(
        cutover_accept(&app, &account, fingerprint).await.unwrap(),
        accepted
    );
    let state: (String, bool) =
        sqlx::query_as("SELECT brain_cursor,model_complete FROM sessions WHERE id='opening'")
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(state, ("cursor:4".into(), true));
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        98
    );
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
}

#[tokio::test]
async fn cutover_checks_retained_only_accounts_and_orphaned_opening_aggregates() {
    let (directory, store, _account, _events) = opening_usage(false).await;
    let retained = store
        .create_account(&token_config(directory.path()).limits)
        .await
        .unwrap();
    sqlx::query("INSERT INTO wallets(account,pricebook,accepted_at,balance,spend_limit) VALUES($1,'tokens-v1',0,0,100)")
        .bind(&retained).execute(&store.0).await.unwrap();
    billing::adjust(&store, &retained, "fund", 100, "retained account funding")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO sessions(id,account,created,runtime,state,model_complete)
        VALUES('retained-only',$1,0,'retained','deleted',TRUE)",
    )
    .bind(&retained)
    .execute(&store.0)
    .await
    .unwrap();
    sqlx::query("INSERT INTO model_usage(session,sequence,account,pricebook,started_ms,terminal,complete,input_tokens,output_tokens,rated,charged)
        VALUES('retained-only',1,$1,'tokens-v1',0,TRUE,TRUE,3,0,1,1)")
        .bind(&retained).execute(&store.0).await.unwrap();
    sqlx::query(
        "INSERT INTO credit_ledger(account,kind,reference,delta,description,created)
        VALUES($1,'usage','model:retained-only:1',-1,'retained opening charge',0)",
    )
    .bind(&retained)
    .execute(&store.0)
    .await
    .unwrap();
    sqlx::query("UPDATE wallets SET balance=99 WHERE account=$1")
        .bind(&retained)
        .execute(&store.0)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO model_usage_totals(account,pricebook,tokens,rated) VALUES($1,'tokens-v1',3,1)",
    )
    .bind(&retained)
    .execute(&store.0)
    .await
    .unwrap();
    let orphan = store
        .create_account(&token_config(directory.path()).limits)
        .await
        .unwrap();
    sqlx::query("INSERT INTO wallets(account,pricebook,accepted_at,balance,spend_limit) VALUES($1,'tokens-v1',0,0,100)")
        .bind(&orphan).execute(&store.0).await.unwrap();
    sqlx::query(
        "INSERT INTO model_usage_totals(account,pricebook,tokens,rated) VALUES($1,'tokens-v1',1,0)",
    )
    .bind(&orphan)
    .execute(&store.0)
    .await
    .unwrap();
    let app = upgrade_usage(directory.path(), store).await;
    assert!(model_usage::totals(&app.store, &retained).await.is_err());
    assert!(model_usage::totals(&app.store, &orphan).await.is_err());
    assert!(cutover_review(&app, &orphan).await.is_err());
    let report = cutover_review(&app, &retained).await.unwrap();
    assert_eq!(report["report"]["adjustments"][0]["charged_before"], 1);
    assert_eq!(report["report"]["adjustments"][0]["charged_after"], 1);
    cutover_accept(&app, &retained, report["fingerprint"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        model_usage::totals(&app.store, &retained)
            .await
            .unwrap()
            .charged_micro_usd,
        1
    );
    assert_eq!(
        billing::wallet(&app, &retained)
            .await
            .unwrap()
            .balance_micro_usd,
        99
    );
    assert!(model_usage::totals(&app.store, &orphan).await.is_err());
    app.store.0.close().await;
}

#[tokio::test]
async fn correction_month_boundaries_use_utc_independently_of_the_database_timezone() {
    let (directory, mut app, account) = app(100).await;
    app.store.0.close().await;
    app.store = aex_server::store::Store(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query("SET TIME ZONE 'Pacific/Kiritimati'")
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&common::database(directory.path()).await)
            .await
            .unwrap(),
    );
    let mut tx = app.store.0.begin().await.unwrap();
    let (start, end): (i64, i64) = sqlx::query_as(
        "SELECT extract(epoch FROM (date_trunc('month',transaction_timestamp() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'))::bigint,
        extract(epoch FROM ((date_trunc('month',transaction_timestamp() AT TIME ZONE 'UTC')+interval '1 month') AT TIME ZONE 'UTC'))::bigint",
    ).fetch_one(&mut *tx).await.unwrap();
    for (reference, created, delta) in [
        ("prior-month", start - 1, -7i64),
        ("start-month", start, -3),
        ("end-month", end - 1, -5),
        ("next-month", end, -11),
        ("month-credit", start, 2),
    ] {
        sqlx::query("INSERT INTO credit_ledger(account,kind,reference,delta,description,created) VALUES($1,'usage',$2,$3,'UTC boundary fixture',$4)")
            .bind(&account).bind(reference).bind(delta).bind(created).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE wallets SET balance=balance+$1 WHERE account=$2")
            .bind(delta)
            .bind(&account)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    let wallet = billing::wallet(&app, &account).await.unwrap();
    assert_eq!(
        (wallet.balance_micro_usd, wallet.spent_this_month_micro_usd),
        (76, 6)
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn cutover_pending_accounts_do_not_occupy_observation_slots() {
    use axum::{Json, Router, extract::Path, routing::get};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio_util::sync::CancellationToken;

    let (directory, store, blocked, _events) = opening_usage(false).await;
    let mut app = upgrade_usage(directory.path(), store).await;
    for index in 0..40 {
        session(&app, &blocked, &format!("pending-{index:02}")).await;
    }
    let ready = app.store.create_account(&app.config.limits).await.unwrap();
    billing::settings(
        &app,
        &ready,
        BillingSettings {
            pricebook: "tokens-v1".into(),
            spend_limit_micro_usd: 100,
        },
    )
    .await
    .unwrap();
    billing::adjust(&app.store, &ready, "fund", 100, "independent account")
        .await
        .unwrap();
    session(&app, &ready, "ready").await;
    sqlx::query("UPDATE sessions SET model_observed_at=0 WHERE id='ready'")
        .execute(&app.store.0)
        .await
        .unwrap();
    let blocked_reads = Arc::new(AtomicUsize::new(0));
    let pending = CancellationToken::new();
    let (reads, waiting) = (blocked_reads.clone(), pending.clone());
    let routes = Router::new()
        .route(
            "/sessions/{id}",
            get(|Path(id): Path<String>| async move { Json(brain_summary(&id, "idle")) }),
        )
        .route(
            "/sessions/{id}/events",
            get(move |Path(id): Path<String>| {
                let (reads, waiting) = (reads.clone(), waiting.clone());
                async move {
                    if id != "ready" {
                        reads.fetch_add(1, Ordering::SeqCst);
                        waiting.cancelled().await;
                    }
                    Json(json!({"events":[],"next_cursor":""}))
                }
            }),
        );
    let server = brain_server(&mut app, routes).await;
    let stop = CancellationToken::new();
    let worker = tokio::spawn(model_usage::run(app.clone(), stop.clone()));
    let observed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let age: i64 =
                sqlx::query_scalar("SELECT model_observed_at FROM sessions WHERE id='ready'")
                    .fetch_one(&app.store.0)
                    .await
                    .unwrap();
            if age > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    stop.cancel();
    pending.cancel();
    worker.await.unwrap();
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
    observed.expect("pending cutovers occupied all observation slots ahead of a ready account");
    assert_eq!(blocked_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cutover_completed_sessions_keep_their_history_until_review_acceptance() {
    use axum::{
        Json, Router,
        extract::Query,
        http::StatusCode,
        routing::{delete, get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let (directory, store, account, mut events) = opening_usage(false).await;
    events.push(event(4, "session.status", json!({"status":"closed"})));
    sqlx::query(
        "UPDATE sessions SET model_complete=TRUE,brain_cursor='cursor:4' WHERE id='opening'",
    )
    .execute(&store.0)
    .await
    .unwrap();
    let mut app = upgrade_usage(directory.path(), store).await;
    let deleted = Arc::new(AtomicUsize::new(0));
    let calls = deleted.clone();
    let server = brain_server(
        &mut app,
        Router::new()
            .route(
                "/sessions/opening/close",
                post(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/sessions/opening/events",
                get(
                    move |Query(query): Query<std::collections::BTreeMap<String, String>>| {
                        let events = events.clone();
                        async move {
                            assert_eq!(query["limit"], "100");
                            if query.get("after").is_none_or(String::is_empty) {
                                Json(json!({"events":events,"next_cursor":"cursor:4"}))
                            } else {
                                assert_eq!(query["after"], "cursor:4");
                                Json(json!({"events":[],"next_cursor":"cursor:4"}))
                            }
                        }
                    },
                ),
            )
            .route(
                "/sessions/opening",
                delete(move || {
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            ),
    )
    .await;
    let blocked = aex_server::sessions::delete(&app, "opening", &Default::default()).await;
    let blocked_deletes = deleted.load(Ordering::SeqCst);
    if blocked.is_ok() || blocked_deletes != 0 {
        server.abort();
        let _ = server.await;
        app.store.0.close().await;
        panic!("pending cutover allowed completed-session history deletion");
    }
    assert_eq!(blocked.unwrap_err().0, StatusCode::CONFLICT);
    cutover_review(&app, &account).await.unwrap();
    cutover_review(&app, &account).await.unwrap();
    let report = cutover_review(&app, &account).await.unwrap();
    cutover_accept(&app, &account, report["fingerprint"].as_str().unwrap())
        .await
        .unwrap();
    let removed = aex_server::sessions::delete(&app, "opening", &Default::default())
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    assert_eq!(deleted.load(Ordering::SeqCst), 1);
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        2
    );
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
}

#[tokio::test]
async fn cutover_replays_bounded_pages_before_an_explicitly_reviewed_debit() {
    use axum::{Json, Router, extract::Query, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let (directory, store, account, mut events) = opening_usage(false).await;
    events.extend(
        (4..=205).map(|sequence| event(sequence, "session.status", json!({"status":"idle"}))),
    );
    events.push(request(206, "old", "completed", usage(Some(30), Some(0))));
    let mut app = upgrade_usage(directory.path(), store).await;
    let oversized = Arc::new(AtomicBool::new(true));
    let invalid = oversized.clone();
    let server = brain_server(&mut app, Router::new().route("/sessions/opening/events",
        get(move |Query(query): Query<std::collections::BTreeMap<String, String>>| {
            let (events, invalid) = (events.clone(), invalid.clone());
            async move {
                assert_eq!(query["limit"], "100");
                let after = query.get("after").map(String::as_str).unwrap_or("");
                let start = if after.is_empty() { 0 } else {
                    events.iter().position(|event| event.cursor.as_deref() == Some(after)).unwrap() + 1
                };
                let count = if invalid.load(Ordering::SeqCst) { 101 } else { 100 };
                let page = &events[start..(start + count).min(events.len())];
                Json(json!({"events":page,"next_cursor":page.last().and_then(|event| event.cursor.as_deref()).unwrap_or(after)}))
            }
        }))).await;
    assert!(cutover_review(&app, &account).await.is_err());
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM model_usage_receipts")
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    assert_eq!(receipts, 0);
    oversized.store(false, Ordering::SeqCst);
    for _ in 0..3 {
        let progress = cutover_review(&app, &account).await.unwrap();
        assert_eq!(progress["state"], "replaying");
        assert_eq!(progress["complete"], false);
        assert_eq!(
            billing::wallet(&app, &account)
                .await
                .unwrap()
                .balance_micro_usd,
            95
        );
        let cursor: String =
            sqlx::query_scalar("SELECT brain_cursor FROM sessions WHERE id='opening'")
                .fetch_one(&app.store.0)
                .await
                .unwrap();
        assert_eq!(cursor, "cursor:3");
    }
    assert_eq!(
        cutover_review(&app, &account).await.unwrap()["complete"],
        true
    );
    let report = cutover_review(&app, &account).await.unwrap();
    assert_eq!(report["report"]["adjustments"][0]["tokens_after"], 33);
    assert_eq!(report["report"]["adjustments"][0]["charged_before"], 5);
    assert_eq!(report["report"]["adjustments"][0]["charged_after"], 11);
    cutover_accept(&app, &account, report["fingerprint"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        89
    );
    assert_eq!(
        model_usage::totals(&app.store, &account)
            .await
            .unwrap()
            .charged_micro_usd,
        11
    );
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
}

#[tokio::test]
async fn cutover_physical_first_opening_uses_zero_value_receipts_not_logical_aggregates() {
    let (directory, store, account, mut events) = opening_usage(false).await;
    let attempt = format!("{:032x}", 1);
    for (sequence, physical, state, count) in [
        (4, false, "started", None),
        (5, true, "started", None),
        (6, true, "completed", Some(1)),
        (7, false, "completed", Some(9)),
    ] {
        let mut snapshot = request(
            sequence,
            "physical-first",
            state,
            usage(count, count.map(|_| 0)),
        );
        snapshot.data["attempts"] = json!("observed");
        if physical {
            snapshot.data["attempt_id"] = json!(attempt);
        }
        events.push(snapshot);
    }
    let request_id = events[3].data["request_id"].as_str().unwrap();
    for (attempt_id, started, terminal, tokens) in [
        ("", &events[3], &events[6], 9i64),
        (attempt.as_str(), &events[4], &events[5], 1),
    ] {
        let started_ms = i64::try_from(
            time::OffsetDateTime::parse(
                &started.time,
                &time::format_description::well_known::Rfc3339,
            )
            .unwrap()
            .unix_timestamp_nanos()
                / 1_000_000,
        )
        .unwrap();
        sqlx::query("INSERT INTO brain_model_usage(session,request_id,attempt_id,account,pricebook,started_ms,terminal,complete,evidence,input_tokens,output_tokens,rated,charged)
            VALUES('opening',$1,$2,$3,'tokens-v1',$4,TRUE,TRUE,$5,$6,0,0,0)")
            .bind(request_id).bind(attempt_id).bind(&account).bind(started_ms)
            .bind(serde_json::to_string(&terminal.data).unwrap()).bind(tokens)
            .execute(&store.0).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO credit_ledger(account,kind,reference,delta,description,created)
        VALUES($1,'usage',$2,0,'fractional physical opening usage',0)",
    )
    .bind(&account)
    .bind(format!("brain:opening:{request_id}:{attempt}"))
    .execute(&store.0)
    .await
    .unwrap();
    sqlx::query("UPDATE model_usage_totals SET tokens=16 WHERE account=$1")
        .bind(&account)
        .execute(&store.0)
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET brain_cursor='cursor:7' WHERE id='opening'")
        .execute(&store.0)
        .await
        .unwrap();
    let mut app = upgrade_usage(directory.path(), store).await;
    let server = opening_history(&mut app, events).await;
    cutover_review(&app, &account).await.unwrap();
    cutover_review(&app, &account).await.unwrap();
    let report = cutover_review(&app, &account).await.unwrap();
    assert_eq!(report["report"]["adjustments"][0]["tokens_before"], 16);
    assert_eq!(report["report"]["adjustments"][0]["tokens_after"], 7);
    assert_eq!(report["report"]["adjustments"][0]["charged_after"], 2);
    cutover_accept(&app, &account, report["fingerprint"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        98
    );
    server.abort();
    let _ = server.await;
    app.store.0.close().await;
}
