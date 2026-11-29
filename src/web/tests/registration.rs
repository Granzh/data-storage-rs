use super::*;

const PASSWORD: &str = "example-password-for-registration";
const CSRF_COOKIE: &str = "__Host-register-csrf";
const NOTICE_COOKIE: &str = "__Host-registration-notice";

fn offline_router() -> Router {
    test_router(
        PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap(),
    )
}

async fn registration_form(app: &Router) -> (String, String) {
    let response = request(app, Method::GET, "/register", "", String::new()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = set_cookie(&response, CSRF_COOKIE);
    for attribute in ["; HttpOnly", "; Secure", "; SameSite=Lax", "; Path=/"] {
        assert!(cookie.contains(attribute));
    }
    let html = html_body(response).await;
    assert!(html.contains(r#"<a href="/login">Sign in</a>"#));
    assert_eq!(html.matches(r#"autocomplete="new-password""#).count(), 2);
    let csrf = csrf_from_html(&html);
    assert_eq!(
        cookie.split_once(';').unwrap().0,
        format!("{CSRF_COOKIE}={csrf}")
    );
    (format!("{CSRF_COOKIE}={csrf}"), csrf.into())
}

fn form(username: &str, csrf: &str) -> String {
    format!("username={username}&password={PASSWORD}&confirmation={PASSWORD}&csrf={csrf}")
}

async fn assert_form_error(response: Response, status: StatusCode, message: &str) {
    assert_eq!(response.status(), status);
    let html = html_body(response).await;
    assert!(html.contains(&format!(r#"role="alert">{message}"#)));
    assert!(!html.contains(PASSWORD));
    assert!(!html.contains("different-password"));
}

#[tokio::test]
async fn registration_validates_inputs_before_using_the_database() {
    let app = offline_router();
    let (cookie, csrf) = registration_form(&app).await;
    let long_password = "%C3%A9".repeat(513);
    for (username, password, confirmation, message) in [
        ("bad+name", PASSWORD, PASSWORD, auth::USERNAME_REQUIREMENTS),
        ("valid", "short", "short", "Password must be at least"),
        (
            "valid",
            &long_password,
            PASSWORD,
            "Password must be at least",
        ),
        (
            "valid",
            PASSWORD,
            "different-password",
            "Passwords do not match.",
        ),
    ] {
        let response = request(
            &app,
            Method::POST,
            "/register",
            &cookie,
            format!(
                "username={username}&password={password}&confirmation={confirmation}&csrf={csrf}"
            ),
        )
        .await;
        assert_form_error(response, StatusCode::UNPROCESSABLE_ENTITY, message).await;
    }

    let response = request(
        &app,
        Method::POST,
        "/register",
        &cookie,
        form(&"a".repeat(8 * 1024), &csrf),
    )
    .await;
    assert_form_error(
        response,
        StatusCode::PAYLOAD_TOO_LARGE,
        "The registration form is too large.",
    )
    .await;
}

#[tokio::test]
async fn registration_rejects_missing_or_invalid_csrf() {
    let app = offline_router();
    let (cookie, csrf) = registration_form(&app).await;
    let wrong_token = auth::encode_token(&auth::random_token().unwrap());
    for (cookie, body) in [
        ("", form("valid", &csrf)),
        (cookie.as_str(), form("valid", &wrong_token)),
        (
            cookie.as_str(),
            format!("username=valid&password={PASSWORD}&confirmation={PASSWORD}"),
        ),
        (&format!("__Host-login-csrf={csrf}"), form("valid", &csrf)),
    ] {
        let response = request(&app, Method::POST, "/register", cookie, body).await;
        assert_form_error(
            response,
            StatusCode::FORBIDDEN,
            "This registration form has expired.",
        )
        .await;
    }
}

async fn replicas(pool: &PgPool) -> (Router, Router) {
    let other_pool = PgPoolOptions::new()
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    (test_router(pool.clone()), test_router(other_pool))
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires PostgreSQL and a DATABASE_URL with permission to create test databases"]
async fn postgres_registration_signs_in_on_another_replica(pool: PgPool) {
    let (first, second) = replicas(&pool).await;
    let (cookie, csrf) = registration_form(&second).await;
    let registered = request(
        &first,
        Method::POST,
        "/register",
        &cookie,
        form("New.User", &csrf),
    )
    .await;
    assert_eq!(registered.status(), StatusCode::SEE_OTHER);
    assert_eq!(registered.headers()[header::LOCATION], "/login");
    assert_eq!(
        registered
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .count(),
        2
    );
    assert!(set_cookie(&registered, CSRF_COOKIE).contains("; Max-Age=0"));
    let notice = set_cookie(&registered, NOTICE_COOKIE);

    let login = request(
        &second,
        Method::GET,
        "/login",
        notice.split_once(';').unwrap().0,
        String::new(),
    )
    .await;
    assert_eq!(login.status(), StatusCode::OK);
    assert!(set_cookie(&login, NOTICE_COOKIE).contains("; Max-Age=0"));
    let login_cookie = set_cookie(&login, "__Host-login-csrf");
    let html = html_body(login).await;
    assert!(html.contains(r#"<p role="status">Account created. You can now sign in.</p>"#));
    assert!(html.contains(r#"<a href="/register">Create an account</a>"#));
    let login = request(
        &second,
        Method::POST,
        "/login",
        login_cookie.split_once(';').unwrap().0,
        format!(
            "username=NEW.USER&password={PASSWORD}&csrf={}",
            csrf_from_html(&html)
        ),
    )
    .await;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    assert_eq!(login.headers()[header::LOCATION], "/upload");
    let session = set_cookie(&login, "__Host-session");
    let upload = request(
        &first,
        Method::GET,
        "/upload",
        session.split_once(';').unwrap().0,
        String::new(),
    )
    .await;
    assert_eq!(upload.status(), StatusCode::OK);
    assert!(html_body(upload).await.contains("new.user"));

    let (cookie, csrf) = registration_form(&second).await;
    let duplicate = request(
        &second,
        Method::POST,
        "/register",
        &cookie,
        form("nEW.uSER", &csrf),
    )
    .await;
    assert_form_error(duplicate, StatusCode::CONFLICT, "Username is unavailable.").await;
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
#[ignore = "requires PostgreSQL and a DATABASE_URL with permission to create test databases"]
async fn postgres_concurrent_registration_creates_one_account(pool: PgPool) {
    let (first, second) = replicas(&pool).await;
    let (cookie_a, csrf_a) = registration_form(&first).await;
    let (cookie_b, csrf_b) = registration_form(&second).await;
    let (a, b) = tokio::join!(
        request(
            &first,
            Method::POST,
            "/register",
            &cookie_a,
            form("Race", &csrf_a)
        ),
        request(
            &second,
            Method::POST,
            "/register",
            &cookie_b,
            form("RACE", &csrf_b)
        ),
    );
    let (created, duplicate) = if a.status() == StatusCode::SEE_OTHER {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    assert_eq!(created.headers()[header::LOCATION], "/login");
    assert_form_error(duplicate, StatusCode::CONFLICT, "Username is unavailable.").await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE username = 'race'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}
