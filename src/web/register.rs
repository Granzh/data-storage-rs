use axum::{
    Form,
    extract::{State, rejection::FormRejection},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::{AppState, CookieKind, WebResult, pages};
use crate::auth;

#[derive(Deserialize)]
pub(super) struct RegistrationForm {
    username: String,
    password: String,
    confirmation: String,
    #[serde(default)]
    csrf: String,
}

pub(super) async fn page(State(state): State<AppState>, jar: CookieJar) -> WebResult<Response> {
    if state.session(&jar).await?.is_some() {
        return Ok(Redirect::to("/upload").into_response());
    }
    render(&state, jar, StatusCode::OK, None)
}

pub(super) async fn submit(
    State(state): State<AppState>,
    jar: CookieJar,
    form: Result<Form<RegistrationForm>, FormRejection>,
) -> WebResult<Response> {
    let Form(form) = match form {
        Ok(form) => form,
        Err(error) => {
            let status = error.status();
            let message = if status == StatusCode::PAYLOAD_TOO_LARGE {
                "The registration form is too large."
            } else {
                "Could not read the registration form. Check the fields and try again."
            };
            return render(&state, jar, status, Some(message));
        }
    };
    let csrf = state.browser.read_token(&jar, CookieKind::RegisterCsrf);
    if !csrf.is_some_and(|token| auth::csrf_matches(&token, &form.csrf)) {
        return render(
            &state,
            jar,
            StatusCode::FORBIDDEN,
            Some("This registration form has expired. Try again."),
        );
    }
    if state.session(&jar).await?.is_some() {
        return Ok(Redirect::to("/upload").into_response());
    }

    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    let Some(username) = auth::normalize_username(&form.username) else {
        return render(&state, jar, invalid, Some(auth::USERNAME_REQUIREMENTS));
    };
    if let Err(error) = auth::validate_new_password(&form.password) {
        return render(&state, jar, invalid, Some(&error));
    }
    if form.password != form.confirmation {
        return render(&state, jar, invalid, Some("Passwords do not match."));
    }

    let Ok(slot) = state.password_slots.clone().try_acquire_owned() else {
        return render(
            &state,
            jar,
            StatusCode::SERVICE_UNAVAILABLE,
            Some("Registration is busy. Try again shortly."),
        );
    };
    let password = form.password;
    let hash = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        auth::hash_password(password.as_bytes())
    })
    .await
    .map_err(anyhow::Error::from)??;
    if !auth::insert_user(&state.pool, &username, &hash).await? {
        return render(
            &state,
            jar,
            StatusCode::CONFLICT,
            Some("Username is unavailable."),
        );
    }

    // This cookie carries only a one-time notice, never credentials or a session.
    let mut notice = state
        .browser
        .cookie(CookieKind::RegistrationNotice, "1".into());
    notice.set_max_age(time::Duration::minutes(1));
    let jar = jar
        .add(notice)
        .add(state.browser.clear_cookie(CookieKind::RegisterCsrf));
    Ok((jar, Redirect::to("/login")).into_response())
}

fn render(
    state: &AppState,
    jar: CookieJar,
    status: StatusCode,
    error: Option<&str>,
) -> WebResult<Response> {
    let (jar, csrf) = state.browser.form_token(jar, CookieKind::RegisterCsrf)?;
    Ok((jar, (status, pages::register(&csrf, error))).into_response())
}
