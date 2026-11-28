use maud::{DOCTYPE, Markup, html};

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

pub fn login(csrf: &str, error: Option<&str>) -> Markup {
    layout(
        "Sign in",
        html! {
            h1 { "Sign in" }
            @if let Some(message) = error {
                p class="error" role="alert" { (message) }
            }
            form method="post" action="/login" {
                input type="hidden" name="csrf" value=(csrf);
                label for="username" { "Username" }
                input #username name="username" autocomplete="username" maxlength="64" required;
                label for="password" { "Password" }
                input #password type="password" name="password" autocomplete="current-password" required;
                button type="submit" { "Sign in" }
            }
        },
    )
}

pub fn upload(username: &str, csrf: &str) -> Markup {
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
            p { "File uploads are currently unavailable." }
        },
    )
}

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
