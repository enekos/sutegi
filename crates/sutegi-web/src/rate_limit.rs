//! Per-client token buckets: the [`rate_limit`] middleware and the ops-guard
//! failure throttle share one bounded store keyed by a normalised client IP.
use crate::{Request, Response, text};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Default cap on tracked clients per limiter.
const DEFAULT_MAX_CLIENTS: usize = 10_000;

/// The client a bucket belongs to. IPv6 is keyed by its /64 — one subscriber
/// usually owns a whole /64, so per-address buckets would let a single host
/// mint 2^64 fresh quotas. IPv4-mapped IPv6 collapses to the IPv4 address.
pub(crate) fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & !u128::from(u64::MAX))),
        },
    }
}

/// The socket peer's IP, if the server recorded a parseable one.
pub(crate) fn peer_addr(req: &Request) -> Option<IpAddr> {
    let peer = req.peer.as_deref()?;
    peer.parse::<SocketAddr>()
        .map(|a| a.ip())
        .or_else(|_| peer.parse::<IpAddr>())
        .ok()
}

/// A bounded map of token buckets. Memory is capped at `max_clients`: when a
/// new client arrives at the cap, buckets that have refilled completely are
/// dropped first (forgetting a full bucket changes nothing), and only if none
/// has does the least recently seen client lose its bucket.
pub(crate) struct Buckets {
    state: Mutex<HashMap<IpAddr, Bucket>>,
    capacity: f64,
    refill_per_sec: f64,
    max_clients: usize,
}

#[derive(Clone, Copy)]
struct Bucket {
    tokens: f64,
    seen: Instant,
}

impl Buckets {
    pub(crate) fn new(max_requests: u32, per: Duration, max_clients: usize) -> Buckets {
        let capacity = f64::from(max_requests);
        let refill_per_sec = if per.as_secs_f64() > 0.0 {
            capacity / per.as_secs_f64()
        } else {
            capacity
        };
        Buckets {
            state: Mutex::new(HashMap::new()),
            capacity,
            refill_per_sec,
            max_clients: max_clients.max(1),
        }
    }

    /// Tokens `client` holds right now, without spending or tracking it.
    pub(crate) fn has_token(&self, client: IpAddr) -> bool {
        let now = Instant::now();
        // Bucket arithmetic cannot be left half-updated: recover from poison.
        let map = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(&client)
            .is_none_or(|b| self.refilled(b, now) >= 1.0)
    }

    /// Spend one token for `client`; `false` when it has none left.
    pub(crate) fn take(&self, client: IpAddr) -> bool {
        let now = Instant::now();
        let mut map = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !map.contains_key(&client) && map.len() >= self.max_clients {
            self.evict(&mut map, now);
        }
        let bucket = map.entry(client).or_insert(Bucket {
            tokens: self.capacity,
            seen: now,
        });
        bucket.tokens = self.refilled(bucket, now);
        bucket.seen = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn refilled(&self, bucket: &Bucket, now: Instant) -> f64 {
        let elapsed = now.duration_since(bucket.seen).as_secs_f64();
        (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity)
    }

    fn evict(&self, map: &mut HashMap<IpAddr, Bucket>, now: Instant) {
        map.retain(|_, b| self.refilled(b, now) < self.capacity);
        if map.len() < self.max_clients {
            return;
        }
        if let Some(oldest) = map.iter().min_by_key(|(_, b)| b.seen).map(|(k, _)| *k) {
            map.remove(&oldest);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// An IP network (`10.0.0.0/8`, `::1/128`, or a bare address).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl Cidr {
    fn parse(s: &str) -> Option<Cidr> {
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p.parse::<u8>().ok()?)),
            None => (s, None),
        };
        let net: IpAddr = addr.trim().parse().ok()?;
        let max = if net.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        (prefix <= max).then_some(Cidr { net, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.net, ip.to_canonical()) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                n.to_bits() & mask == a.to_bits() & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                n.to_bits() & mask == a.to_bits() & mask
            }
            _ => false,
        }
    }
}

/// A per-client-IP token-bucket rate limiter, configured before it is turned
/// into a middleware with [`RateLimit::middleware`]. [`rate_limit`] is the
/// default configuration.
///
/// Clients are keyed by the socket peer's IP (IPv6 by its /64). Behind a
/// reverse proxy every request shares the proxy's address, so list the
/// proxies with [`trust_proxies`](RateLimit::trust_proxies): only a request
/// whose peer is one of them has its client taken from `X-Forwarded-For` —
/// the right-most hop that is *not* a trusted proxy, i.e. the address the
/// outermost proxy of yours actually saw. Hops further left were written by
/// the client and are never trusted.
pub struct RateLimit {
    max_requests: u32,
    per: Duration,
    max_clients: usize,
    proxies: Vec<Cidr>,
}

impl RateLimit {
    /// Allow bursts up to `max_requests`, refilling over `per`.
    pub fn new(max_requests: u32, per: Duration) -> RateLimit {
        RateLimit {
            max_requests,
            per,
            max_clients: DEFAULT_MAX_CLIENTS,
            proxies: Vec::new(),
        }
    }

    /// Cap on clients tracked at once (default 10 000). At the cap, fully
    /// refilled buckets are forgotten first, then the least recently seen.
    pub fn max_clients(mut self, n: usize) -> RateLimit {
        self.max_clients = n;
        self
    }

    /// Trust `X-Forwarded-For` from these peers: IPs or CIDRs such as
    /// `"10.0.0.0/8"` or `"::1"`. Default: none (the socket peer is the
    /// client).
    ///
    /// # Panics
    /// On an entry that is not an IP or CIDR — a configuration bug, caught
    /// when the app is built.
    pub fn trust_proxies<'a>(mut self, proxies: impl IntoIterator<Item = &'a str>) -> RateLimit {
        for p in proxies {
            let cidr = Cidr::parse(p)
                .unwrap_or_else(|| panic!("rate_limit: `{p}` is not an IP address or CIDR"));
            self.proxies.push(cidr);
        }
        self
    }

    fn trusted(&self, ip: IpAddr) -> bool {
        self.proxies.iter().any(|c| c.contains(ip))
    }

    /// The client this request is charged to (see the type docs).
    fn client(&self, req: &Request) -> IpAddr {
        let Some(mut client) = peer_addr(req) else {
            return IpAddr::V6(Ipv6Addr::UNSPECIFIED);
        };
        if self.trusted(client) {
            // Every X-Forwarded-For line, in order, read right to left.
            let hops = req
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("x-forwarded-for"))
                .flat_map(|(_, v)| v.split(','))
                .collect::<Vec<_>>();
            for hop in hops.iter().rev() {
                // A garbled hop ends the trusted chain: charge the last proxy
                // that vouched for it.
                let Ok(ip) = hop.trim().parse::<IpAddr>() else {
                    break;
                };
                client = ip;
                if !self.trusted(ip) {
                    break;
                }
            }
        }
        client_key(client)
    }

    /// The configured limiter as a pre-middleware: `None` to continue, a
    /// `429` with `retry-after` once the client's bucket is empty.
    pub fn middleware(self) -> impl Fn(&Request) -> Option<Response> + Send + Sync + 'static {
        let buckets = Arc::new(Buckets::new(self.max_requests, self.per, self.max_clients));
        move |req: &Request| {
            if buckets.take(self.client(req)) {
                None
            } else {
                Some(text(429, "429 Too Many Requests").with_header("retry-after", "1"))
            }
        }
    }
}

/// A per-client-IP token-bucket rate limiter (pre-middleware). Allows bursts up
/// to `max_requests`, refilling over `per`; returns `429` when exhausted. Keyed
/// by the socket peer; see [`RateLimit`] for proxies and the client cap.
pub fn rate_limit(
    max_requests: u32,
    per: Duration,
) -> impl Fn(&Request) -> Option<Response> + Send + Sync + 'static {
    RateLimit::new(max_requests, per).middleware()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Method;

    fn from(peer: &str, xff: &[&str]) -> Request {
        Request {
            method: Method::Get,
            path: "/".into(),
            query: String::new(),
            version: "HTTP/1.1".into(),
            headers: xff
                .iter()
                .map(|v| ("X-Forwarded-For".to_string(), (*v).to_string()))
                .collect(),
            body: Vec::new(),
            peer: Some(peer.into()),
        }
    }

    #[test]
    fn buckets_stay_bounded_under_many_clients() {
        let buckets = Buckets::new(1, Duration::from_secs(3600), 64);
        for i in 0..10_000u32 {
            assert!(buckets.take(IpAddr::V4(i.into())));
        }
        assert!(buckets.len() <= 64, "len {}", buckets.len());
    }

    #[test]
    fn full_buckets_are_evicted_before_active_ones() {
        let buckets = Buckets::new(2, Duration::from_millis(20), 2);
        let busy = IpAddr::V4([1, 1, 1, 1].into());
        let idle = IpAddr::V4([2, 2, 2, 2].into());
        assert!(buckets.take(idle));
        std::thread::sleep(Duration::from_millis(40)); // idle refills fully
        assert!(buckets.take(busy));
        assert!(buckets.take(busy));
        assert!(!buckets.take(busy));
        assert!(buckets.take(IpAddr::V4([3, 3, 3, 3].into())));
        // The exhausted client kept its (empty) bucket.
        let map = buckets.state.lock().unwrap();
        assert!(map.contains_key(&busy) && !map.contains_key(&idle));
    }

    #[test]
    fn ipv6_clients_share_their_64() {
        let rl = rate_limit(1, Duration::from_secs(60));
        assert!(rl(&from("[2001:db8:1:2::1]:443", &[])).is_none());
        let other = rl(&from("[2001:db8:1:2:ffff::9]:443", &[]));
        assert_eq!(other.map(|r| r.status), Some(429));
        assert!(rl(&from("[2001:db8:1:3::1]:443", &[])).is_none());
    }

    #[test]
    fn forwarded_for_is_ignored_unless_the_peer_is_trusted() {
        let rl = rate_limit(1, Duration::from_secs(60));
        assert!(rl(&from("9.9.9.9:1", &["1.1.1.1"])).is_none());
        // Spoofing a fresh XFF does not buy a fresh bucket.
        assert!(rl(&from("9.9.9.9:1", &["2.2.2.2"])).is_some());
    }

    #[test]
    fn trusted_proxy_charges_the_right_most_untrusted_hop() {
        let rl = RateLimit::new(1, Duration::from_secs(60))
            .trust_proxies(["10.0.0.0/8", "::1"])
            .middleware();
        // The client-written left-most hop is not trusted; 7.7.7.7 is what
        // our outer proxy (10.0.0.2) saw.
        assert!(rl(&from("10.0.0.1:5", &["6.6.6.6, 7.7.7.7", "10.0.0.2"])).is_none());
        assert!(rl(&from("10.0.0.1:5", &["5.5.5.5, 7.7.7.7"])).is_some());
        // A different real client behind the same proxy has its own bucket.
        assert!(rl(&from("[::1]:5", &["8.8.8.8"])).is_none());
    }

    #[test]
    #[should_panic(expected = "not an IP address or CIDR")]
    fn bad_proxy_cidr_is_a_build_time_panic() {
        let _ = RateLimit::new(1, Duration::from_secs(1)).trust_proxies(["10.0.0.0/33"]);
    }
}
