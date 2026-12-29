use std::collections::HashMap;
use std::env;
use std::fmt;
use std::fs;
use std::net::IpAddr;
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};

/// ESPN's team slug and id for the New York Knicks.
pub const TEAM_SLUG: &str = "ny";
pub const TEAM_ID: u32 = 18;

/// Shorter than this, the 5 tries a minute an address gets are all that keeps a guesser out.
const MIN_SECRET_LENGTH: usize = 16;

/// Whether `host` names this machine only.
pub fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub struct Config {
    pub database_url: String,
    /// 127.0.0.1 keeps the server off the network.
    pub host: String,
    pub port: u16,
    pub sync_interval_minutes: u64,
    /// What `POST /api/sync` must present; `None` turns that route off.
    pub sync_secret: Option<String>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("database_url", &"<redacted>")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("sync_interval_minutes", &self.sync_interval_minutes)
            .field(
                "sync_secret",
                &self.sync_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl Config {
    /// Reads the environment, falling back to `.env` in the current directory.
    /// A variable that is already set wins over the file, and an empty one
    /// counts as unset.
    pub fn load() -> Result<Self> {
        let file = match fs::read_to_string(".env") {
            Ok(text) => parse_env_file(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error).context("reading .env"),
        };
        let get = |name: &str| {
            env::var(name)
                .ok()
                .or_else(|| file.get(name).cloned())
                .filter(|v| !v.is_empty())
        };

        Ok(Self {
            database_url: get("DATABASE_URL").ok_or_else(|| {
                anyhow!("Missing environment variable DATABASE_URL. See .env.example.")
            })?,
            host: get("HOST").unwrap_or_else(|| "127.0.0.1".into()),
            port: parse_or("PORT", get("PORT"), 3000)?,
            sync_interval_minutes: parse_or(
                "SYNC_INTERVAL_MINUTES",
                get("SYNC_INTERVAL_MINUTES"),
                60,
            )?,
            sync_secret: validate_secret(get("SYNC_SECRET"))?,
        })
    }
}

fn validate_secret(secret: Option<String>) -> Result<Option<String>> {
    if let Some(ref value) = secret
        && value.len() < MIN_SECRET_LENGTH
    {
        bail!(
            "SYNC_SECRET must be at least {MIN_SECRET_LENGTH} characters. See .env.example for a way to generate one."
        );
    }
    Ok(secret)
}

fn parse_or<T: FromStr>(name: &str, value: Option<String>, default: T) -> Result<T> {
    match value {
        None => Ok(default),
        Some(text) => text
            .trim()
            .parse()
            .map_err(|_| anyhow!("{name} must be a whole number, got {text:?}")),
    }
}

/// `KEY=value` lines; blank lines and `#` comments are skipped, an optional
/// `export ` prefix and matching quotes around the value are removed.
fn parse_env_file(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            let unquoted = ['"', '\'']
                .iter()
                .find_map(|q| value.strip_prefix(*q).and_then(|v| v.strip_suffix(*q)))
                .unwrap_or(value);
            Some((key.trim().to_string(), unquoted.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{is_loopback, parse_env_file, validate_secret};

    #[test]
    fn parses_env_lines() {
        let vars = parse_env_file(
            "# note\n\nDATABASE_URL=mysql://a:b@h:1/db\nexport HOST = \"0.0.0.0\"\nEMPTY=\nPORT='4000'\n",
        );
        assert_eq!(vars["DATABASE_URL"], "mysql://a:b@h:1/db");
        assert_eq!(vars["HOST"], "0.0.0.0");
        assert_eq!(vars["EMPTY"], "");
        assert_eq!(vars["PORT"], "4000");
        assert_eq!(vars.len(), 4);
    }

    #[test]
    fn refuses_short_sync_secret() {
        assert!(validate_secret(None).unwrap().is_none());
        assert!(validate_secret(Some("s3cret".into())).is_err());
        assert!(validate_secret(Some("0123456789abcde".into())).is_err());
        assert_eq!(
            validate_secret(Some("0123456789abcdef".into())).unwrap(),
            Some("0123456789abcdef".into())
        );
    }

    #[test]
    fn only_loopback_hosts_pass() {
        for host in ["localhost", "127.0.0.1", "127.8.9.10", "::1"] {
            assert!(is_loopback(host), "{host}");
        }
        for host in ["0.0.0.0", "192.168.1.5", "::", "example.com"] {
            assert!(!is_loopback(host), "{host}");
        }
    }

    #[test]
    fn debug_redacts_secrets() {
        let cfg = super::Config {
            database_url: "mysql://knicks:super-secret-db-pass@127.0.0.1:3307/knicks".into(),
            host: "127.0.0.1".into(),
            port: 3000,
            sync_interval_minutes: 60,
            sync_secret: Some("super-secret-sync-token".into()),
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("super-secret-db-pass"));
        assert!(!rendered.contains("super-secret-sync-token"));
        assert!(rendered.contains("127.0.0.1"));
        assert!(rendered.contains("<redacted>"));
    }
}
