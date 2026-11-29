mod auth;
mod config;
mod uploads;
mod web;

use std::{env, time::Duration};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions};
use tracing_subscriber::{EnvFilter, Layer, filter::filter_fn, prelude::*};

use crate::config::{ServeConfig, setting};

static MIGRATOR: Migrator = sqlx::migrate!();

/// Parsed CLI arguments selecting exactly one supported subcommand.
///
/// Parsing requires a username argument for `create-user`; username and
/// environment validation happen when the selected command runs.
#[derive(Parser)]
#[command(about = "File sharing application")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the HTTP server.
    Serve,
    /// Apply the embedded PostgreSQL migrations.
    Migrate,
    /// Create a user and read their password from the terminal.
    CreateUser { username: String },
}

/// Parses the command line, initializes JSON logging, and runs the selected command.
///
/// `RUST_LOG` must be a valid filter if set and defaults to `info`. Clap handles
/// help and argument errors by exiting before command execution.
///
/// # Errors
///
/// Returns configuration or command failures. Success means the command
/// completed, including graceful shutdown for `serve`.
#[tokio::main]
async fn main() -> Result<()> {
    let Cli { command } = Cli::parse();
    // SQLx's verify-ca verifier uses the process default. The AWS SDK and
    // SQLx enable different providers, so Rustls cannot choose automatically.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("failed to install the Rustls ring crypto provider"))?;

    let filter = EnvFilter::try_new(setting("RUST_LOG", "info")?).context("invalid RUST_LOG")?;
    tracing_subscriber::registry()
        .with(filter)
        // SDK and transport diagnostics can contain signed request URLs.
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_filter(filter_fn(|meta| {
                    meta.target() == "data_storage" || meta.target().starts_with("data_storage::")
                })),
        )
        .init();

    match command {
        Command::Serve => serve(ServeConfig::from_env()?, connect().await?).await,
        Command::Migrate => {
            let pool = connect().await?;
            MIGRATOR.run(&pool).await.context("applying migrations")?;
            tracing::info!("migrations applied");
            Ok(())
        }
        Command::CreateUser { username } => create_user(&username).await,
    }
}

/// Opens a PostgreSQL pool using `DATABASE_URL` and a five-second acquire timeout.
///
/// `APP_DB_MAX_CONNECTIONS` must be a positive `u32` if set and defaults to 10.
/// The pool has established an initial connection on success; this does not
/// apply migrations.
///
/// # Errors
///
/// Returns an error for missing or invalid configuration or a failed connection.
async fn connect() -> Result<PgPool> {
    let database_url = env::var("DATABASE_URL").context("DATABASE_URL is required")?;
    let max_connections = setting("APP_DB_MAX_CONNECTIONS", "10")?
        .parse::<u32>()
        .context("APP_DB_MAX_CONNECTIONS must be an integer")?;
    ensure!(
        max_connections > 0,
        "APP_DB_MAX_CONNECTIONS must be positive"
    );
    PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&database_url)
        .await
        .context("connecting to PostgreSQL")
}

/// Creates a user in the migrated PostgreSQL database and prints their normalized name.
///
/// The username must satisfy [`auth::normalize_username`]. The password and
/// confirmation are read from the terminal and must match. The password must
/// contain at least 12 Unicode scalar values and no more than
/// [`auth::MAX_PASSWORD_BYTES`] UTF-8 bytes. On success, the database stores the
/// normalized username and a salted password hash, not the plaintext password.
///
/// # Errors
///
/// Returns an error for invalid input, terminal or hashing failures, an
/// existing username, or a database failure.
async fn create_user(username: &str) -> Result<()> {
    let username = auth::normalize_username(username).context(
        "username must be 1 to 64 ASCII letters, digits, periods, underscores, or hyphens",
    )?;
    let password = rpassword::prompt_password("Password (at least 12 characters): ")?;
    ensure!(
        password.chars().count() >= 12 && password.len() <= auth::MAX_PASSWORD_BYTES,
        "password must be at least 12 characters and at most {} bytes",
        auth::MAX_PASSWORD_BYTES
    );
    let confirmation = rpassword::prompt_password("Confirm password: ")?;
    ensure!(password == confirmation, "passwords do not match");
    let hash = auth::hash_password(password.as_bytes())?;
    let pool = connect().await?;
    let result = sqlx::query("INSERT INTO users (username, password_hash) VALUES ($1, $2)")
        .bind(&username)
        .bind(hash)
        .execute(&pool)
        .await;
    match result {
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
            anyhow::bail!("username already exists");
        }
        other => other.context("creating user")?,
    };
    println!("Created user {username}");
    Ok(())
}

/// Serves HTTP on the configured address using a pool for the migrated database.
///
/// Pass validated server settings; this function does not apply migrations.
/// On successful shutdown, HTTP connections have drained and the pool is closed.
///
/// # Errors
///
/// Returns an error if shutdown-handler setup, application initialization,
/// listener setup, or serving fails.
async fn serve(config: ServeConfig, pool: PgPool) -> Result<()> {
    let shutdown = shutdown_signal().context("installing shutdown signal handlers")?;
    let uploads = uploads::Uploads::from_env(config.browser.secure).await?;
    let app = web::router(web::AppState::new(
        pool.clone(),
        config.browser,
        uploads.clone(),
    )?);
    let listener = tokio::net::TcpListener::bind(config.bind_addr).await?;
    tracing::info!(address = %listener.local_addr()?, secure_cookies = config.browser.secure, "listening");
    let cleanup = tokio::spawn(uploads.cleanup_loop(pool.clone()));
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await;
    cleanup.abort();
    let _ = cleanup.await;
    pool.close().await;
    served?;
    tracing::info!("shutdown complete");
    Ok(())
}

/// Prepares a shutdown future for a Tokio runtime with I/O enabled.
///
/// On Unix it waits for Ctrl+C or SIGTERM; on Windows it waits for Ctrl+C.
/// A Unix Ctrl+C listener error is logged and also completes the future.
///
/// # Errors
///
/// Returns an error if synchronous signal registration fails.
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(windows)]
    let mut interrupt = tokio::signal::windows::ctrl_c()?;

    Ok(async move {
        #[cfg(unix)]
        tokio::select! {
            result = interrupt => {
                if let Err(error) = result {
                    tracing::error!(%error, "handling interrupt");
                }
            }
            _ = terminate.recv() => {}
        }
        #[cfg(windows)]
        interrupt.recv().await;
        tracing::info!("draining HTTP connections");
    })
}
