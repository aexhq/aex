mod common;
use aex_server::{
    App,
    config::Config,
    identity::{Principal, digest},
    operator::{Operation, execute},
    store::{Claim, Store},
};
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use tower::ServiceExt;

fn config(path: &std::path::Path) -> Config {
    let mut config: Config =
        serde_json::from_str(include_str!("../../../examples/config.json")).unwrap();
    config.data_dir = path.to_path_buf();
    config.limits.minimum_free_disk_bytes = 1;
    config
}
async fn app() -> (tempfile::TempDir, App, Principal, String) {
    let directory = tempfile::tempdir().unwrap();
    let app = App::open(
        config(directory.path()),
        "b".repeat(32),
        "o".repeat(32),
        common::database(directory.path()).await,
        "s".repeat(32),
    )
    .await
    .unwrap();
    let account = execute(&app, Operation::CreateAccount).await.unwrap()["account"]
        .as_str()
        .unwrap()
        .to_string();
    let key = execute(
        &app,
        Operation::IssueKey {
            account: account.clone(),
        },
    )
    .await
    .unwrap();
    let token = key["token"].as_str().unwrap().to_string();
    let p = app.store.principal(&token).await.unwrap();
    execute(
        &app,
        Operation::ReportUsage {
            observed_at: aex_server::store::now(),
            sessions: Default::default(),
        },
    )
    .await
    .unwrap();
    app.accepting
        .store(true, std::sync::atomic::Ordering::SeqCst);
    (directory, app, p, token)
}
fn summary(id: &str) -> aex_server::brain_contract::Session {
    aex_server::brain_contract::Session {
        id: id.into(),
        harness: "pi".into(),
        status: "idle".into(),
        config: aex_server::brain_contract::SessionConfig {
            model: "openai/gpt-4.1-mini".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn stalled_webhook_bodies_time_out_and_release_request_capacity() {
    use std::{sync::Arc, task::Poll, time::Duration};
    use tokio::sync::{Notify, Semaphore};

    let (_dir, mut app, _, _) = app().await;
    app.requests = Arc::new(Semaphore::new(1));
    let router = aex_server::http::router(app.clone());
    let polled = Arc::new(Notify::new());
    let notify = polled.clone();
    let body = Body::from_stream(futures_util::stream::poll_fn(move |_| {
        notify.notify_one();
        Poll::<Option<Result<axum::body::Bytes, std::io::Error>>>::Pending
    }));
    let mut response = Box::pin(
        router.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/webhooks/stripe")
                .header("content-length", "1")
                .body(body)
                .unwrap(),
        ),
    );
    tokio::select! {
        _ = polled.notified() => {}
        result = &mut response => panic!("webhook ended before reading its body: {result:?}"),
    }
    assert_eq!(app.requests.available_permits(), 0);
    let saturated = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health/live")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(saturated.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = tokio::time::timeout(Duration::from_secs(35), response)
        .await
        .expect("stalled webhook retained admission beyond the body deadline")
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(app.requests.available_permits(), 1);
    let recovered = router
        .oneshot(
            Request::builder()
                .uri("/health/live")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(recovered.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn oversized_webhook_bodies_still_reject_and_release_request_capacity() {
    let (_dir, app, _, _) = app().await;
    let available = app.requests.available_permits();
    let response = aex_server::http::router(app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/webhooks/stripe")
                .body(Body::from(vec![b'x'; (1 << 20) + 1]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(app.requests.available_permits(), available);
}

#[tokio::test]
async fn rejected_turn_keys_retry_after_restart_but_unknown_dispatches_do_not() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let (dir, mut app, p, _) = app().await;
    sqlx::query(
        "INSERT INTO sessions(id,account,created,active_key) VALUES('session',$1,$2,'busy')",
    )
    .bind(&p.account)
    .bind(aex_server::store::now())
    .execute(&app.store.0)
    .await
    .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let upstream = Router::new()
        .route("/sessions/session", get(|| async { Json(summary("session")) }))
        .route("/sessions/session/events", post(move || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                match n {
                    0 => (StatusCode::TOO_MANY_REQUESTS, Json(serde_json::json!({"error":{"code":"overloaded","message":"busy"}}))),
                    1 => (StatusCode::ACCEPTED, Json(serde_json::json!({"id":"input","cursor":"cursor:accepted","time":"2026-10-20T00:00:00Z","type":"user.message","data":{"text":"read"}}))),
                    _ => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"code":"ambiguous","message":"lost response","retryable":false}))),
                }
            }
        }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    Arc::make_mut(&mut app.config).brain_url = format!("http://{}", socket.local_addr().unwrap());
    app.brain = aex_server::brain::Brain::new(&app.config, "b".repeat(32)).unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
    let headers = |key: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("prefer", "respond-async".parse().unwrap());
        headers.insert("idempotency-key", key.parse().unwrap());
        headers
    };
    let body =
        axum::body::Bytes::from_static(br#"{"type":"user.message","text":"read","key":"retry"}"#);
    assert!(
        aex_server::turns::send(&app, &p, "session", &headers("retry"), body.clone())
            .await
            .is_err()
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    app.store.finish_turn("session").await.unwrap();
    let rejected = aex_server::turns::send(&app, &p, "session", &headers("retry"), body.clone())
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM claims WHERE client_key='retry'")
            .fetch_one(&app.store.0)
            .await
            .unwrap(),
        "rejected"
    );
    app.store = Store::open(&common::database(dir.path()).await)
        .await
        .unwrap();
    let changed =
        axum::body::Bytes::from_static(br#"{"type":"user.message","text":"write","key":"retry"}"#);
    assert!(
        aex_server::turns::send(&app, &p, "session", &headers("retry"), changed)
            .await
            .is_err()
    );
    for _ in 0..2 {
        assert_eq!(
            aex_server::turns::send(&app, &p, "session", &headers("retry"), body.clone())
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
    }
    assert_eq!(count.load(Ordering::SeqCst), 2);
    app.store.finish_turn("session").await.unwrap();
    let uncertain = axum::body::Bytes::from_static(
        br#"{"type":"user.message","text":"read","key":"uncertain"}"#,
    );
    assert_eq!(
        aex_server::turns::send(
            &app,
            &p,
            "session",
            &headers("uncertain"),
            uncertain.clone()
        )
        .await
        .unwrap()
        .status(),
        StatusCode::BAD_GATEWAY
    );
    assert!(
        aex_server::turns::send(&app, &p, "session", &headers("uncertain"), uncertain)
            .await
            .is_err()
    );
    assert_eq!(count.load(Ordering::SeqCst), 3);
    server.abort();
}

async fn stalled_turn_admissions(clients: usize) {
    use axum::{Router, routing::get};
    use std::{sync::Arc, time::Duration};
    use tokio::{sync::Semaphore, task::JoinSet};

    let (_dir, mut app, p, _) = app().await;
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let upstream = Router::new().route(
        "/sessions/{id}",
        get({
            let entered = entered.clone();
            let release = release.clone();
            move || {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.add_permits(1);
                    release.acquire().await.unwrap().forget();
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    Arc::make_mut(&mut app.config).brain_url = format!("http://{}", socket.local_addr().unwrap());
    app.brain = aex_server::brain::Brain::new(&app.config, "b".repeat(32)).unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
    let mut senders = JoinSet::new();
    for index in 0..clients {
        let principal = if index == 0 {
            p.clone()
        } else {
            let account = app.store.create_account(&app.config.limits).await.unwrap();
            let (_, token) = app
                .store
                .issue_key(&account, &app.config.limits)
                .await
                .unwrap();
            app.store.principal(&token).await.unwrap()
        };
        let id = format!("session-{index}");
        sqlx::query("INSERT INTO sessions(id,account,created) VALUES($1,$2,$3)")
            .bind(&id)
            .bind(&principal.account)
            .bind(aex_server::store::now())
            .execute(&app.store.0)
            .await
            .unwrap();
        let app = app.clone();
        senders.spawn(async move {
            aex_server::turns::send(
                &app,
                &principal,
                &id,
                &Default::default(),
                axum::body::Bytes::from_static(
                    br#"{"type":"user.message","text":"read","key":"stalled"}"#,
                ),
            )
            .await
        });
    }
    tokio::time::timeout(Duration::from_secs(5), entered.acquire_many(clients as u32))
        .await
        .expect("turns did not reach the controlled upstream reads")
        .unwrap()
        .forget();

    let (ready, account_progress) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), app.store.ready()),
        tokio::time::timeout(
            Duration::from_secs(5),
            app.store.issue_key(&p.account, &app.config.limits),
        ),
    );
    release.add_permits(clients);
    while let Some(result) = senders.join_next().await {
        assert_eq!(result.unwrap().err().unwrap().1.code, "ambiguous");
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM claims")
            .fetch_one(&app.store.0)
            .await
            .unwrap(),
        0,
        "failed status reads must not retain claims"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sessions WHERE active_key IS NOT NULL")
            .fetch_one(&app.store.0)
            .await
            .unwrap(),
        0
    );
    assert!(
        matches!(ready, Ok(true)),
        "stalled Brain reads exhausted the PostgreSQL pool"
    );
    assert!(
        matches!(account_progress, Ok(Ok(_))),
        "a stalled Brain read retained the account lock"
    );
}

#[tokio::test]
async fn turn_admission_stalled_summary_does_not_lock_the_account() {
    stalled_turn_admissions(1).await;
}

#[tokio::test]
async fn turn_admission_stalled_summaries_do_not_exhaust_the_pool() {
    stalled_turn_admissions(8).await;
}

#[tokio::test]
async fn turn_admission_completed_receipt_wins_over_failed_or_busy_summary() {
    use axum::{
        Json, Router,
        response::IntoResponse,
        routing::{get, post},
    };
    use http_body_util::BodyExt;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::sync::Semaphore;

    for unavailable in [true, false] {
        let (_dir, mut app, p, _) = app().await;
        sqlx::query("INSERT INTO sessions(id,account,created) VALUES('session',$1,$2)")
            .bind(&p.account)
            .bind(aex_server::store::now())
            .execute(&app.store.0)
            .await
            .unwrap();
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let dispatches = Arc::new(AtomicUsize::new(0));
        let upstream = Router::new()
            .route(
                "/sessions/session",
                get({
                    let entered = entered.clone();
                    let release = release.clone();
                    move || {
                        let first = reads.fetch_add(1, Ordering::SeqCst) == 0;
                        let entered = entered.clone();
                        let release = release.clone();
                        async move {
                            let mut value = summary("session");
                            if first {
                                entered.add_permits(1);
                                release.acquire().await.unwrap().forget();
                                if unavailable {
                                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                                }
                                value.status = "running".into();
                            }
                            Json(value).into_response()
                        }
                    }
                }),
            )
            .route(
                "/sessions/session/events",
                post({
                    let dispatches = dispatches.clone();
                    move |Json(input): Json<serde_json::Value>| {
                        dispatches.fetch_add(1, Ordering::SeqCst);
                        async move {
                            (StatusCode::ACCEPTED, Json(serde_json::json!({
                                "id":"accepted", "cursor":"cursor:accepted",
                                "time":"2026-10-20T00:00:00Z", "type":"user.message", "data":input,
                            })))
                        }
                    }
                }),
            );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        Arc::make_mut(&mut app.config).brain_url =
            format!("http://{}", socket.local_addr().unwrap());
        app.brain = aex_server::brain::Brain::new(&app.config, "b".repeat(32)).unwrap();
        let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
        let body = axum::body::Bytes::from_static(
            br#"{"type":"user.message","text":"read","key":"same"}"#,
        );
        let first = tokio::spawn({
            let app = app.clone();
            let p = p.clone();
            let body = body.clone();
            async move { aex_server::turns::send(&app, &p, "session", &Default::default(), body).await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.acquire())
            .await
            .expect("first caller did not reach the controlled status read")
            .unwrap()
            .forget();
        let second = tokio::time::timeout(
            Duration::from_secs(5),
            aex_server::turns::send(&app, &p, "session", &Default::default(), body),
        )
        .await;
        release.add_permits(1);
        let first = first.await.unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let second = second
            .expect("another admission could not pass the stalled status read")
            .unwrap();
        let first = first.expect("the authoritative receipt must win over the status read");
        assert_eq!(first.status(), StatusCode::ACCEPTED);
        assert_eq!(second.status(), StatusCode::ACCEPTED);
        assert_eq!(
            first.into_body().collect().await.unwrap().to_bytes(),
            second.into_body().collect().await.unwrap().to_bytes()
        );
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn turn_admission_concurrent_status_reads_still_dispatch_only_one_turn() {
    use axum::{Json, Router, routing::get};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::{sync::Semaphore, task::JoinSet};

    let (_dir, mut app, p, _) = app().await;
    sqlx::query("INSERT INTO sessions(id,account,created) VALUES('session',$1,$2)")
        .bind(&p.account)
        .bind(aex_server::store::now())
        .execute(&app.store.0)
        .await
        .unwrap();
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let dispatches = Arc::new(AtomicUsize::new(0));
    let upstream = Router::new()
        .route(
            "/sessions/session",
            get(|| async { Json(summary("session")) }),
        )
        .route(
            "/sessions/session/events",
            get(|| async { Json(aex_server::brain_contract::EventList::default()) }).post({
                let entered = entered.clone();
                let release = release.clone();
                let dispatches = dispatches.clone();
                move |Json(input): Json<serde_json::Value>| {
                    let entered = entered.clone();
                    let release = release.clone();
                    dispatches.fetch_add(1, Ordering::SeqCst);
                    async move {
                        entered.add_permits(1);
                        release.acquire().await.unwrap().forget();
                        (
                            StatusCode::ACCEPTED,
                            Json(serde_json::json!({
                                "id":"accepted", "cursor":"cursor:accepted",
                                "time":"2026-10-20T00:00:00Z", "type":"user.message", "data":input,
                            })),
                        )
                    }
                }
            }),
        );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    Arc::make_mut(&mut app.config).brain_url = format!("http://{}", socket.local_addr().unwrap());
    app.brain = aex_server::brain::Brain::new(&app.config, "b".repeat(32)).unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
    let mut senders = JoinSet::new();
    for index in 0..16 {
        let app = app.clone();
        let p = p.clone();
        senders.spawn(async move {
            let body = serde_json::json!({
                "type":"user.message", "text":"read", "key":format!("request-{index}"),
            });
            aex_server::turns::send(
                &app,
                &p,
                "session",
                &Default::default(),
                axum::body::Bytes::from(body.to_string()),
            )
            .await
        });
    }
    tokio::time::timeout(Duration::from_secs(5), entered.acquire())
        .await
        .expect("no turn reached dispatch")
        .unwrap()
        .forget();
    let rejected = tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..15 {
            let error = senders.join_next().await.unwrap().unwrap().unwrap_err();
            assert!(
                matches!(error.1.code.as_str(), "overloaded" | "ambiguous"),
                "unexpected admission failure: {error:?}"
            );
        }
    })
    .await;
    release.add_permits(16);
    let mut accepted = 0;
    while let Some(result) = senders.join_next().await {
        assert_eq!(result.unwrap().unwrap().status(), StatusCode::ACCEPTED);
        accepted += 1;
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    rejected.expect("competing admissions did not settle without another dispatch");
    assert_eq!(accepted, 1);
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM claims WHERE state='complete'")
            .fetch_one(&app.store.0)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn operation_claims_are_account_scoped_durable_and_never_resend_pending_work() {
    let (dir, app, p, _) = app().await;
    let a2 = execute(&app, Operation::CreateAccount).await.unwrap()["account"]
        .as_str()
        .unwrap()
        .to_string();
    let q = Principal {
        account: a2,
        key: p.key.clone(),
    };
    let Claim::New(first) = app
        .store
        .claim(&p, "create", "same", "request", &app.config.limits)
        .await
        .unwrap()
    else {
        panic!()
    };
    let Claim::New(second) = app
        .store
        .claim(&q, "create", "same", "request", &app.config.limits)
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_ne!(first, second);
    assert_eq!(
        app.store
            .claim(&p, "create", "same", "different", &app.config.limits)
            .await
            .err()
            .unwrap()
            .0,
        StatusCode::CONFLICT
    );
    let reopened = Store::open(&common::database(dir.path()).await)
        .await
        .unwrap();
    assert_eq!(
        reopened
            .claim(&p, "create", "same", "request", &app.config.limits)
            .await
            .err()
            .unwrap()
            .1
            .code,
        "ambiguous"
    );
    app.store
        .complete_create(&p, &first, &summary("ses_test"), 100)
        .await
        .unwrap();
    assert!(matches!(
        reopened
            .claim(&p, "create", "same", "request", &app.config.limits)
            .await
            .unwrap(),
        Claim::Complete(_)
    ));
    assert!(app.store.owned(&q, "ses_test", false).await.is_err());
}

#[tokio::test]
async fn concurrent_create_reservations_cannot_exceed_account_limit() {
    let (_dir, app, p, _) = app().await;
    let mut limits = app.config.limits.clone();
    limits.sessions_per_account = 1;
    let (first, second) = tokio::join!(
        app.store.claim(&p, "create", "a", "a", &limits),
        app.store.claim(&p, "create", "b", "b", &limits)
    );
    assert_ne!(first.is_ok(), second.is_ok());
}

#[tokio::test]
async fn keys_and_hosts_follow_revocation_and_suspension_after_restart() {
    let (dir, app, p, token) = app().await;
    sqlx::query("INSERT INTO executors(id,account,issuing_key,verifier,created) VALUES('host_test',$1,$2,$3,0)").bind(&p.account).bind(&p.key).bind(digest(b"host-secret")).execute(&app.store.0).await.unwrap();
    assert!(app.store.executor("host_test", "wrong").await.is_err());
    assert!(app.store.executor("host_test", "host-secret").await.is_ok());
    execute(&app, Operation::RevokeKey { key: p.key })
        .await
        .unwrap();
    let reopened = Store::open(&common::database(dir.path()).await)
        .await
        .unwrap();
    assert!(reopened.principal(&token).await.is_err());
    assert!(reopened.executor("host_test", "host-secret").await.is_err());
    let values: Vec<String> = sqlx::query_scalar("SELECT verifier FROM api_keys")
        .fetch_all(&reopened.0)
        .await
        .unwrap();
    assert_eq!(values, [digest(token.as_bytes())]);
}

#[tokio::test]
async fn every_session_route_denies_another_account_before_contacting_brain() {
    let (_dir, app, p, token) = app().await;
    let Claim::New(key) = app
        .store
        .claim(&p, "create", "x", "x", &app.config.limits)
        .await
        .unwrap()
    else {
        panic!()
    };
    app.store
        .complete_create(&p, &key, &summary("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), 10)
        .await
        .unwrap();
    let account = execute(&app, Operation::CreateAccount).await.unwrap()["account"]
        .as_str()
        .unwrap()
        .to_string();
    let other = execute(&app, Operation::IssueKey { account })
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    for (method, suffix) in [
        ("GET", ""),
        ("GET", "/events"),
        ("POST", "/events"),
        ("POST", "/resume"),
        ("POST", "/close"),
        ("DELETE", ""),
    ] {
        let response = aex_server::http::router(app.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!(
                        "/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa{suffix}"
                    ))
                    .header("authorization", format!("Bearer {other}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{method} {suffix}");
    }
    for path in [
        "/operate",
        "/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/executions/1/call",
        "/v1/sessions/%2E%2E/hosts",
    ] {
        let response = aex_server::http::router(app.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{path}");
    }
}

#[tokio::test]
async fn deleting_retains_ownership_and_denies_new_work_until_confirmed() {
    let (_dir, app, p, _) = app().await;
    let Claim::New(key) = app
        .store
        .claim(&p, "create", "x", "x", &app.config.limits)
        .await
        .unwrap()
    else {
        panic!()
    };
    app.store
        .complete_create(&p, &key, &summary("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), 10)
        .await
        .unwrap();
    app.store
        .mark_deleting("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .await
        .unwrap();
    assert!(
        app.store
            .owned(&p, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", false)
            .await
            .is_err()
    );
    assert!(
        app.store
            .owned(&p, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", true)
            .await
            .is_ok()
    );
    app.store
        .finish_delete("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .await
        .unwrap();
    assert!(
        !app.store
            .mark_deleting("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn overlapping_deletion_cannot_reopen_a_committed_tombstone() {
    async fn waiting_on(pool: &sqlx::PgPool, blocker: i32) -> i32 {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(pid) = sqlx::query_scalar(
                    "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
                )
                .bind(blocker)
                .fetch_optional(pool)
                .await
                .unwrap()
                {
                    return pid;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deletion did not reach the controlled database lock")
    }

    let (_dir, app, p, _) = app().await;
    let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    sqlx::query("INSERT INTO sessions(id,account,state,created) VALUES($1,$2,'deleting',$3)")
        .bind(id)
        .bind(&p.account)
        .bind(aex_server::store::now())
        .execute(&app.store.0)
        .await
        .unwrap();
    sqlx::query("INSERT INTO executors(id,account,issuing_key,verifier,session,created) VALUES('held-executor',$1,$2,'fixture',$3,$4)")
        .bind(&p.account)
        .bind(&p.key)
        .bind(id)
        .bind(aex_server::store::now())
        .execute(&app.store.0)
        .await
        .unwrap();
    let mut blocker = app.store.0.begin().await.unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM executors WHERE id='held-executor' FOR UPDATE")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();

    // Hold finalization after its terminal write but before its transaction commits.
    let store = app.store.clone();
    let finishing = tokio::spawn(async move { store.finish_delete(id).await });
    let finishing_pid = waiting_on(&app.store.0, blocker_pid).await;
    let store = app.store.clone();
    let deleting = tokio::spawn(async move { store.mark_deleting(id).await });
    waiting_on(&app.store.0, finishing_pid).await;
    blocker.commit().await.unwrap();

    finishing.await.unwrap().unwrap();
    assert!(
        !deleting.await.unwrap().unwrap(),
        "overlapping deletion reopened an already committed tombstone"
    );
    assert_eq!(app.store.session_state(id).await.unwrap(), "deleted");
}

#[tokio::test]
async fn stale_meter_and_disk_pressure_fail_admission_without_resetting_reservations() {
    let (_dir, app, p, _) = app().await;
    assert!(aex_server::admission::disk(&app).await.is_ok());
    sqlx::query("UPDATE storage_report SET received=0")
        .execute(&app.store.0)
        .await
        .unwrap();
    assert_eq!(
        aex_server::admission::disk(&app).await.err().unwrap().0,
        503
    );
    let Claim::New(key) = app
        .store
        .claim(&p, "create", "x", "x", &app.config.limits)
        .await
        .unwrap()
    else {
        panic!()
    };
    app.store
        .complete_create(&p, &key, &summary("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), 10)
        .await
        .unwrap();
    app.store
        .reserve_turn(
            &p,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "turn",
            &app.config.limits,
        )
        .await
        .unwrap();
    assert!(
        app.store
            .reserve_turn(
                &p,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "turn",
                &app.config.limits
            )
            .await
            .is_err()
    );
    assert!(
        app.store
            .reserve_turn(
                &p,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "different",
                &app.config.limits
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn operator_interface_requires_its_own_credential() {
    let (_dir, app, _, token) = app().await;
    for token in [token, "wrong".into()] {
        let response = aex_server::operator::router(app.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/operate")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(r#"{"action":"create_account"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
    }
}

#[test]
fn configuration_and_routes_fail_closed() {
    let mut config = config(std::path::Path::new("data"));
    assert!(config.validate().is_ok());
    config.operator_listen = "0.0.0.0:8082".parse().unwrap();
    assert!(config.validate().is_err());
    for path in [
        "/v1/sessions/x/../hosts",
        "/v1/sessions/x?admin=true",
        "//v1/sessions",
        "/v1/sessions/x/unknown",
    ] {
        assert!(aex_server::http::route(&Method::GET, path).is_err());
    }
}

#[tokio::test]
async fn hosted_policy_delegates_models_and_rejects_customer_code_endpoints_and_ambient_grants() {
    let (_dir, app, p, _) = app().await;
    let base = serde_json::json!({"harness":"pi","config":{"model":"openai/gpt-4.1-mini","tools":[]},"model_credential":{"api_key":"model-secret"}});
    for name in ["pi", "codex", "opencode"] {
        let mut value = base.clone();
        value["harness"] = serde_json::json!(name);
        assert!(
            aex_server::admission::create(&app, &p, &serde_json::from_value(value).unwrap())
                .await
                .is_ok()
        );
    }
    for field in [
        "command",
        "args",
        "implementation",
        "environment",
        "endpoint",
        "environments",
    ] {
        let mut value = base.clone();
        value["config"][field] = serde_json::json!("customer-selected");
        assert!(
            serde_json::from_value::<aex_server::brain_contract::CreateSession>(value).is_err()
        );
    }
    for model in ["deepseek/unknown", "customer-provider/model"] {
        let mut value = base.clone();
        value["config"]["model"] = serde_json::json!(model);
        assert!(
            aex_server::admission::create(&app, &p, &serde_json::from_value(value).unwrap())
                .await
                .is_err()
        );
    }
    for binding in [
        serde_json::json!({"alias":"x","provider":"unknown","operations":["read"],"parameters":{"endpoint":"http://169.254.169.254"}}),
        serde_json::json!({"alias":"x","executor":"another-account","runtime":[{"name":"read","description":"Read","input_schema":{}}]}),
    ] {
        let mut value = base.clone();
        value["config"]["bindings"] = serde_json::json!([binding]);
        assert!(
            aex_server::admission::create(&app, &p, &serde_json::from_value(value).unwrap())
                .await
                .is_err()
        );
    }
    let mut value = base.clone();
    value["config"]["tools"] = serde_json::json!(["ambient-tool"]);
    assert!(
        aex_server::admission::create(&app, &p, &serde_json::from_value(value).unwrap())
            .await
            .is_err()
    );
    let mut value = base;
    value["model_credential"] = serde_json::json!({"reference":"AEX_OPERATOR_TOKEN"});
    assert!(
        aex_server::admission::create(&app, &p, &serde_json::from_value(value).unwrap())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_storage_scan_cannot_release_an_active_or_newer_turn_reservation() {
    let (_dir, app, p, _) = app().await;
    let Claim::New(key) = app
        .store
        .claim(&p, "create", "x", "x", &app.config.limits)
        .await
        .unwrap()
    else {
        panic!()
    };
    app.store
        .complete_create(&p, &key, &summary("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"), 10)
        .await
        .unwrap();
    app.store
        .reserve_turn(
            &p,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "turn",
            &app.config.limits,
        )
        .await
        .unwrap();
    let reserved: i64 = sqlx::query_scalar(
        "SELECT retained_bytes FROM sessions WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    execute(
        &app,
        Operation::ReportUsage {
            observed_at: aex_server::store::now(),
            sessions: std::collections::BTreeMap::from([(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                0,
            )]),
        },
    )
    .await
    .unwrap();
    let after: i64 = sqlx::query_scalar(
        "SELECT retained_bytes FROM sessions WHERE id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
    )
    .fetch_one(&app.store.0)
    .await
    .unwrap();
    assert_eq!(after, reserved);
    assert!(after >= app.config.limits.turn_reserve_bytes as i64);
}
