mod auth;
mod config;
mod web;

use std::{env, time::Duration};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions};
use tracing_subscriber::EnvFilter;

use crate::config::{ServeConfig, setting};

static MIGRATOR: Migrator = sqlx::migrate!();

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

#[tokio::main]
async fn main() -> Result<()> {
    let Cli { command } = Cli::parse();
    let filter = EnvFilter::try_new(setting("RUST_LOG", "info")?).context("invalid RUST_LOG")?;
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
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

async fn serve(config: ServeConfig, pool: PgPool) -> Result<()> {
    let shutdown = shutdown_signal().context("installing shutdown signal handlers")?;
    let app = web::router(web::AppState::new(pool.clone(), config.browser)?);
    let listener = tokio::net::TcpListener::bind(config.bind_addr).await?;
    tracing::info!(address = %listener.local_addr()?, secure_cookies = config.browser.secure, "listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    pool.close().await;
    tracing::info!("shutdown complete");
    Ok(())
}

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
