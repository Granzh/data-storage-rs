use maud::{DOCTYPE, Markup, html};

use crate::{auth, uploads::OwnedShare};

/// Wraps pre-rendered `content` in a complete HTML document with an escaped
/// title, the shared stylesheet, and the site header.
///
/// `content` is inserted as markup, so it must already be safe to render.
fn layout(title: &str, content: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " | File Storage" }
                link rel="stylesheet" href="/app.css";
            }
            body {
                header class="site-header" {
                    a href="/" { "File Storage" }
                }
                main { (content) }
            }
        }
    }
}

/// Renders the sign-in page with a hidden CSRF field and an optional error alert.
///
/// Supply the encoded token from the matching login cookie for a usable form.
/// The token and error text are escaped, not validated.
pub fn login(csrf: &str, error: Option<&str>, registered: bool) -> Markup {
    layout(
        "Sign in",
        html! {
            h1 { "Sign in" }
            @if let Some(message) = error {
                p class="error" role="alert" { (message) }
            }
            @if registered {
                p role="status" { "Account created. You can now sign in." }
            }
            form method="post" action="/login" {
                input type="hidden" name="csrf" value=(csrf);
                label for="username" { "Username" }
                input #username name="username" autocomplete="username" maxlength="64" required;
                label for="password" { "Password" }
                input #password type="password" name="password" autocomplete="current-password" required;
                button type="submit" { "Sign in" }
            }
            p { a href="/register" { "Create an account" } }
        },
    )
}

/// Renders a registration form without echoing any submitted field values.
pub fn register(csrf: &str, error: Option<&str>) -> Markup {
    layout(
        if error.is_some() {
            "Registration error"
        } else {
            "Create an account"
        },
        html! {
            h1 { "Create an account" }
            @if let Some(message) = error {
                p class="error" role="alert" { (message) }
            }
            form method="post" action="/register" {
                input type="hidden" name="csrf" value=(csrf);
                label for="username" { "Username" }
                input #username name="username" autocomplete="username" maxlength="64"
                    aria-describedby="username-help" required;
                small #username-help { (auth::USERNAME_REQUIREMENTS) }
                label for="password" { "Password" }
                input #password type="password" name="password" autocomplete="new-password"
                    aria-describedby="password-help" required;
                small #password-help {
                    "Use at least " (auth::MIN_PASSWORD_CHARS) " characters and at most "
                    (auth::MAX_PASSWORD_BYTES) " UTF-8 bytes."
                }
                label for="confirmation" { "Confirm password" }
                input #confirmation type="password" name="confirmation" autocomplete="new-password" required;
                button type="submit" { "Create account" }
            }
            p { a href="/login" { "Sign in" } }
        },
    )
}

/// Renders the signed-in account, direct-upload controls, and sign-out form.
///
/// Supply the username and encoded CSRF token for the active session. Both
/// values are escaped. The upload script sends the bytes directly to storage.
pub fn upload(username: &str, csrf: &str, files: &[OwnedShare], next: Option<i64>) -> Markup {
    layout(
        "Upload files",
        html! {
            div class="account" {
                span { "Signed in as " strong { (username) } }
                form method="post" action="/logout" {
                    input type="hidden" name="csrf" value=(csrf);
                    button type="submit" class="secondary" { "Sign out" }
                }
            }
            h1 { "Upload files" }
            form #upload-form {
                input type="hidden" name="csrf" value=(csrf);
                label for="upload-file" { "File" }
                input #upload-file type="file" required disabled;
                button #upload-submit type="submit" disabled { "Upload" }
                button #upload-reset.secondary type="button" hidden { "Start over" }
                progress #upload-progress max="100" value="0" aria-label="Upload progress" {}
                p #upload-status role="status" {}
            }
            noscript { p { "Enable JavaScript to upload files directly to storage." } }
            section {
                h2 { "Your files" }
                ul #share-list {
                    @for file in files {
                        li data-file-id=(file.id) {
                            strong { (file.filename) }
                            @if let Some(url) = &file.url {
                                div {
                                    a href=(url) rel="noreferrer" { "Open share link" }
                                    " "
                                    button.secondary type="button" data-share-action="copy" { "Copy link" }
                                    " "
                                    button.secondary type="button" data-share-action="revoke" { "Revoke link" }
                                }
                            } @else {
                                p { "Link revoked" }
                            }
                        }
                    }
                }
                p #share-status role="status" {}
                @if let Some(before) = next {
                    a href=(format!("/upload?before={before}")) { "Older files" }
                }
            }
            script src="/upload.js" type="module" {}
        },
    )
}

/// Renders a complete error page with the title and message escaped as text
/// and a link back to `/`. The caller sets the HTTP status separately.
pub fn error(title: &str, message: &str) -> Markup {
    layout(
        title,
        html! {
            h1 { (title) }
            p { (message) }
            a href="/" { "Return to File Storage" }
        },
    )
}
