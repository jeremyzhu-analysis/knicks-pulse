//! `knicks tunnel`: a Cloudflare quick tunnel to the server `knicks serve`
//! started with the same `.env`. cloudflared prints the trycloudflare.com
//! address.

use std::net::IpAddr;
use std::os::unix::process::CommandExt;
use std::process::Command;

use anyhow::{Result, anyhow, bail};

use crate::config::Config;

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The address cloudflared forwards to.
fn origin(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// Becomes cloudflared, so Ctrl-C and the exit status are its own. `args` go
/// to cloudflared as they are. Returns only when it couldn't start.
pub fn run(config: &Config, args: &[String]) -> Result<()> {
    if !is_loopback(&config.host) {
        // Listening on the network as well would leave a way in that skips Cloudflare.
        bail!(
            "HOST is {}; set it to 127.0.0.1 before opening a tunnel.",
            config.host
        );
    }
    if config.sync_secret.is_none() {
        eprintln!(
            "SYNC_SECRET is empty: visitors can read the site, and \"Check for new games\" is off."
        );
    }
    let error = Command::new("cloudflared")
        .args(["tunnel", "--url", &origin(&config.host, config.port)])
        .args(args)
        .exec();
    Err(if error.kind() == std::io::ErrorKind::NotFound {
        anyhow!(
            "cloudflared isn't installed or not on the PATH. See the README, section Sharing through a Cloudflare tunnel."
        )
    } else {
        anyhow!(error).context("starting cloudflared")
    })
}

#[cfg(test)]
mod tests {
    use super::{is_loopback, origin};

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
    fn brackets_an_ipv6_host() {
        assert_eq!(origin("127.0.0.1", 3000), "http://127.0.0.1:3000");
        assert_eq!(origin("::1", 3000), "http://[::1]:3000");
    }
}
