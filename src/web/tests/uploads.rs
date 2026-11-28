use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};

use super::*;

/// Stub S3 state for SDK HEAD, ranged GET, and DELETE requests sent over HTTP.
#[derive(Default)]
struct Storage {
    objects: Mutex<HashMap<String, i64>>,
    prefixes: Mutex<HashMap<String, Vec<u8>>>,
    next_head: Mutex<Option<Arc<HeadGate>>>,
    fail_delete: AtomicBool,
    deletes: AtomicUsize,
}

/// Pauses a HEAD after it has captured the object metadata.
#[derive(Default)]
struct HeadGate {
    observed: Notify,
    resume: Notify,
}

/// Owns the local test endpoint and stops it when the test finishes.
struct StorageServer {
    storage: Arc<Storage>,
    uploads: Uploads,
    task: JoinHandle<()>,
}

impl StorageServer {
    /// Starts a loopback endpoint and creates a client with a 100-byte limit.
    async fn start() -> Self {
        let storage = Arc::new(Storage::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/test-bucket/{*key}",
                axum::routing::head(head).get(read_prefix).delete(delete),
            )
            .with_state(storage.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            storage,
            uploads: Uploads::test_at(origin, 100),
            task,
        }
    }

    /// Returns an app router configured for this endpoint.
    fn app(&self, pool: PgPool) -> Router {
        router(AppState::new(pool, browser(), self.uploads.clone()).unwrap())
    }

    /// Makes HEAD report an object of the given size under this storage key.
    fn store(&self, key: &str, size: i64) {
        self.storage
            .objects
            .lock()
            .unwrap()
            .insert(key.into(), size);
    }

    /// Returns whether the object exists in the stub.
    fn contains(&self, key: &str) -> bool {
        self.storage.objects.lock().unwrap().contains_key(key)
    }
}

impl Drop for StorageServer {
    /// Stops the HTTP stub when the fixture is dropped.
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Returns a storage snapshot, optionally pausing to exercise a lifecycle race.
async fn head(State(storage): State<Arc<Storage>>, Path(key): Path<String>) -> Response {
    let size = storage.objects.lock().unwrap().get(&key).copied();
    let gate = storage.next_head.lock().unwrap().take();
    if let Some(gate) = gate {
        gate.observed.notify_one();
        gate.resume.notified().await;
    }
    match size {
        Some(size) => (
            [
                (header::CONTENT_LENGTH, size.to_string()),
                (header::CONTENT_TYPE, "image/png".to_owned()),
            ],
            StatusCode::OK,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Returns only the requested prefix, independently of the false HEAD media type.
async fn read_prefix(
    State(storage): State<Arc<Storage>>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(size) = storage.objects.lock().unwrap().get(&key).copied() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let length = size.min(24) as usize;
    assert_eq!(headers[header::RANGE], format!("bytes=0-{}", length - 1));
    let mut body = storage
        .prefixes
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
        .unwrap_or_default();
    body.resize(length, 0);
    (
        StatusCode::PARTIAL_CONTENT,
        [(
            header::CONTENT_RANGE,
            format!("bytes 0-{}/{size}", length - 1),
        )],
        body,
    )
        .into_response()
}

/// Deletes the stub object unless the test has enabled a simulated outage.
async fn delete(State(storage): State<Arc<Storage>>, Path(key): Path<String>) -> StatusCode {
    storage.deletes.fetch_add(1, Ordering::Relaxed);
    if storage.fail_delete.load(Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    storage.objects.lock().unwrap().remove(&key);
    StatusCode::NO_CONTENT
}

/// Credentials for one authenticated test session.
struct Actor {
    cookie: String,
    csrf: String,
}

impl Actor {
    /// Inserts an account and a valid session in the test database.
    async fn create(pool: &PgPool, username: &str) -> Self {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash) VALUES ($1, 'unused') RETURNING id",
        )
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap();
        let token = auth::random_token().unwrap();
        let csrf = auth::random_token().unwrap();
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, csrf_token, expires_at)
             VALUES ($1, $2, $3, now() + interval '1 hour')",
        )
        .bind(auth::token_hash(&token).as_slice())
        .bind(id)
        .bind(csrf.as_slice())
        .execute(pool)
        .await
        .unwrap();
        Self {
            cookie: format!("__Host-session={}", auth::encode_token(&token)),
            csrf: auth::encode_token(&csrf),
        }
    }

    /// Sends an authenticated upload POST and returns its status and JSON body.
    async fn post(
        &self,
        app: &Router,
        path: &str,
        create: Option<(&str, &str, i64)>,
    ) -> (StatusCode, Value) {
        let builder = Request::post(path)
            .header(header::COOKIE, &self.cookie)
            .header("x-csrf-token", &self.csrf);
        let request = if let Some((key, filename, size)) = create {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .header("idempotency-key", key)
                .body(Body::from(
                    json!({ "filename": filename, "size": size }).to_string(),
                ))
        } else {
            builder.body(Body::empty())
        };
        let response = app.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let body = serde_json::from_str(&html_body(response).await).unwrap();
        (status, body)
    }
}

/// Extracts the ID and object key returned for a pending creation.
fn upload_target(response: &Value) -> (i64, String) {
    let id = response["id"].as_str().unwrap().parse().unwrap();
    let url = url::Url::parse(response["put"]["url"].as_str().unwrap()).unwrap();
    (id, url.path().strip_prefix("/test-bucket/").unwrap().into())
}

/// Verifies atomic replay, conflict detection, validation, and owner-scoped keys.
#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires PostgreSQL and a DATABASE_URL with permission to create test databases"]
async fn postgres_upload_idempotency_and_validation(pool: PgPool) {
    let storage = StorageServer::start().await;
    let app = storage.app(pool.clone());
    let owner = Actor::create(&pool, "owner").await;
    let other = Actor::create(&pool, "other").await;
    let path = "/api/uploads";
    let input = Some(("duplicate", "example.txt", 42));
    let (first, second) =
        tokio::join!(owner.post(&app, path, input), owner.post(&app, path, input));
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(second.0, StatusCode::OK);
    assert_eq!(upload_target(&first.1), upload_target(&second.1));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM files")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        owner
            .post(&app, path, Some(("duplicate", "example.txt", 43)))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        owner
            .post(&app, path, Some(("duplicate", "other.txt", 42)))
            .await
            .0,
        StatusCode::CONFLICT
    );
    let other_upload = other.post(&app, path, input).await;
    assert_eq!(other_upload.0, StatusCode::OK);
    assert_ne!(upload_target(&first.1), upload_target(&other_upload.1));
    assert_eq!(
        owner
            .post(&app, path, Some(("large", "example.txt", 101)))
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        owner
            .post(&app, path, Some(("bad", "../example.txt", 1)))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        owner
            .post(&app, path, Some(("bad", "example.txt", -1)))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    let mut unauthorized = Actor {
        cookie: String::new(),
        csrf: owner.csrf.clone(),
    };
    assert_eq!(
        unauthorized.post(&app, path, input).await.0,
        StatusCode::UNAUTHORIZED
    );
    unauthorized.cookie = owner.cookie.clone();
    unauthorized.csrf.clear();
    assert_eq!(
        unauthorized.post(&app, path, input).await.0,
        StatusCode::FORBIDDEN
    );
}

/// Verifies ownership, actual size checks, and replay without another HEAD.
#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires PostgreSQL and a DATABASE_URL with permission to create test databases"]
async fn postgres_upload_completion(pool: PgPool) {
    let storage = StorageServer::start().await;
    let app = storage.app(pool.clone());
    let owner = Actor::create(&pool, "owner").await;
    let other = Actor::create(&pool, "other").await;
    let (_, created) = owner
        .post(&app, "/api/uploads", Some(("key", "file.txt", 42)))
        .await;
    let (id, key) = upload_target(&created);
    let path = format!("/api/uploads/{id}/complete");
    assert_eq!(other.post(&app, &path, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(owner.post(&app, &path, None).await.0, StatusCode::CONFLICT);
    for size in [41, 101] {
        storage.store(&key, size);
        assert_eq!(
            owner.post(&app, &path, None).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    // The PUT window can close while the client can still retry completion.
    sqlx::query("UPDATE files SET put_expires_at = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, replay) = owner
        .post(&app, "/api/uploads", Some(("key", "file.txt", 42)))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        replay,
        json!({ "id": id.to_string(), "status": "pending", "put": null })
    );

    storage.store(&key, 42);
    let (first, second) =
        tokio::join!(owner.post(&app, &path, None), owner.post(&app, &path, None));
    assert_eq!(first.0, StatusCode::OK);
    assert_eq!(first.1["id"], id.to_string());
    assert_eq!(first.1["size"], 42);
    assert_eq!(first.1["media_type"], "application/octet-stream");
    assert_eq!(first.1["share_active"], true);
    assert_eq!(first, second);
    // Age the ready row; cleanup must still leave its object untouched.
    sqlx::query("UPDATE files SET upload_expires_at = now(), put_expires_at = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!storage.uploads.cleanup_once(&pool).await.unwrap());
    assert!(storage.contains(&key));
    storage.storage.objects.lock().unwrap().remove(&key);
    assert_eq!(owner.post(&app, &path, None).await, first);
    let (status, replay) = owner
        .post(&app, "/api/uploads", Some(("key", "file.txt", 42)))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        replay,
        json!({ "id": id.to_string(), "status": "ready", "put": null })
    );
}

/// Forces cleanup to win against a completed HEAD and tests deletion retries and late PUTs.
#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires PostgreSQL and a DATABASE_URL with permission to create test databases"]
async fn postgres_upload_cleanup_race(pool: PgPool) {
    let storage = StorageServer::start().await;
    let app = storage.app(pool.clone());
    let owner = Actor::create(&pool, "owner").await;
    let (_, created) = owner
        .post(&app, "/api/uploads", Some(("race", "file.txt", 42)))
        .await;
    let (id, key) = upload_target(&created);
    storage.store(&key, 42);
    let gate = Arc::new(HeadGate::default());
    *storage.storage.next_head.lock().unwrap() = Some(gate.clone());
    let completing = tokio::spawn(async move {
        owner
            .post(&app, &format!("/api/uploads/{id}/complete"), None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), gate.observed.notified())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE files SET put_expires_at = now(), upload_expires_at = now(), cleanup_after = now()
         WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    // Only one replica can claim the same due row. This attempt fails.
    storage.storage.fail_delete.store(true, Ordering::Relaxed);
    let (a, b) = tokio::join!(
        storage.uploads.cleanup_once(&pool),
        storage.uploads.cleanup_once(&pool)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    assert_eq!(storage.storage.deletes.load(Ordering::Relaxed), 1);
    assert!(storage.contains(&key));
    gate.resume.notify_one();
    assert_eq!(completing.await.unwrap().0, StatusCode::GONE);

    storage.storage.fail_delete.store(false, Ordering::Relaxed);
    make_due(&pool, id).await;
    assert!(storage.uploads.cleanup_once(&pool).await.unwrap());
    assert!(!storage.contains(&key));

    // A PUT admitted before expiry can commit after an earlier delete succeeded.
    storage.store(&key, 42);
    make_due(&pool, id).await;
    assert!(storage.uploads.cleanup_once(&pool).await.unwrap());
    assert!(!storage.contains(&key));
    assert_eq!(storage.storage.deletes.load(Ordering::Relaxed), 3);
}

/// Advances one expired row's cleanup schedule without sleeping in tests.
async fn make_due(pool: &PgPool, id: i64) {
    assert_eq!(
        sqlx::query("UPDATE files SET cleanup_after = now() WHERE id = $1 AND status = 'expired' AND cleanup_after > now()")
            .bind(id).execute(pool).await.unwrap().rows_affected(),
        1
    );
}

/// Exercises public links, signed response overrides, and authorization on revocation.
#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires PostgreSQL and a DATABASE_URL with permission to create test databases"]
async fn postgres_share_links(pool: PgPool) {
    let storage = StorageServer::start().await;
    let app = storage.app(pool.clone());
    let owner = Actor::create(&pool, "owner").await;
    let other = Actor::create(&pool, "other").await;
    let name = "résumé \"draft\".png";
    let (_, created) = owner
        .post(&app, "/api/uploads", Some(("attachment", name, 42)))
        .await;
    let (id, key) = upload_target(&created);
    let complete = format!("/api/uploads/{id}/complete");
    let revoke = format!("/api/uploads/{id}/revoke");
    let forced_token = "a".repeat(64);
    let forced_path = format!("/f/{forced_token}");
    sqlx::query("UPDATE files SET share_token = $1 WHERE id = $2")
        .bind(&forced_token)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        share_get(&app, &forced_path).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        owner.post(&app, &revoke, None).await.0,
        StatusCode::NOT_FOUND
    );

    storage.store(&key, 42);
    let (status, done) = owner.post(&app, &complete, None).await;
    assert_eq!(status, StatusCode::OK);
    let link = url::Url::parse(done["share_url"].as_str().unwrap()).unwrap();
    assert_eq!(
        link.origin().ascii_serialization(),
        "https://files.example.test"
    );
    assert_eq!(link.path().strip_prefix("/f/").unwrap().len(), 64);
    assert_ne!(link.path(), forced_path);
    assert_eq!(owner.post(&app, &complete, None).await.1, done);

    let response = share_get(&app, link.path()).await;
    let query = download_query(&response);
    assert_eq!(query["response-content-type"], "application/octet-stream");
    assert_eq!(
        query["response-content-disposition"],
        "attachment; filename=\"download\"; filename*=UTF-8''r%C3%A9sum%C3%A9%20%22draft%22.png"
    );

    let (_, preview) = owner
        .post(
            &app,
            "/api/uploads",
            Some(("preview", "untrusted.html", 42)),
        )
        .await;
    let (image_id, image_key) = upload_target(&preview);
    storage.store(&image_key, 42);
    storage.storage.prefixes.lock().unwrap().insert(
        image_key,
        b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x01\0\0\0\x01".to_vec(),
    );
    let (_, image) = owner
        .post(&app, &format!("/api/uploads/{image_id}/complete"), None)
        .await;
    assert_eq!(image["media_type"], "image/png");
    let image_link = url::Url::parse(image["share_url"].as_str().unwrap()).unwrap();
    let query = download_query(&share_get(&app, image_link.path()).await);
    assert_eq!(query["response-content-disposition"], "inline");
    assert_eq!(query["response-content-type"], "image/png");

    assert_eq!(
        other.post(&app, &revoke, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        share_get(&app, link.path()).await.status(),
        StatusCode::FOUND
    );
    for _ in 0..2 {
        assert_eq!(
            owner.post(&app, &revoke, None).await,
            (StatusCode::OK, json!({"share_active": false}))
        );
        let response = share_get(&app, link.path()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!response.headers().contains_key(header::LOCATION));
    }
    let (_, revoked) = owner.post(&app, &complete, None).await;
    assert_eq!(revoked["share_url"], done["share_url"]);
    assert_eq!(revoked["share_active"], false);
    let owner_page =
        html_body(request(&app, Method::GET, "/upload", &owner.cookie, String::new()).await).await;
    assert!(owner_page.contains("Link revoked"));
    assert!(!owner_page.contains(link.path()));
    let other_page =
        html_body(request(&app, Method::GET, "/upload", &other.cookie, String::new()).await).await;
    assert!(!other_page.contains(image_link.path()));
}

/// Fetches a public share without login or redirect following.
async fn share_get(app: &Router, path: &str) -> Response {
    request(app, Method::GET, path, "", String::new()).await
}

/// Checks redirect safety and returns decoded signed query overrides for assertions.
fn download_query(response: &Response) -> HashMap<String, String> {
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    let location = &response.headers()[header::LOCATION];
    assert!(location.is_sensitive());
    let url = url::Url::parse(location.to_str().unwrap()).unwrap();
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["X-Amz-Expires"], "60");
    assert_eq!(query["response-cache-control"], "private, no-store");
    assert!(query.contains_key("X-Amz-Signature"));
    query
}
