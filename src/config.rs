use std::{env, net::SocketAddr};

use anyhow::{Context, Result, bail};

/// Cookie and session settings shared by the HTTP handlers.
///
/// [`ServeConfig::from_env`] ensures the TTL is 60 to 604,800 seconds inclusive
/// and disables secure cookies only in development mode. The public fields
/// allow callers constructing this directly to bypass those checks.
#[derive(Clone, Copy)]
pub struct BrowserConfig {
    pub secure: bool,
    pub session_ttl_seconds: i32,
}

/// The HTTP listener address and browser settings for a server instance.
///
/// [`Self::from_env`] requires loopback when secure cookies are disabled unless
/// explicitly opted into a private development network, and validates the TTL.
pub struct ServeConfig {
    pub bind_addr: SocketAddr,
    pub browser: BrowserConfig,
}

impl ServeConfig {
    /// Loads HTTP settings from the environment, using defaults for unset variables.
    ///
    /// `APP_ENV` defaults to `production` (secure cookies) and also accepts
    /// `development` (insecure cookies). `APP_BIND` must be a socket address
    /// and defaults to `127.0.0.1:3000`. `APP_SESSION_TTL_SECONDS` must be an
    /// integer from 60 through 604800 and defaults to 28800.
    ///
    /// # Errors
    ///
    /// Rejects non-Unicode or invalid settings, including a non-loopback bind
    /// address in development mode.
    pub fn from_env() -> Result<Self> {
        let secure = match setting("APP_ENV", "production")?.as_str() {
            "production" => true,
            "development" => false,
            _ => bail!("APP_ENV must be production or development"),
        };
        let bind_addr: SocketAddr = setting("APP_BIND", "127.0.0.1:3000")?
            .parse()
            .context("APP_BIND must be a socket address")?;
        if !secure
            && !bind_addr.ip().is_loopback()
            && setting("APP_DEV_ALLOW_NON_LOOPBACK", "false")? != "true"
        {
            bail!(
                "development mode requires a loopback APP_BIND unless APP_DEV_ALLOW_NON_LOOPBACK=true"
            );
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

/// Reads the named environment variable as Unicode.
///
/// Returns an owned copy of `default` only when the variable is absent; an
/// explicitly empty value is preserved.
///
/// # Errors
///
/// Returns an error if the value is not valid Unicode.
pub fn setting(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).with_context(|| format!("reading {name}")),
    }
}
