mod pages;
#[cfg(test)]
mod tests;

use std::{sync::Arc, time::Instant};

use axum::{
    Form, Router,
    extract::{DefaultBodyLimit, MatchedPath, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use serde::Deserialize;
use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::{
    auth::{self, Token},
    config::BrowserConfig,
};

#[derive(Clone)]
pub struct AppState {
    pool: PgPool,
    browser: BrowserConfig,
    dummy_hash: Arc<str>,
    password_slots: Arc<Semaphore>,
}

impl AppState {
    pub fn new(pool: PgPool, browser: BrowserConfig) -> anyhow::Result<Self> {
        Ok(Self {
            pool,
            browser,
            dummy_hash: auth::hash_password(&auth::random_token()?)?.into(),
            password_slots: Arc::new(Semaphore::new(4)),
        })
    }

    async fn session(&self, jar: &CookieJar) -> WebResult<Option<Session>> {
        let Some(token) = self.browser.read_token(jar, CookieKind::Session) else {
            return Ok(None);
        };
        Ok(sqlx::query_as(
            "SELECT u.username, s.csrf_token
             FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = $1 AND s.expires_at > now()",
        )
        .bind(auth::token_hash(&token).as_slice())
        .fetch_optional(&self.pool)
        .await?)
    }
}

#[derive(sqlx::FromRow)]
struct Session {
    username: String,
    csrf_token: Vec<u8>,
}

#[derive(sqlx::FromRow)]
struct Credentials {
    id: i64,
    password_hash: String,
}

#[derive(Clone, Copy)]
enum CookieKind {
    Session,
    LoginCsrf,
}

impl BrowserConfig {
    fn cookie_name(self, kind: CookieKind) -> &'static str {
        match (self.secure, kind) {
            (true, CookieKind::Session) => "__Host-session",
            (true, CookieKind::LoginCsrf) => "__Host-login-csrf",
            (false, CookieKind::Session) => "session",
            (false, CookieKind::LoginCsrf) => "login-csrf",
        }
    }

    fn cookie(self, kind: CookieKind, value: String) -> Cookie<'static> {
        Cookie::build((self.cookie_name(kind), value))
            .path("/")
            .secure(self.secure)
            .http_only(true)
            .same_site(SameSite::Lax)
            .build()
    }

    fn clear_cookie(self, kind: CookieKind) -> Cookie<'static> {
        let mut cookie = self.cookie(kind, String::new());
        cookie.make_removal();
        cookie
    }

    fn read_token(self, jar: &CookieJar, kind: CookieKind) -> Option<Token> {
        auth::decode_token(jar.get(self.cookie_name(kind))?.value())
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/", get(|| async { Redirect::to("/upload") }))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/upload", get(upload_page))
        .route("/app.css", get(stylesheet))
        .layer(DefaultBodyLimit::max(8 * 1024))
        .layer(middleware::from_fn(response_headers_and_log))
        .with_state(state)
}

async fn response_headers_and_log(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request.extensions().get::<MatchedPath>().cloned();
    let start = Instant::now();
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    tracing::info!(
        %method,
        route = route.as_ref().map_or("<unmatched>", MatchedPath::as_str),
        status = response.status().as_u16(),
        elapsed_ms = start.elapsed().as_secs_f64() * 1000.0,
        "HTTP request"
    );
    response
}

async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("web/app.css"),
    )
}

async fn login_page(State(state): State<AppState>, jar: CookieJar) -> WebResult<Response> {
    if state.session(&jar).await?.is_some() {
        return Ok(Redirect::to("/upload").into_response());
    }
    login_form(&state, jar, StatusCode::OK, None)
}

fn login_form(
    state: &AppState,
    jar: CookieJar,
    status: StatusCode,
    error: Option<&str>,
) -> WebResult<Response> {
    let csrf = auth::encode_token(&auth::random_token()?);
    let mut cookie = state.browser.cookie(CookieKind::LoginCsrf, csrf.clone());
    cookie.set_max_age(time::Duration::minutes(10));
    Ok((jar.add(cookie), (status, pages::login(&csrf, error))).into_response())
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
    csrf: String,
}

async fn login(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<LoginForm>,
) -> WebResult<Response> {
    let login_csrf = state.browser.read_token(&jar, CookieKind::LoginCsrf);
    if !login_csrf.is_some_and(|token| auth::csrf_matches(&token, &form.csrf)) {
        return login_form(
            &state,
            jar,
            StatusCode::FORBIDDEN,
            Some("This sign-in form has expired. Try again."),
        );
    }

    let credentials: Option<Credentials> = match auth::normalize_username(&form.username) {
        Some(username) => {
            sqlx::query_as("SELECT id, password_hash FROM users WHERE username = $1")
                .bind(username)
                .fetch_optional(&state.pool)
                .await?
        }
        None => None,
    };
    let Ok(slot) = state.password_slots.clone().try_acquire_owned() else {
        return login_form(
            &state,
            jar,
            StatusCode::SERVICE_UNAVAILABLE,
            Some("Sign-in is busy. Try again shortly."),
        );
    };
    let dummy_hash = state.dummy_hash.clone();
    let authenticated_user = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        if form.password.len() > auth::MAX_PASSWORD_BYTES {
            return Ok(None);
        }
        let hash = credentials
            .as_ref()
            .map_or(dummy_hash.as_ref(), |user| user.password_hash.as_str());
        let valid = auth::verify_password(form.password.as_bytes(), hash)?;
        Ok::<_, anyhow::Error>(credentials.filter(|_| valid).map(|user| user.id))
    })
    .await
    .map_err(anyhow::Error::from)??;
    let Some(user_id) = authenticated_user else {
        return login_form(
            &state,
            jar,
            StatusCode::UNAUTHORIZED,
            Some("The username or password is incorrect."),
        );
    };

    let token = auth::random_token()?;
    let csrf = auth::random_token()?;
    let mut transaction = state.pool.begin().await?;
    if let Some(previous) = state.browser.read_token(&jar, CookieKind::Session) {
        delete_session(&mut *transaction, &previous).await?;
    }
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, csrf_token, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(secs => $4::integer))",
    )
    .bind(auth::token_hash(&token).as_slice())
    .bind(user_id)
    .bind(csrf.as_slice())
    .bind(state.browser.session_ttl_seconds)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;

    let mut cookie = state
        .browser
        .cookie(CookieKind::Session, auth::encode_token(&token));
    cookie.set_max_age(time::Duration::seconds(i64::from(
        state.browser.session_ttl_seconds,
    )));
    let jar = jar
        .add(cookie)
        .add(state.browser.clear_cookie(CookieKind::LoginCsrf));
    Ok((jar, Redirect::to("/upload")).into_response())
}

#[derive(Deserialize)]
struct LogoutForm {
    csrf: String,
}

async fn logout(
    State(state): State<AppState>,
    jar: CookieJar,
    Form(form): Form<LogoutForm>,
) -> WebResult<Response> {
    let Some(token) = state.browser.read_token(&jar, CookieKind::Session) else {
        return Ok(Redirect::to("/login").into_response());
    };
    let Some(session) = state.session(&jar).await? else {
        return Ok(Redirect::to("/login").into_response());
    };
    if !auth::csrf_matches(&session.csrf_token, &form.csrf) {
        return Ok((
            StatusCode::FORBIDDEN,
            pages::error(
                "Sign-out expired",
                "Return to the upload page and try again.",
            ),
        )
            .into_response());
    }
    delete_session(&state.pool, &token).await?;
    let jar = jar.add(state.browser.clear_cookie(CookieKind::Session));
    Ok((jar, Redirect::to("/login")).into_response())
}

async fn delete_session<'a>(
    executor: impl sqlx::PgExecutor<'a>,
    token: &Token,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
        .bind(auth::token_hash(token).as_slice())
        .execute(executor)
        .await?;
    Ok(())
}

async fn upload_page(State(state): State<AppState>, jar: CookieJar) -> WebResult<Response> {
    let Some(session) = state.session(&jar).await? else {
        return Ok(Redirect::to("/login").into_response());
    };
    let csrf: Token = session
        .csrf_token
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid stored CSRF token length"))?;
    Ok(pages::upload(&session.username, &auth::encode_token(&csrf)).into_response())
}

type WebResult<T> = Result<T, WebError>;

struct WebError(anyhow::Error);

impl From<anyhow::Error> for WebError {
    fn from(error: anyhow::Error) -> Self {
        Self(error)
    }
}

impl From<sqlx::Error> for WebError {
    fn from(error: sqlx::Error) -> Self {
        Self(error.into())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        tracing::error!(error = %self.0, "request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            pages::error("Something went wrong", "Please try again shortly."),
        )
            .into_response()
    }
}
