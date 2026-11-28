use std::{env, net::SocketAddr};

use anyhow::{Context, Result, bail};

#[derive(Clone, Copy)]
pub struct BrowserConfig {
    pub secure: bool,
    pub session_ttl_seconds: i32,
}

pub struct ServeConfig {
    pub bind_addr: SocketAddr,
    pub browser: BrowserConfig,
}

impl ServeConfig {
    pub fn from_env() -> Result<Self> {
        let secure = match setting("APP_ENV", "production")?.as_str() {
            "production" => true,
            "development" => false,
            _ => bail!("APP_ENV must be production or development"),
        };
        let bind_addr: SocketAddr = setting("APP_BIND", "127.0.0.1:3000")?
            .parse()
            .context("APP_BIND must be a socket address")?;
        if !secure && !bind_addr.ip().is_loopback() {
            bail!("development mode requires a loopback APP_BIND");
        }
        let session_ttl_seconds = setting("APP_SESSION_TTL_SECONDS", "28800")?
            .parse()
            .context("APP_SESSION_TTL_SECONDS must be an integer")?;
        if !(60..=604800).contains(&session_ttl_seconds) {
            bail!("APP_SESSION_TTL_SECONDS must be between 60 and 604800");
        }
        Ok(Self {
            bind_addr,
            browser: BrowserConfig {
                secure,
                session_ttl_seconds,
            },
        })
    }
}

pub fn setting(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).with_context(|| format!("reading {name}")),
    }
}
