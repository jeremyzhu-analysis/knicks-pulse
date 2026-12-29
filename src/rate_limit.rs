//! Per-address request rate limiting and proxy-aware client IP extraction.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

/// Window length for every rate limit.
pub const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Where one address stands in its minute.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub limit: u32,
    pub remaining: u32,
    /// Seconds until the minute ends, rounded up.
    pub reset: u64,
    pub exceeded: bool,
}

/// At most `max` requests per address in a minute that starts with the
/// address's first request.
#[derive(Debug)]
pub struct RateLimit {
    max: u32,
    /// Start of the running minute and the requests counted in it.
    hits: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl RateLimit {
    /// Above this many addresses, the ones whose minute has ended are dropped.
    const PRUNE_ABOVE: usize = 5000;

    pub fn new(max: u32) -> Self {
        Self {
            max,
            hits: Mutex::new(HashMap::new()),
        }
    }

    /// Counts a request from `address`.
    pub fn hit(&self, address: IpAddr, now: Instant) -> Budget {
        let mut hits = self
            .hits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if hits.len() > Self::PRUNE_ABOVE {
            hits.retain(|_, (started, _)| now.duration_since(*started) < RATE_WINDOW);
        }
        let (started, count) = hits.entry(address).or_insert((now, 0));
        if now.duration_since(*started) >= RATE_WINDOW {
            (*started, *count) = (now, 0);
        }
        *count = count.saturating_add(1);
        let left = RATE_WINDOW.saturating_sub(now.duration_since(*started));
        let reset = u64::try_from(left.as_millis().div_ceil(1000)).unwrap_or(u64::MAX);
        Budget {
            limit: self.max,
            remaining: self.max.saturating_sub(*count),
            reset,
            exceeded: *count > self.max,
        }
    }
}

/// The visitor's address. A tunnel or reverse proxy on this machine connects
/// from loopback and names the visitor in X-Forwarded-For; only then is that
/// header believed, read from the right until the first address that isn't
/// this machine's. An entry the visitor wrote themselves sits further left.
pub fn client_address(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let forwarded = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .rev();
    let mut address = peer.to_canonical();
    for entry in forwarded {
        if !address.is_loopback() {
            break;
        }
        match entry.parse::<IpAddr>() {
            Ok(next) => address = next.to_canonical(),
            Err(_) => break,
        }
    }
    address
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_minute_starts_a_new_budget() {
        let limit = RateLimit::new(2);
        let address: IpAddr = "203.0.113.1".parse().unwrap();
        let start = Instant::now();
        assert!(!limit.hit(address, start).exceeded);
        assert!(!limit.hit(address, start).exceeded);
        let third = limit.hit(address, start + Duration::from_millis(59_500));
        assert!(third.exceeded);
        assert_eq!(third.reset, 1);
        assert!(!limit.hit(address, start + RATE_WINDOW).exceeded);
    }

    #[test]
    fn the_forwarded_header_counts_only_from_loopback() {
        let address = |peer: &str, forwarded: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", forwarded.parse().unwrap());
            client_address(peer.parse().unwrap(), &headers).to_string()
        };
        assert_eq!(address("127.0.0.1", "10.9.9.9, 203.0.113.1"), "203.0.113.1");
        assert_eq!(address("::1", "203.0.113.1, 127.0.0.1"), "203.0.113.1");
        assert_eq!(address("::ffff:127.0.0.1", "203.0.113.1"), "203.0.113.1");
        assert_eq!(address("198.51.100.7", "203.0.113.1"), "198.51.100.7");
        assert_eq!(address("127.0.0.1", "127.0.0.1"), "127.0.0.1");
    }
}
