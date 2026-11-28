use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

use super::*;

fn browser() -> BrowserConfig {
    BrowserConfig {
        secure: true,
        session_ttl_seconds: 3600,
    }
}

async fn request(app: &Router, method: Method, path: &str, cookie: &str, body: String) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if !cookie.is_empty() {
        request = request.header(header::COOKIE, cookie);
    }
    app.clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

fn set_cookie(response: &Response, name: &str) -> String {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap())
        .find(|value| {
            value
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('='))
        })
        .unwrap()
        .to_owned()
}

async fn html_body(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 32 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn csrf_from_html(html: &str) -> &str {
    html.split_once("name=\"csrf\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
}

#[tokio::test]
async fn health_and_unauthenticated_upload_need_no_database() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    let app = router(AppState::new(pool, browser()).unwrap());
    let health = request(&app, Method::GET, "/healthz", "", String::new()).await;
    assert_eq!(health.status(), StatusCode::OK);
    let upload = request(&app, Method::GET, "/upload", "", String::new()).await;
    assert_eq!(upload.status(), StatusCode::SEE_OTHER);
    assert_eq!(upload.headers()[header::LOCATION], "/login");
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires PostgreSQL and a DATABASE_URL with permission to create test databases"]
async fn postgres_sessions_work_across_replicas(pool: PgPool) {
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (username, password_hash) VALUES ('test.user', $1) RETURNING id",
    )
    .bind(auth::hash_password(b"an example password").unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();

    let other_pool = PgPoolOptions::new()
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let first = router(AppState::new(pool.clone(), browser()).unwrap());
    let second = router(AppState::new(other_pool, browser()).unwrap());

    let login_page = request(&first, Method::GET, "/login", "", String::new()).await;
    assert_eq!(login_page.status(), StatusCode::OK);
    let login_cookie = set_cookie(&login_page, "__Host-login-csrf");
    let login_cookie = login_cookie.split_once(';').unwrap().0;
    let login_html = html_body(login_page).await;
    let login_csrf = csrf_from_html(&login_html);

    let form =
        |password: &str, csrf: &str| format!("username=Test.User&password={password}&csrf={csrf}");
    let blocked = request(
        &second,
        Method::POST,
        "/login",
        login_cookie,
        form("an+example+password", "bad"),
    )
    .await;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let wrong_password = request(
        &first,
        Method::POST,
        "/login",
        login_cookie,
        form("wrong", login_csrf),
    )
    .await;
    assert_eq!(wrong_password.status(), StatusCode::UNAUTHORIZED);
    let login = request(
        &second,
        Method::POST,
        "/login",
        login_cookie,
        form("an+example+password", login_csrf),
    )
    .await;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    let session_cookie = set_cookie(&login, "__Host-session");
    for attribute in [
        "; HttpOnly",
        "; Secure",
        "; SameSite=Lax",
        "; Path=/",
        "; Max-Age=3600",
    ] {
        assert!(session_cookie.contains(attribute));
    }
    assert!(!session_cookie.contains("; Domain="));
    let session_cookie = session_cookie.split_once(';').unwrap().0;
    let raw_token = auth::decode_token(session_cookie.split_once('=').unwrap().1).unwrap();
    let stored_hash: Vec<u8> =
        sqlx::query_scalar("SELECT token_hash FROM sessions WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored_hash, auth::token_hash(&raw_token));

    let upload = request(
        &first,
        Method::GET,
        "/upload",
        session_cookie,
        String::new(),
    )
    .await;
    assert_eq!(upload.status(), StatusCode::OK);
    let upload_html = html_body(upload).await;
    assert!(upload_html.contains("test.user"));

    let blocked = request(
        &second,
        Method::POST,
        "/logout",
        session_cookie,
        "csrf=bad".into(),
    )
    .await;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let logout = request(
        &second,
        Method::POST,
        "/logout",
        session_cookie,
        format!("csrf={}", csrf_from_html(&upload_html)),
    )
    .await;
    assert_eq!(logout.status(), StatusCode::SEE_OTHER);
    assert!(set_cookie(&logout, "__Host-session").contains("; Max-Age=0"));
    let upload = request(
        &first,
        Method::GET,
        "/upload",
        session_cookie,
        String::new(),
    )
    .await;
    assert_eq!(upload.status(), StatusCode::SEE_OTHER);

    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, csrf_token, created_at, expires_at)
         VALUES ($1, $2, $3, now() - interval '2 hours', now() - interval '1 hour')",
    )
    .bind(stored_hash)
    .bind(user_id)
    .bind([0_u8; 32].as_slice())
    .execute(&pool)
    .await
    .unwrap();
    let expired = request(
        &second,
        Method::GET,
        "/upload",
        session_cookie,
        String::new(),
    )
    .await;
    assert_eq!(expired.status(), StatusCode::SEE_OTHER);

    let file = sqlx::query(
        "INSERT INTO files (owner_id, object_key, original_filename, declared_size, upload_expires_at)
         VALUES ($1, 'unique-object', 'example.txt', 42, now() + interval '1 hour')",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(file.rows_affected(), 1);
    let unverified = sqlx::query("UPDATE files SET status = 'ready'")
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        unverified.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    sqlx::query(
        "UPDATE files SET status = 'ready', verified_size = 42,
         verified_media_type = 'text/plain', share_revoked_at = now()",
    )
    .execute(&pool)
    .await
    .unwrap();
}
