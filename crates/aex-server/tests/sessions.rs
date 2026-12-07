mod common;

use aex_server::{
    App,
    brain_contract::{Session, SessionConfig},
    config::Config,
    identity::Principal,
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::Path,
    http::{HeaderMap, Request, StatusCode},
    response::IntoResponse,
    routing::get,
};
use serde_json::Value;
use std::sync::{Arc, atomic::Ordering};
use tokio::{sync::Mutex, task::JoinHandle};
use tower::ServiceExt;

struct Fixture {
    _directory: tempfile::TempDir,
    app: App,
    principal: Principal,
    token: String,
    calls: Arc<Mutex<Vec<(String, String)>>>,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new(missing: Option<&'static str>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut config: Config =
            serde_json::from_str(include_str!("../../../examples/config.json")).unwrap();
        config.data_dir = directory.path().into();
        config.limits.minimum_free_disk_bytes = 1;
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.brain_url = format!("http://{}", socket.local_addr().unwrap());
        let app = App::open(
            config,
            "b".repeat(32),
            "o".repeat(32),
            common::database(directory.path()).await,
            "s".repeat(32),
        )
        .await
        .unwrap();
        let account = app.store.create_account(&app.config.limits).await.unwrap();
        let (key, token) = app
            .store
            .issue_key(&account, &app.config.limits)
            .await
            .unwrap();
        app.accepting.store(true, Ordering::SeqCst);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let upstream = Router::new().route(
            "/sessions/{id}",
            get(move |Path(id): Path<String>, headers: HeaderMap| {
                let recorded = recorded.clone();
                async move {
                    recorded.lock().await.push((
                        headers["x-aex-tenant"].to_str().unwrap().to_string(),
                        id.clone(),
                    ));
                    if missing == Some(id.as_str()) {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    Json(Session {
                        id,
                        harness: "pi".into(),
                        status: "idle".into(),
                        config: SessionConfig {
                            model: "openai/gpt-4.1-mini".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                    .into_response()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });
        Self {
            _directory: directory,
            app,
            principal: Principal { account, key },
            token,
            calls,
            server,
        }
    }

    async fn insert(&self, id: &str, account: &str, state: &str, runtime: &str, created: i64) {
        sqlx::query(
            "INSERT INTO sessions(id,account,state,runtime,created) VALUES($1,$2,$3,$4,$5)",
        )
        .bind(id)
        .bind(account)
        .bind(state)
        .bind(runtime)
        .bind(created)
        .execute(&self.app.store.0)
        .await
        .unwrap();
    }

    async fn request(&self, query: &str) -> (StatusCode, Value) {
        let response = aex_server::http::router(self.app.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/sessions?{query}"))
                    .header("authorization", format!("Bearer {}", self.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn page(&self, after: &str, limit: Option<u32>) -> Vec<String> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("after", after);
        if let Some(limit) = limit {
            query.append_pair("limit", &limit.to_string());
        }
        let (status, body) = self.request(&query.finish()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session["id"].as_str().unwrap().to_string())
            .collect()
    }
}

#[tokio::test]
async fn session_list_preserves_account_filters_and_bytewise_cursor_order() {
    let fixture = Fixture::new(None).await;
    let account = &fixture.principal.account;
    let mut ids = [
        "",
        "z",
        "a_",
        "a0",
        "a-",
        "a",
        "Z",
        "\u{e9}",
        "e\u{301}",
        "\u{1f600}",
    ];
    for (created, id) in ids.iter().enumerate() {
        fixture
            .insert(id, account, "owned", "brain", created as i64)
            .await;
    }
    let other = fixture
        .app
        .store
        .create_account(&fixture.app.config.limits)
        .await
        .unwrap();
    fixture.insert("b", &other, "owned", "brain", 0).await;
    fixture.insert("c", account, "deleting", "brain", 0).await;
    fixture.insert("d", account, "deleted", "brain", 0).await;
    fixture.insert("f", account, "owned", "retained", 0).await;
    ids.sort();

    for after in [
        "",
        "a",
        "a.",
        "b",
        "z",
        "\u{e9}",
        "\u{10ffff}",
        "' OR 1=1 --",
        "\0",
        "a\0ignored",
        "a-\0z",
    ] {
        for limit in [1, 3] {
            let expected: Vec<_> = ids
                .iter()
                .copied()
                .filter(|id| *id > after)
                .take(limit as usize)
                .collect();
            assert_eq!(
                fixture.page(after, Some(limit)).await,
                expected,
                "after={after:?}"
            );
        }
    }
    let mut after = String::new();
    let mut walked = Vec::new();
    for _ in 0..=ids.len() {
        let page = fixture.page(&after, Some(3)).await;
        if page.is_empty() {
            break;
        }
        after = page.last().unwrap().clone();
        walked.extend(page);
    }
    assert_eq!(walked, ids[1..]);
    for (tenant, id) in fixture.calls.lock().await.iter() {
        assert_eq!(tenant, account);
        assert!(!id.is_empty() && ids.contains(&id.as_str()), "{id}");
    }
}

#[tokio::test]
async fn session_list_bounds_default_maximum_and_final_pages() {
    let fixture = Fixture::new(None).await;
    sqlx::query("INSERT INTO sessions(id,account,created) SELECT 's-' || lpad(i::text,5,'0'),$1,1005-i FROM generate_series(1,1005) i")
        .bind(&fixture.principal.account)
        .execute(&fixture.app.store.0)
        .await
        .unwrap();
    let default = fixture.page("", None).await;
    assert_eq!(default.len(), 100);
    assert_eq!(default.first().unwrap(), "s-00001");
    assert_eq!(default.last().unwrap(), "s-00100");
    let maximum = fixture.page("", Some(1000)).await;
    assert_eq!(maximum.len(), 1000);
    assert_eq!(maximum.last().unwrap(), "s-01000");
    assert_eq!(
        fixture.page("s-01000", Some(1000)).await,
        ["s-01001", "s-01002", "s-01003", "s-01004", "s-01005"]
    );
    assert!(fixture.page("s-01005", Some(1)).await.is_empty());
    assert_eq!(fixture.calls.lock().await.len(), 1105);
    assert_eq!(
        fixture
            .app
            .store
            .session_ids(&fixture.principal.account, "s-01000", 2)
            .await
            .unwrap(),
        ["s-01001", "s-01002"]
    );
}

#[tokio::test]
async fn session_list_cursor_survives_deletion_and_observes_new_rows_between_pages() {
    let fixture = Fixture::new(None).await;
    for id in ["a", "b", "c", "d"] {
        fixture
            .insert(id, &fixture.principal.account, "owned", "brain", 0)
            .await;
    }
    assert_eq!(fixture.page("", Some(2)).await, ["a", "b"]);
    fixture.app.store.mark_deleting("b").await.unwrap();
    fixture.app.store.finish_delete("b").await.unwrap();
    fixture.app.store.mark_deleting("c").await.unwrap();
    for id in ["ab", "bb"] {
        fixture
            .insert(id, &fixture.principal.account, "owned", "brain", 0)
            .await;
    }
    assert_eq!(fixture.page("b", Some(2)).await, ["bb", "d"]);
    assert!(fixture.page("d", Some(2)).await.is_empty());
}

#[tokio::test]
async fn session_list_rejects_bad_limits_and_does_not_hide_summary_or_store_failures() {
    let fixture = Fixture::new(Some("b")).await;
    for id in ["a", "b", "c"] {
        fixture
            .insert(id, &fixture.principal.account, "owned", "brain", 0)
            .await;
    }
    for limit in [
        "",
        "0",
        "1001",
        "-1",
        "invalid",
        "1.5",
        "4294967296",
        "18446744073709551616",
    ] {
        let (status, body) = fixture.request(&format!("limit={limit}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["code"], "invalid_request");
        assert_eq!(body["error"]["message"], "invalid list limit");
    }
    assert!(fixture.calls.lock().await.is_empty());
    let (status, body) = fixture.request("limit=3").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["code"], "ambiguous");
    let expected = vec![
        (fixture.principal.account.clone(), "a".to_string()),
        (fixture.principal.account.clone(), "b".to_string()),
    ];
    assert_eq!(*fixture.calls.lock().await, expected);

    fixture.app.store.0.close().await;
    let error = aex_server::sessions::list(&fixture.app, &fixture.principal, Some("limit=1"))
        .await
        .unwrap_err();
    assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error.1.code, "internal");
    assert_eq!(*fixture.calls.lock().await, expected);
}
