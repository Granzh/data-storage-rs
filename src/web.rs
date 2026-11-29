mod pages;
mod register;
#[cfg(test)]
mod tests;

use std::{sync::Arc, time::Instant};

use axum::{
    Form, Json, Router,
    extract::{DefaultBodyLimit, MatchedPath, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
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
    uploads::{CompletedUpload, CreateUpload, CreatedUpload, UploadError, Uploads},
};

/// Shared database, cookie settings, and password-hashing resources.
///
/// Each instance has a valid dummy password hash for checks without a matching
/// user. Clones share the database pool, dummy hash, and four password work
/// permits; cloning does not increase the concurrency limit.
#[derive(Clone)]
pub struct AppState {
    pool: PgPool,
    browser: BrowserConfig,
    uploads: Uploads,
    dummy_hash: Arc<str>,
    password_slots: Arc<Semaphore>,
}

impl AppState {
    /// Constructs router state with a fresh dummy hash and four available
    /// password work permits, without querying the database.
    ///
    /// Pass validated browser and storage settings and a pool targeting the migrated schema.
    ///
    /// # Errors
    ///
    /// Returns an error if the dummy password cannot be generated or hashed.
    pub fn new(pool: PgPool, browser: BrowserConfig, uploads: Uploads) -> anyhow::Result<Self> {
        Ok(Self {
            pool,
            browser,
            uploads,
            dummy_hash: auth::hash_password(&auth::random_token()?)?.into(),
            password_slots: Arc::new(Semaphore::new(4)),
        })
    }

    /// Looks up a session by the hash of the configured session cookie's token.
    ///
    /// An absent or malformed cookie returns `Ok(None)` without a query.
    /// A lookup returns `Ok(Some(_))` only for an unexpired session joined to
    /// an existing user; no match returns `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Propagates database query or row decoding failures.
    async fn session(&self, jar: &CookieJar) -> WebResult<Option<Session>> {
        let Some(token) = self.browser.read_token(jar, CookieKind::Session) else {
            return Ok(None);
        };
        Ok(sqlx::query_as(
            "SELECT u.id AS user_id, u.username, s.csrf_token
             FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = $1 AND s.expires_at > now()",
        )
        .bind(auth::token_hash(&token).as_slice())
        .fetch_optional(&self.pool)
        .await?)
    }
}

/// The account ID, name, and CSRF token read from an unexpired session.
///
/// The migrated schema guarantees a normalized username and a 32-byte token.
/// The `Vec` field does not independently enforce the token length.
#[derive(sqlx::FromRow)]
struct Session {
    user_id: i64,
    username: String,
    csrf_token: Vec<u8>,
}

/// A user's database ID paired with the stored password hash for that same user.
///
/// Account creation stores a salted Argon2id PHC string. Row decoding checks
/// only the field types, not whether the hash string can be verified.
#[derive(sqlx::FromRow)]
struct Credentials {
    id: i64,
    password_hash: String,
}

#[derive(Clone, Copy)]
enum CookieKind {
    Session,
    LoginCsrf,
    RegisterCsrf,
    RegistrationNotice,
}

impl BrowserConfig {
    /// Returns the static name for this cookie kind and mode, using the
    /// `__Host-` prefix only when secure cookies are enabled.
    fn cookie_name(self, kind: CookieKind) -> &'static str {
        match (self.secure, kind) {
            (true, CookieKind::Session) => "__Host-session",
            (true, CookieKind::LoginCsrf) => "__Host-login-csrf",
            (true, CookieKind::RegisterCsrf) => "__Host-register-csrf",
            (true, CookieKind::RegistrationNotice) => "__Host-registration-notice",
            (false, CookieKind::Session) => "session",
            (false, CookieKind::LoginCsrf) => "login-csrf",
            (false, CookieKind::RegisterCsrf) => "register-csrf",
            (false, CookieKind::RegistrationNotice) => "registration-notice",
        }
    }

    /// Builds a host-only cookie for `kind` with the supplied value, root path,
    /// `HttpOnly`, and `SameSite=Lax`; `Secure` follows the browser settings.
    ///
    /// Pass a cookie-safe value (an encoded token for issuance). This helper
    /// sets no expiration and does not validate the token.
    fn cookie(self, kind: CookieKind, value: String) -> Cookie<'static> {
        Cookie::build((self.cookie_name(kind), value))
            .path("/")
            .secure(self.secure)
            .http_only(true)
            .same_site(SameSite::Lax)
            .build()
    }

    /// Builds an expired, empty cookie with the same name, host scope, and path
    /// as the cookie issued for `kind`, so a browser can remove it.
    fn clear_cookie(self, kind: CookieKind) -> Cookie<'static> {
        let mut cookie = self.cookie(kind, String::new());
        cookie.make_removal();
        cookie
    }

    /// Decodes the token in the configured cookie for `kind`, returning `None`
    /// if it is missing or malformed. This does not authenticate the token.
    fn read_token(self, jar: &CookieJar, kind: CookieKind) -> Option<Token> {
        auth::decode_token(jar.get(self.cookie_name(kind))?.value())
    }

    /// Issues a fresh, ten-minute token for a cookie-backed public form.
    fn form_token(self, jar: CookieJar, kind: CookieKind) -> WebResult<(CookieJar, String)> {
        let csrf = auth::encode_token(&auth::random_token()?);
        let mut cookie = self.cookie(kind, csrf.clone());
        cookie.set_max_age(time::Duration::minutes(10));
        Ok((jar.add(cookie), csrf))
    }
}

/// Builds the application router with its state installed and ready to serve.
///
/// The supplied state must use the intended database and cookie configuration.
/// The router installs health, authentication, upload, and static asset routes,
/// redirects `/` to `/upload`, limits form and JSON extraction to 8 KiB, and layers on
/// response headers and request logging.
pub fn router(state: AppState) -> Router {
    let csp = HeaderValue::from_str(&format!(
        "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self' {}; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        state.uploads.origin
    ))
    .expect("validated S3 origin is an ASCII header value");
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/", get(|| async { Redirect::to("/upload") }))
        .route("/login", get(login_page).post(login))
        .route("/register", get(register::page).post(register::submit))
        .route("/logout", post(logout))
        .route("/upload", get(upload_page))
        .route("/api/uploads", post(create_upload))
        .route("/api/uploads/{id}/complete", post(complete_upload))
        .route("/api/uploads/{id}/revoke", post(revoke_share))
        .route("/f/{token}", get(shared_file))
        .route("/app.css", get(stylesheet))
        .route("/upload.js", get(upload_script))
        .layer(DefaultBodyLimit::max(8 * 1024))
        .layer(middleware::from_fn_with_state(
            csp,
            response_headers_and_log,
        ))
        .with_state(state)
}

/// Runs the next Axum service and returns its response with no-store caching,
/// anti-sniffing, no-referrer, and content security headers set.
///
/// Logs the method, matched route template (or `<unmatched>`), status, and elapsed
/// time without logging the URL or body.
async fn response_headers_and_log(
    State(csp): State<HeaderValue>,
    request: Request,
    next: Next,
) -> Response {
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
    headers.insert(header::CONTENT_SECURITY_POLICY, csp);
    tracing::info!(
        %method,
        route = route.as_ref().map_or("<unmatched>", MatchedPath::as_str),
        status = response.status().as_u16(),
        elapsed_ms = start.elapsed().as_secs_f64() * 1000.0,
        "HTTP request"
    );
    response
}

/// Serves the bundled stylesheet as UTF-8 CSS without accessing request state.
async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("web/app.css"),
    )
}

/// Serves the bundled direct-upload client as UTF-8 JavaScript.
async fn upload_script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("web/upload.js"),
    )
}

/// Redirects an authenticated browser to `/upload`; otherwise returns a 200
/// sign-in form with a fresh CSRF cookie.
///
/// # Errors
///
/// Propagates session lookup and token generation failures.
async fn login_page(State(state): State<AppState>, jar: CookieJar) -> WebResult<Response> {
    if state.session(&jar).await?.is_some() {
        return Ok(Redirect::to("/upload").into_response());
    }
    let notice = CookieKind::RegistrationNotice;
    let registered = jar.get(state.browser.cookie_name(notice)).is_some();
    let jar = if registered {
        jar.add(state.browser.clear_cookie(notice))
    } else {
        jar
    };
    let (jar, csrf) = state.browser.form_token(jar, CookieKind::LoginCsrf)?;
    Ok((jar, pages::login(&csrf, None, registered)).into_response())
}

/// Renders the sign-in page with the supplied status and optional error message.
///
/// Pass a status that can carry the HTML body. The returned form and login
/// cookie contain the same fresh CSRF token; the cookie has a 10-minute max age.
///
/// # Errors
///
/// Returns an error if token generation fails.
fn login_form(
    state: &AppState,
    jar: CookieJar,
    status: StatusCode,
    error: Option<&str>,
) -> WebResult<Response> {
    let (jar, csrf) = state.browser.form_token(jar, CookieKind::LoginCsrf)?;
    Ok((jar, (status, pages::login(&csrf, error, false))).into_response())
}

/// The required username, password, and CSRF fields decoded from a login form.
///
/// Deserialization yields strings, not validated credentials or proof of CSRF.
/// [`login`] checks those values before creating a session.
#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
    csrf: String,
}

/// Authenticates a decoded sign-in form and starts a new session.
///
/// Success requires a matching login CSRF cookie, a username that normalizes
/// to an existing account, and a password within the byte limit that matches
/// the stored hash. On success, the handler
/// commits a new session and removes any session named by the prior cookie in
/// the same transaction, issues a fresh session cookie, clears the login CSRF
/// cookie, and redirects to `/upload`.
///
/// Returns a refreshed form with 403 for invalid CSRF, 503 when no password
/// verification slot is available, or 401 for rejected credentials.
///
/// # Errors
///
/// Propagates failures from database access, password verification or its
/// background task, and token generation.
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

/// The required CSRF string decoded from a sign-out form.
///
/// The value is untrusted until [`logout`] matches it to the active session.
#[derive(Deserialize)]
struct LogoutForm {
    csrf: String,
}

/// Ends the browser's active session if the decoded form carries matching CSRF.
///
/// Redirects to `/login` without changing cookies when there is no active
/// session. Returns 403 without deleting the session on CSRF mismatch. On
/// success, deletes the session, expires its cookie, and redirects to `/login`.
///
/// # Errors
///
/// Propagates database lookup or deletion failures.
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

/// Deletes the session matching the hash of the raw token using `executor`.
///
/// The executor must have access to the migrated sessions table. Success means
/// the statement completed, even if no row matched; the caller remains
/// responsible for committing any enclosing transaction.
///
/// # Errors
///
/// Propagates database execution failures.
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

/// Renders the direct-upload and sign-out forms for an active session.
///
/// Uses the session's username and encoded CSRF token. Redirects to `/login`
/// when the request does not identify an active session.
///
/// # Errors
///
/// Propagates lookup failures and rejects a stored CSRF token of the wrong length.
async fn upload_page(
    State(state): State<AppState>,
    jar: CookieJar,
    Query(page): Query<SharePage>,
) -> WebResult<Response> {
    let Some(session) = state.session(&jar).await? else {
        return Ok(Redirect::to("/login").into_response());
    };
    let csrf: Token = session
        .csrf_token
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid stored CSRF token length"))?;
    let (files, next) = state
        .uploads
        .owned_shares(&state.pool, session.user_id, page.before)
        .await
        .map_err(|_| anyhow::anyhow!("loading owned share links failed"))?;
    Ok(pages::upload(&session.username, &auth::encode_token(&csrf), &files, next).into_response())
}

/// Optional exclusive file ID for the next owner management page.
#[derive(Deserialize)]
struct SharePage {
    before: Option<i64>,
}

/// Redirects a valid bearer link to storage without exposing it in logs.
async fn shared_file(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Response, UploadError> {
    match state.uploads.download(&state.pool, &token).await? {
        Some(location) => Ok((StatusCode::FOUND, [(header::LOCATION, location)]).into_response()),
        None => Ok((
            StatusCode::NOT_FOUND,
            pages::error(
                "File unavailable",
                "This link is invalid or no longer active.",
            ),
        )
            .into_response()),
    }
}

/// Revokes a ready link only for its authenticated, CSRF-verified owner.
async fn revoke_share(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, UploadError> {
    let owner = upload_owner(&state, &jar, &headers).await?;
    if !Uploads::revoke(&state.pool, owner, id).await? {
        return Err(UploadError::Client(
            StatusCode::NOT_FOUND,
            "File not found.",
        ));
    }
    Ok(Json(serde_json::json!({ "share_active": false })))
}

/// Creates or replays an upload for the authenticated, CSRF-verified owner.
async fn create_upload(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(input): Json<CreateUpload>,
) -> Result<Json<CreatedUpload>, UploadError> {
    let owner = upload_owner(&state, &jar, &headers).await?;
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    Ok(Json(
        state.uploads.create(&state.pool, owner, key, input).await?,
    ))
}

/// Completes an owner-scoped upload or returns its persisted verified metadata.
async fn complete_upload(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    jar: CookieJar,
    headers: HeaderMap,
) -> Result<Json<CompletedUpload>, UploadError> {
    let owner = upload_owner(&state, &jar, &headers).await?;
    Ok(Json(state.uploads.complete(&state.pool, owner, id).await?))
}

/// Returns the session owner only when the request presents that session's CSRF token.
async fn upload_owner(
    state: &AppState,
    jar: &CookieJar,
    headers: &HeaderMap,
) -> Result<i64, UploadError> {
    let session = state
        .session(jar)
        .await
        .map_err(|error| error.0)?
        .ok_or(UploadError::Client(
            StatusCode::UNAUTHORIZED,
            "Sign in to upload files.",
        ))?;
    if !headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| auth::csrf_matches(&session.csrf_token, value))
    {
        return Err(UploadError::Client(
            StatusCode::FORBIDDEN,
            "Invalid CSRF token. Reload the page and try again.",
        ));
    }
    Ok(session.user_id)
}

type WebResult<T> = Result<T, WebError>;

/// An internal handler failure retaining the underlying error for server logs.
///
/// Its HTTP representation is always a generic 500 page without the error details.
struct WebError(anyhow::Error);

impl From<anyhow::Error> for WebError {
    /// Wraps the internal error without discarding its context.
    fn from(error: anyhow::Error) -> Self {
        Self(error)
    }
}

impl From<sqlx::Error> for WebError {
    /// Wraps a database error as an internal handler failure for logging.
    fn from(error: sqlx::Error) -> Self {
        Self(error.into())
    }
}

impl IntoResponse for WebError {
    /// Logs the internal error and returns a generic HTTP 500 HTML response.
    fn into_response(self) -> Response {
        tracing::error!(error = %self.0, "request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            pages::error("Something went wrong", "Please try again shortly."),
        )
            .into_response()
    }
}
