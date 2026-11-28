# File Storage

A single Rust binary serves an Axum/Tokio web app and provides database migration and account creation commands. The HTML is rendered on the server and requires no JavaScript.

## Run locally

Install stable Rust and start a PostgreSQL server. Create a local database, for example with `createdb -h localhost -U postgres file_storage`. Set the following in PowerShell and substitute your local database credentials.

```powershell
$env:DATABASE_URL = 'postgres://postgres:your-local-password@127.0.0.1:5432/file_storage'
$env:APP_ENV = 'development'
cargo run --locked -- migrate
cargo run --locked -- create-user testuser
cargo run --locked -- serve
```

In a POSIX shell, use `export DATABASE_URL='...'` and `export APP_ENV=development`. The user command prompts for a password twice without echoing it. Choose a password of at least 12 characters. Open `http://127.0.0.1:3000/login` and sign in as `testuser` to reach the upload page. Usernames are case-insensitive ASCII.

## Run behind an HTTPS load balancer

Build with `cargo build --locked --release` and deploy the same binary to both VMs. Run `data-storage migrate` once against the shared PostgreSQL database with a role that can apply the schema, then start `data-storage serve` on each VM. Run `data-storage create-user <username>` against that database to provision the first account.

Terminate public TLS at the load balancer, route traffic to a private app listener, redirect public HTTP to HTTPS, and use `GET /healthz` for instance health checks. The endpoint returns HTTP 200 while the HTTP server is accepting requests and does not query PostgreSQL. Give the process time to drain connections on SIGTERM or Ctrl+C. Both VMs use the same public hostname and database. Sticky sessions are unnecessary.

| Setting | Default | Effect |
| --- | --- | --- |
| `DATABASE_URL` | Required | PostgreSQL URL. Use `sslmode=verify-full` and a trusted CA for production. |
| `APP_ENV` | `production` | Uses secure cookies in production. `development` permits local HTTP on a loopback bind. |
| `APP_BIND` | `127.0.0.1:3000` | HTTP listener address. Set it to the address the load balancer can reach. |
| `APP_DB_MAX_CONNECTIONS` | `10` | Maximum PostgreSQL connections per running process. |
| `APP_SESSION_TTL_SECONDS` | `28800` | Fixed session lifetime between 60 seconds and seven days. |
| `RUST_LOG` | `info` | Filter for structured JSON logs. |

Passwords use salted Argon2id hashes. PostgreSQL stores a digest of each random session token, the session's CSRF token, and its expiry. The browser receives a host-only, HTTP-only, SameSite=Lax cookie. Production cookies also use Secure and the `__Host-` prefix. Sign-in has its own cookie-backed CSRF token, and sign-out checks the session's CSRF token before deleting the shared session. Expired sessions are rejected on read. A database maintenance job can remove them with `DELETE FROM sessions WHERE expires_at <= now()`.

The upload page currently requires a valid session and shows the signed-in account. The file schema tracks ownership, storage keys, upload expiry, verification, lifecycle status, and share revocation. Uploading bytes and serving share links require a future shared object storage integration.

## Checks

```text
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked postgres_sessions_work_across_replicas -- --ignored
```

Run the last command with `DATABASE_URL` set to a disposable PostgreSQL server and a role that can create databases. SQLx applies the embedded migrations to a fresh test database. The test signs in through one router and uses or revokes that session through a second router with an independent connection pool.
