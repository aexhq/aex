mod common;

use aex_server::{
    App,
    attachments::{
        self, Attachment,
        storage::{ObjectStream, Storage},
    },
    error::{Error, Result},
};
use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Method, Request, StatusCode},
    response::Response,
};
use futures_util::future::BoxFuture;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tower::ServiceExt;

#[derive(Default)]
struct Objects {
    bytes: Mutex<HashMap<String, Bytes>>,
    uncertain_put: AtomicBool,
    fail_delete: AtomicBool,
    stall_get: AtomicBool,
    stall_body: AtomicBool,
    pause_put: AtomicBool,
    written: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl Storage for Objects {
    fn put_new<'a>(&'a self, key: &'a str, _: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            {
                let mut objects = self.bytes.lock().unwrap();
                if objects.contains_key(key) {
                    return Err(Error::conflict("object exists"));
                }
                objects.insert(key.into(), bytes);
            }
            self.written.notify_one();
            if self.pause_put.load(Ordering::SeqCst) {
                self.resume.notified().await;
            }
            if self.uncertain_put.load(Ordering::SeqCst) {
                return Err(Error::ambiguous());
            }
            Ok(())
        })
    }
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<ObjectStream>> {
        Box::pin(async move {
            if self.stall_get.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if self.stall_body.load(Ordering::SeqCst) {
                return Ok(Box::pin(futures_util::stream::pending()) as ObjectStream);
            }
            let bytes = self
                .bytes
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .ok_or_else(Error::missing)?;
            let stream: ObjectStream = Box::pin(futures_util::stream::once(async { Ok(bytes) }));
            Ok(stream)
        })
    }
    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.fail_delete.load(Ordering::SeqCst) {
                return Err(Error::ambiguous());
            }
            self.bytes.lock().unwrap().remove(key);
            Ok(())
        })
    }
}

async fn fixture(path: &std::path::Path) -> (App, Arc<Objects>, String, String, String) {
    let mut config: aex_server::config::Config =
        serde_json::from_str(include_str!("../../../examples/config.json")).unwrap();
    config.data_dir = path.into();
    let mut app = App::open(
        config.clone(),
        "b".repeat(32),
        "o".repeat(32),
        common::database(path).await,
        "s".repeat(32),
    )
    .await
    .unwrap();
    config.attachments = Some(attachments::Config {
        upload_origins: ["https://desktop.example".into()].into(),
        public_origin: "https://media.example.com".into(),
        bucket: "test".into(),
        region: "us-east-1".into(),
        endpoint: None,
        max_bytes: 1024,
        count_per_account: 2,
        bytes_per_account: 2048,
        ttl_secs: 60,
        transfer_timeout_secs: 5,
    });
    config.validate().unwrap();
    app.config = Arc::new(config);
    let objects = Arc::new(Objects::default());
    app.attachment_storage = Some(objects.clone());
    app.accepting.store(true, Ordering::SeqCst);
    let account = app.store.create_account(&app.config.limits).await.unwrap();
    let (_, token) = app
        .store
        .issue_key(&account, &app.config.limits)
        .await
        .unwrap();
    let second = app.store.create_account(&app.config.limits).await.unwrap();
    let (_, other) = app
        .store
        .issue_key(&second, &app.config.limits)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO sessions(id,account,created) VALUES('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',$1,$2)",
    )
    .bind(&account)
    .bind(aex_server::store::now())
    .execute(&app.store.0)
    .await
    .unwrap();
    (app, objects, account, token, other)
}

async fn call(
    app: &App,
    method: Method,
    path: &str,
    token: Option<&str>,
    key: &str,
    bytes: &'static [u8],
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("idempotency-key", key)
        .header("content-type", "application/pdf");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    aex_server::http::router(app.clone())
        .oneshot(request.body(Body::from(bytes)).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn scoped_uploads_reserve_capacity_and_only_publish_verified_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let (app, objects, _, token, other) = fixture(dir.path()).await;
    let input = br#"{"content_type":"application/pdf","bytes":12}"#;
    let created = call(
        &app,
        Method::POST,
        "/v1/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/attachment-grants",
        Some(&token),
        "grant",
        input,
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let grant: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), 4096).await.unwrap()).unwrap();
    let id = grant["id"].as_str().unwrap();
    let scoped = grant["token"].as_str().unwrap();
    assert!(grant.get("media").is_none());
    let path = format!("/v1/attachments/{id}/upload");
    let metadata = format!("/v1/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/attachments/{id}");
    assert_eq!(
        call(&app, Method::GET, &metadata, Some(&token), "", b"")
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&app, Method::GET, &metadata, Some(scoped), "", b"")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, Method::GET, &metadata, Some(&other), "", b"")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let changed = br#"{"content_type":"application/pdf","bytes":13}"#;
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/v1/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/attachment-grants",
            Some(&token),
            "grant",
            changed
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&app, Method::PUT, &path, Some(&token), "", b"%PDF-1.7\nabc")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, Method::PUT, &path, Some(scoped), "", b"invalid-data")
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, Method::PUT, &path, Some(scoped), "", b"%PDF-1.7\nabc")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, Method::PUT, &path, Some(scoped), "", b"%PDF-1.7\nabc")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, Method::PUT, &path, Some(scoped), "", b"%PDF-1.7\nxyz")
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let ready = call(&app, Method::GET, &metadata, Some(&token), "", b"").await;
    assert_eq!(ready.status(), StatusCode::OK);
    let ready: Attachment =
        serde_json::from_slice(&to_bytes(ready.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(ready.id, id);
    assert_eq!(objects.bytes.lock().unwrap().len(), 1);
    assert_eq!(
        call(&app, Method::DELETE, &metadata, Some(&token), "", b"")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, Method::PUT, &path, Some(scoped), "", b"%PDF-1.7\nabc")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
    assert!(objects.bytes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn upload_grants_expire_and_cors_does_not_grant_account_access() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _, _, token, _) = fixture(dir.path()).await;
    let reply = call(
        &app,
        Method::POST,
        "/v1/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/attachment-grants",
        Some(&token),
        "grant",
        br#"{"content_type":"application/pdf","bytes":12}"#,
    )
    .await;
    let grant: serde_json::Value =
        serde_json::from_slice(&to_bytes(reply.into_body(), 4096).await.unwrap()).unwrap();
    let path = format!("/v1/attachments/{}/upload", grant["id"].as_str().unwrap());
    for (origin, expected) in [
        ("https://desktop.example", StatusCode::NO_CONTENT),
        ("https://evil.example", StatusCode::UNAUTHORIZED),
    ] {
        let response = aex_server::http::router(app.clone())
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .header("access-control-request-method", "PUT")
                    .uri(&path)
                    .header("origin", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::NO_CONTENT {
            assert_eq!(response.headers()["access-control-allow-origin"], origin);
        }
    }
    sqlx::query("UPDATE attachment_upload_grants SET expires_at=$1")
        .bind(aex_server::store::now())
        .execute(&app.store.0)
        .await
        .unwrap();
    assert_eq!(
        call(
            &app,
            Method::PUT,
            &path,
            grant["token"].as_str(),
            "",
            b"%PDF-1.7\nabc"
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
}

async fn attachment(response: Response) -> Attachment {
    assert!(response.status().is_success());
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

fn read_path(attachment: &Attachment) -> String {
    let url = url::Url::parse(match &attachment.media {
        attachments::AttachmentMedia::Image(media) => &media.url,
        attachments::AttachmentMedia::File(media) => &media.url,
    })
    .unwrap();
    format!("{}?{}", url.path(), url.query().unwrap())
}

const UPLOAD: &str = "/v1/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/attachments";
const PDF: &[u8] = b"%PDF-1.7\nfixture";

struct SelectiveDelete {
    inner: Arc<Objects>,
    failing_keys: HashSet<String>,
    fail: AtomicBool,
    stall: bool,
    attempts: Mutex<Vec<String>>,
}

impl Storage for SelectiveDelete {
    fn put_new<'a>(
        &'a self,
        key: &'a str,
        kind: &'a str,
        bytes: Bytes,
    ) -> BoxFuture<'a, Result<()>> {
        self.inner.put_new(key, kind, bytes)
    }
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<ObjectStream>> {
        self.inner.get(key)
    }
    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.attempts.lock().unwrap().push(key.into());
            if self.failing_keys.contains(key) && self.fail.load(Ordering::SeqCst) {
                if self.stall {
                    std::future::pending::<()>().await;
                }
                return Err(Error::ambiguous());
            }
            self.inner.delete(key).await
        })
    }
}

#[tokio::test]
async fn cleanup_isolates_failed_objects_and_resumes_after_a_stalled_object() {
    for stall in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, objects, _, token, _) = fixture(directory.path()).await;
        Arc::make_mut(&mut app.config).limits.usage_max_age_secs = 2;
        for key in ["one", "two"] {
            attachment(call(&app, Method::POST, UPLOAD, Some(&token), key, PDF).await).await;
        }
        app.store
            .mark_deleting("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .await
            .unwrap();
        let ordered: Vec<String> =
            sqlx::query_scalar("SELECT object_key FROM attachments ORDER BY expires_at,id")
                .fetch_all(&app.store.0)
                .await
                .unwrap();
        let storage = Arc::new(SelectiveDelete {
            inner: objects.clone(),
            failing_keys: [ordered[0].clone()].into(),
            fail: AtomicBool::new(true),
            stall,
            attempts: Mutex::new(Vec::new()),
        });
        app.attachment_storage = Some(storage.clone());
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            attachments::maintain(&app),
        )
        .await
        .expect("cleanup exceeded its maintenance budget")
        .unwrap();
        assert_eq!(first.failed, 1);
        if stall {
            assert_eq!(first.deleted, 0);
            let next = attachments::maintain(&app).await.unwrap();
            assert_eq!((next.deleted, next.failed), (1, 0));
        } else {
            assert_eq!(first.deleted, 1);
        }
        assert_eq!(*storage.attempts.lock().unwrap(), ordered);
        assert_eq!(objects.bytes.lock().unwrap().len(), 1);
        assert!(objects.bytes.lock().unwrap().contains_key(&ordered[0]));
        storage.fail.store(false, Ordering::SeqCst);
        let recovered = attachments::maintain(&app).await.unwrap();
        assert_eq!((recovered.deleted, recovered.failed), (1, 0));
        assert!(objects.bytes.lock().unwrap().is_empty());
        app.store.0.close().await;
    }
}

#[tokio::test]
async fn repeated_cleanup_timeouts_do_not_exhaust_the_connection_pool() {
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let (mut app, objects, account, token, _) = fixture(directory.path()).await;
    Arc::make_mut(&mut app.config).limits.usage_max_age_secs = 2;
    attachment(call(&app, Method::POST, UPLOAD, Some(&token), "locked", PDF).await).await;
    app.store
        .mark_deleting("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .await
        .unwrap();
    let mut held = app.store.0.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(&account)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    let mut completed_passes = 0;
    for _ in 0..8 {
        let result =
            tokio::time::timeout(Duration::from_secs(2), attachments::maintain(&app)).await;
        if let Ok(Ok(cleanup)) = result {
            if cleanup.deleted != 0 || cleanup.failed != 1 {
                break;
            }
            completed_passes += 1;
        } else {
            break;
        }
    }
    let capacity = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&app.store.0),
    )
    .await;
    held.rollback().await.unwrap();
    let recovered = attachments::maintain(&app).await.unwrap();
    app.store.0.close().await;
    assert_eq!(
        completed_passes, 8,
        "timed-out cleanup stranded connections before completing later passes"
    );
    assert!(
        matches!(capacity, Ok(Ok(1))),
        "failed cleanup exhausted the pool: {capacity:?}"
    );
    assert_eq!((recovered.deleted, recovered.failed), (1, 0));
    assert!(objects.bytes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_cleanup_batches_do_not_starve_later_objects() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, objects, _, token, _) = fixture(directory.path()).await;
    Arc::make_mut(&mut app.config)
        .attachments
        .as_mut()
        .unwrap()
        .count_per_account = 128;
    for index in 0..101 {
        attachment(
            call(
                &app,
                Method::POST,
                UPLOAD,
                Some(&token),
                &format!("file-{index}"),
                PDF,
            )
            .await,
        )
        .await;
    }
    app.store
        .mark_deleting("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .await
        .unwrap();
    let ordered: Vec<String> =
        sqlx::query_scalar("SELECT object_key FROM attachments ORDER BY expires_at,id")
            .fetch_all(&app.store.0)
            .await
            .unwrap();
    let storage = Arc::new(SelectiveDelete {
        inner: objects.clone(),
        failing_keys: ordered[..100].iter().cloned().collect(),
        fail: AtomicBool::new(true),
        stall: false,
        attempts: Mutex::new(Vec::new()),
    });
    app.attachment_storage = Some(storage.clone());
    let first = attachments::maintain(&app).await.unwrap();
    assert_eq!((first.deleted, first.failed), (0, 100));
    let next = attachments::maintain(&app).await.unwrap();
    assert_eq!((next.deleted, next.failed), (1, 0));
    assert!(!objects.bytes.lock().unwrap().contains_key(&ordered[100]));
    assert_eq!(storage.attempts.lock().unwrap().len(), 101);
    storage.fail.store(false, Ordering::SeqCst);
    let recovered = attachments::maintain(&app).await.unwrap();
    assert_eq!((recovered.deleted, recovered.failed), (100, 0));
    assert!(objects.bytes.lock().unwrap().is_empty());
    app.store.0.close().await;
}

#[tokio::test]
async fn an_active_upload_does_not_block_independent_cleanup_or_lose_its_publication() {
    let directory = tempfile::tempdir().unwrap();
    let (app, objects, _, token, _) = fixture(directory.path()).await;
    let first =
        attachment(call(&app, Method::POST, UPLOAD, Some(&token), "first", PDF).await).await;
    objects.written.notified().await;
    let principal = app.store.principal(&token).await.unwrap();
    attachments::revoke(
        &app,
        &principal,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &first.id,
    )
    .await
    .unwrap();
    objects.pause_put.store(true, Ordering::SeqCst);
    let upload = tokio::spawn({
        let app = app.clone();
        let token = token.clone();
        async move { call(&app, Method::POST, UPLOAD, Some(&token), "second", PDF).await }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        objects.written.notified(),
    )
    .await
    .unwrap();
    let cleanup = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        attachments::maintain(&app),
    )
    .await;
    let active = !upload.is_finished();
    let first_remained = objects
        .bytes
        .lock()
        .unwrap()
        .contains_key(&format!("attachments/{}", first.id));
    objects.resume.notify_one();
    let second = attachment(upload.await.unwrap()).await;
    let cleanup = cleanup
        .expect("an unrelated upload blocked maintenance")
        .unwrap();
    assert_eq!((cleanup.deleted, cleanup.failed), (1, 0));
    assert!(active);
    assert!(!first_remained);
    assert!(
        objects
            .bytes
            .lock()
            .unwrap()
            .contains_key(&format!("attachments/{}", second.id))
    );
    assert_eq!(
        call(&app, Method::GET, &read_path(&second), None, "", b"")
            .await
            .status(),
        StatusCode::OK
    );
    app.store.0.close().await;
}

#[tokio::test]
async fn cleanup_protects_a_revoked_inflight_grant_but_not_unrelated_objects() {
    let directory = tempfile::tempdir().unwrap();
    let (app, objects, _, token, _) = fixture(directory.path()).await;
    let first =
        attachment(call(&app, Method::POST, UPLOAD, Some(&token), "first", PDF).await).await;
    objects.written.notified().await;
    let principal = app.store.principal(&token).await.unwrap();
    attachments::revoke(
        &app,
        &principal,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &first.id,
    )
    .await
    .unwrap();
    let grant = call(
        &app,
        Method::POST,
        "/v1/sessions/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/attachment-grants",
        Some(&token),
        "grant",
        br#"{"content_type":"application/pdf","bytes":12}"#,
    )
    .await;
    assert_eq!(grant.status(), StatusCode::CREATED);
    let grant: serde_json::Value =
        serde_json::from_slice(&to_bytes(grant.into_body(), 4096).await.unwrap()).unwrap();
    let id = grant["id"].as_str().unwrap();
    objects.pause_put.store(true, Ordering::SeqCst);
    let upload = tokio::spawn({
        let app = app.clone();
        let token = grant["token"].as_str().unwrap().to_owned();
        let path = format!("/v1/attachments/{id}/upload");
        async move { call(&app, Method::PUT, &path, Some(&token), "", b"%PDF-1.7\nabc").await }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        objects.written.notified(),
    )
    .await
    .unwrap();
    attachments::revoke(&app, &principal, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", id)
        .await
        .unwrap();
    let cleanup = attachments::maintain(&app).await.unwrap();
    let protected = objects
        .bytes
        .lock()
        .unwrap()
        .contains_key(&format!("attachments/{id}"));
    objects.resume.notify_one();
    let uploaded = upload.await.unwrap();
    assert_eq!((cleanup.deleted, cleanup.failed), (1, 0));
    assert!(
        protected,
        "cleanup removed an object while its upload was active"
    );
    assert_eq!(uploaded.status(), StatusCode::CONFLICT);
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
    assert!(objects.bytes.lock().unwrap().is_empty());
    app.store.0.close().await;
}

#[tokio::test]
async fn prepaid_attachments_enforce_total_cost_and_download_allowance_then_release_unused_credit()
{
    use aex_server::billing::{self, BillingSettings};
    let directory = tempfile::tempdir().unwrap();
    let (mut app, objects, account, token, _) = fixture(directory.path()).await;
    let billing =
        serde_json::from_value(serde_json::json!({"pricebook":{"id":"media-test","rates":{
        "turn_ms":{"micro_usd":1,"units":1},"sandbox_ms":{"micro_usd":1,"units":1},
        "attachment_byte_secs":{"micro_usd":1,"units":1},"egress_bytes":{"micro_usd":1,"units":1}}},
        "max_turn_secs":60,"payments":null}))
        .unwrap();
    billing::initialize(&app.store, &billing).await.unwrap();
    Arc::make_mut(&mut app.config).billing = Some(billing);
    billing::settings(
        &app,
        &account,
        BillingSettings {
            pricebook: "media-test".into(),
            spend_limit_micro_usd: 10000,
        },
    )
    .await
    .unwrap();
    billing::adjust(&app.store, &account, "grant", 10000, "test credit")
        .await
        .unwrap();
    let upload = |ceiling: &str, key: &str| {
        Request::builder()
            .method("POST")
            .uri(UPLOAD)
            .header("authorization", format!("Bearer {token}"))
            .header("idempotency-key", key)
            .header("content-type", "application/pdf")
            .header("x-aex-max-cost-micro-usd", ceiling)
            .header("x-aex-download-budget-bytes", PDF.len().to_string())
            .body(Body::from(PDF))
            .unwrap()
    };
    let denied = aex_server::http::router(app.clone())
        .oneshot(upload("1", "too-small"))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::PAYMENT_REQUIRED);
    assert!(objects.bytes.lock().unwrap().is_empty());
    let file = attachment(
        aex_server::http::router(app.clone())
            .oneshot(upload("10000", "file"))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .reserved_micro_usd
            >= (PDF.len() * 60) as i64
    );
    let path = read_path(&file);
    let response = call(&app, Method::HEAD, &path, None, "", b"").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        10000
    );
    let response = call(&app, Method::GET, &path, None, "", b"").await;
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), PDF);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .balance_micro_usd,
        10000 - PDF.len() as i64
    );
    assert_eq!(
        call(&app, Method::GET, &path, None, "", b"").await.status(),
        StatusCode::PAYMENT_REQUIRED
    );
    let principal = app.store.principal(&token).await.unwrap();
    attachments::revoke(
        &app,
        &principal,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &file.id,
    )
    .await
    .unwrap();
    objects.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(attachments::maintain(&app).await.unwrap().failed, 1);
    assert!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .reserved_micro_usd
            > 0
    );
    objects.fail_delete.store(false, Ordering::SeqCst);
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
    assert_eq!(
        billing::wallet(&app, &account)
            .await
            .unwrap()
            .reserved_micro_usd,
        0
    );
    assert!(objects.bytes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stalled_or_truncated_downloads_fail_and_release_transfer_admission() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, objects, account, token, _) = fixture(directory.path()).await;
    Arc::make_mut(&mut app.config)
        .attachments
        .as_mut()
        .unwrap()
        .transfer_timeout_secs = 1;
    let file = attachment(call(&app, Method::POST, UPLOAD, Some(&token), "file", PDF).await).await;
    let path = read_path(&file);
    let account_requests = app.account_requests.lock().await[&account].clone();
    objects.stall_get.store(true, Ordering::SeqCst);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        call(&app, Method::GET, &path, None, "", b""),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    objects.stall_get.store(false, Ordering::SeqCst);
    objects.stall_body.store(true, Ordering::SeqCst);
    let response = call(&app, Method::GET, &path, None, "", b"").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            to_bytes(response.into_body(), 1024)
        )
        .await
        .unwrap()
        .is_err()
    );
    objects.stall_body.store(false, Ordering::SeqCst);
    for bytes in [
        Bytes::from_static(b"short"),
        Bytes::from(vec![0; PDF.len() + 1]),
    ] {
        objects
            .bytes
            .lock()
            .unwrap()
            .insert(format!("attachments/{}", file.id), bytes);
        let response = call(&app, Method::GET, &path, None, "", b"").await;
        assert!(to_bytes(response.into_body(), 1024).await.is_err());
    }
    assert_eq!(app.requests.available_permits(), app.config.limits.requests);
    assert_eq!(
        account_requests.available_permits(),
        app.config.limits.requests_per_account
    );
}

#[tokio::test]
async fn ordinary_requests_leave_download_capacity_and_dropped_streams_release_it() {
    let directory = tempfile::tempdir().unwrap();
    let (app, _, account, token, _) = fixture(directory.path()).await;
    let file = attachment(call(&app, Method::POST, UPLOAD, Some(&token), "file", PDF).await).await;
    let account_requests = app.account_requests.lock().await[&account].clone();
    let global: Vec<_> = (0..app.config.limits.requests - 1)
        .map(|_| aex_server::admission::request(app.requests.clone(), true).unwrap())
        .collect();
    let account: Vec<_> = (0..app.config.limits.requests_per_account - 1)
        .map(|_| aex_server::admission::request(account_requests.clone(), true).unwrap())
        .collect();
    assert!(aex_server::admission::request(app.requests.clone(), true).is_err());
    assert!(aex_server::admission::request(account_requests.clone(), true).is_err());
    let response = call(&app, Method::GET, &read_path(&file), None, "", b"").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.requests.available_permits(), 0);
    drop(response);
    assert_eq!(app.requests.available_permits(), 1);
    assert_eq!(account_requests.available_permits(), 1);
    drop((global, account));
}

#[tokio::test]
async fn session_deletion_during_upload_prevents_publication_and_maintenance_defers_active_uploads()
{
    let directory = tempfile::tempdir().unwrap();
    let (app, objects, _, token, _) = fixture(directory.path()).await;
    objects.pause_put.store(true, Ordering::SeqCst);
    let running = tokio::spawn({
        let app = app.clone();
        async move { call(&app, Method::POST, UPLOAD, Some(&token), "race", PDF).await }
    });
    objects.written.notified().await;
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 0);
    app.store
        .mark_deleting("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .await
        .unwrap();
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 0);
    assert_eq!(objects.bytes.lock().unwrap().len(), 1);
    objects.resume.notify_one();
    assert_eq!(running.await.unwrap().status(), StatusCode::CONFLICT);
    let state: String = sqlx::query_scalar("SELECT state FROM attachments")
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    assert_eq!(state, "deleting");
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
}

struct DiskObject(std::path::PathBuf);

impl Storage for DiskObject {
    fn put_new<'a>(&'a self, key: &'a str, _: &'a str, bytes: Bytes) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let path = self.0.join(key);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)
                .unwrap();
            std::io::Write::write_all(&mut file, &bytes).unwrap();
            file.sync_all().unwrap();
            std::fs::write(self.0.join("written"), key).unwrap();
            futures_util::future::pending().await
        })
    }
    fn get<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<ObjectStream>> {
        Box::pin(async { panic!("a pending object must not be read") })
    }
    fn delete<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            std::fs::remove_file(self.0.join(key)).unwrap();
            Ok(())
        })
    }
}

#[tokio::test]
async fn process_death_after_object_write_preserves_pending_reservation() {
    if let Ok(directory) = std::env::var("AEX_ATTACHMENT_CRASH_DIRECTORY") {
        let path = std::path::Path::new(&directory);
        let (mut app, _, _, token, _) = fixture(path).await;
        app.attachment_storage = Some(Arc::new(DiskObject(path.into())));
        call(
            &app,
            Method::POST,
            UPLOAD,
            Some(&token),
            "process-crash",
            PDF,
        )
        .await;
        panic!("parent must kill this process before publication");
    }
    let directory = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "process_death_after_object_write_preserves_pending_reservation",
        ])
        .env("AEX_ATTACHMENT_CRASH_DIRECTORY", directory.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !directory.path().join("written").exists() {
        if tokio::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not reach the object-write boundary");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let key = std::fs::read_to_string(directory.path().join("written")).unwrap();
    assert_eq!(std::fs::read(directory.path().join(&key)).unwrap(), PDF);
    let mut config: aex_server::config::Config =
        serde_json::from_str(include_str!("../../../examples/config.json")).unwrap();
    config.data_dir = directory.path().into();
    let mut app = App::open(
        config.clone(),
        "b".repeat(32),
        "o".repeat(32),
        common::database(directory.path()).await,
        "s".repeat(32),
    )
    .await
    .unwrap();
    let state: (String, i64) =
        sqlx::query_as("SELECT state,bytes FROM attachments WHERE object_key=$1")
            .bind(&key)
            .fetch_one(&app.store.0)
            .await
            .unwrap();
    assert_eq!(state, ("pending".into(), PDF.len() as i64));
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM claims WHERE state='pending'")
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    assert_eq!(pending, 1);
    config.attachments = Some(attachments::Config {
        upload_origins: ["https://desktop.example".into()].into(),
        public_origin: "https://example.com".into(),
        bucket: "test".into(),
        region: "us-east-1".into(),
        endpoint: None,
        max_bytes: 1024,
        count_per_account: 2,
        bytes_per_account: 2048,
        ttl_secs: 60,
        transfer_timeout_secs: 5,
    });
    app.config = Arc::new(config);
    app.attachment_storage = Some(Arc::new(DiskObject(directory.path().into())));
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
    assert!(!directory.path().join(key).exists());
}

#[tokio::test]
async fn urls_are_scoped_immutable_and_expire_without_waiting_for_object_deletion() {
    let directory = tempfile::tempdir().unwrap();
    let (app, objects, account, token, other) = fixture(directory.path()).await;
    assert_eq!(
        call(&app, Method::POST, UPLOAD, Some(&other), "upload", PDF)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &app,
            Method::POST,
            UPLOAD,
            Some(&token),
            "invalid",
            b"not a PDF"
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let first =
        attachment(call(&app, Method::POST, UPLOAD, Some(&token), "upload", PDF).await).await;
    let repeated =
        attachment(call(&app, Method::POST, UPLOAD, Some(&token), "upload", PDF).await).await;
    assert_eq!(first.media, repeated.media);
    assert_eq!(first.expires_at, repeated.expires_at);
    assert_eq!(objects.bytes.lock().unwrap().len(), 1);
    assert_eq!(
        call(
            &app,
            Method::POST,
            UPLOAD,
            Some(&token),
            "upload",
            b"%PDF-1.7\nchanged"
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let path = read_path(&first);
    let response = call(&app, Method::GET, &path, None, "", b"").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/pdf");
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), PDF);
    assert_eq!(app.requests.available_permits(), app.config.limits.requests);
    assert_eq!(
        call(&app, Method::HEAD, &path, None, "", b"")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            &format!("/v1/attachments/{}/content?token=forged", first.id),
            None,
            "",
            b""
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    app.store.set_account_active(&account, false).await.unwrap();
    assert_eq!(
        call(&app, Method::GET, &path, None, "", b"").await.status(),
        StatusCode::NOT_FOUND
    );
    app.store.set_account_active(&account, true).await.unwrap();
    sqlx::query("UPDATE attachments SET expires_at=$1 WHERE id=$2")
        .bind(aex_server::store::now())
        .bind(&first.id)
        .execute(&app.store.0)
        .await
        .unwrap();
    assert_eq!(
        call(&app, Method::GET, &path, None, "", b"").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(objects.bytes.lock().unwrap().len(), 1);
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
    assert!(objects.bytes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn uncertain_uploads_keep_reservations_and_cleanup_survives_store_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, objects, _, token, _) = fixture(directory.path()).await;
    objects.uncertain_put.store(true, Ordering::SeqCst);
    assert_eq!(
        call(&app, Method::POST, UPLOAD, Some(&token), "lost", PDF)
            .await
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        call(&app, Method::POST, UPLOAD, Some(&token), "lost", PDF)
            .await
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        objects.bytes.lock().unwrap().len(),
        1,
        "an uncertain effect is not re-executed"
    );
    assert_eq!(
        attachments::maintain(&app).await.unwrap().deleted,
        0,
        "pending effects require drained reconciliation"
    );
    app.store = aex_server::store::Store::open(&common::database(directory.path()).await)
        .await
        .unwrap();
    app.accepting.store(false, Ordering::SeqCst);
    objects.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(attachments::maintain(&app).await.unwrap().failed, 1);
    let reserved: i64 = sqlx::query_scalar("SELECT sum(bytes)::bigint FROM attachments")
        .fetch_one(&app.store.0)
        .await
        .unwrap();
    assert_eq!(reserved, PDF.len() as i64);
    objects.fail_delete.store(false, Ordering::SeqCst);
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 1);
    assert!(objects.bytes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn account_quota_is_atomic_and_session_deletion_revokes_reads() {
    let directory = tempfile::tempdir().unwrap();
    let (app, objects, _, token, other) = fixture(directory.path()).await;
    let (one, two, three) = tokio::join!(
        call(&app, Method::POST, UPLOAD, Some(&token), "one", PDF),
        call(&app, Method::POST, UPLOAD, Some(&token), "two", PDF),
        call(&app, Method::POST, UPLOAD, Some(&token), "three", PDF),
    );
    let mut responses = vec![one, two, three];
    assert_eq!(
        responses
            .iter()
            .filter(|r| r.status() == StatusCode::CREATED)
            .count(),
        2
    );
    assert_eq!(
        responses
            .iter()
            .filter(|r| r.status() == StatusCode::SERVICE_UNAVAILABLE)
            .count(),
        1
    );
    let response = responses.swap_remove(
        responses
            .iter()
            .position(|r| r.status().is_success())
            .unwrap(),
    );
    let first = attachment(response).await;
    let delete = format!("{UPLOAD}/{}", first.id);
    assert_eq!(
        call(&app, Method::DELETE, &delete, Some(&other), "", b"")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, Method::DELETE, &delete, Some(&token), "", b"")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, Method::GET, &read_path(&first), None, "", b"")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    app.store
        .mark_deleting("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .await
        .unwrap();
    assert_eq!(attachments::maintain(&app).await.unwrap().deleted, 2);
    assert!(objects.bytes.lock().unwrap().is_empty());
}
