//! Request and connection rates: a token bucket per key (a token's holder, a client address). A key may spend
//! `rate` a second, and up to a second's worth at once; past that it is told how long to wait.
//!
//! - HTTP requests, per token (the agent, the server's token, the admin token): CHRONOS_RATE_LIMIT a second (100).
//!   Over it, 429 with `Retry-After`.
//! - New connections, per client address, both ports together: CHRONOS_CONN_RATE a second (20). Over it, HTTP's 503
//!   and Postgres's 53300, as for a connection past the cap.
//!
//! - Cancel requests, per client address (this machine's too, since a guess from here is a guess all the same):
//!   CHRONOS_CANCEL_RATE a second (10), and ten times that for all other addresses together (this machine's aren't
//!   in that count, so a flood from elsewhere can't stop them). Over it, the request is
//!   dropped unread, as one with a wrong secret: the secret is 32 random bits (as Postgres's before 17), so at 10 a
//!   second one address needs years to guess a connection's.
//!
//! 0 turns any of them off. Clients on this machine (a loopback address) aren't limited: a local pool or test opens
//! connections as fast as it likes, as it may reach the database's files anyway.
//! ponytail: the state is this process's alone; servers behind one balancer each count their own.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Past this many keys, those whose buckets are full again are forgotten.
const KEPT: usize = 10_000;

pub struct Bucket<K> {
    /// what a key may spend a second (and at once); 0: no limit
    rate: f64,
    keys: Mutex<HashMap<K, (f64, Instant)>>,
}

impl<K: Hash + Eq + Clone> Bucket<K> {
    pub fn new(rate: u32) -> Bucket<K> {
        Bucket { rate: f64::from(rate), keys: Mutex::new(HashMap::new()) }
    }

    /// One more for `key` at `now`: Ok, or how long until it may.
    pub fn take_at(&self, key: &K, now: Instant) -> Result<(), Duration> {
        if self.rate <= 0.0 {
            return Ok(());
        }
        let mut keys = self.keys.lock().unwrap_or_else(|p| p.into_inner());
        if keys.len() >= KEPT {
            let rate = self.rate;
            keys.retain(|_, (left, at)| *left + now.saturating_duration_since(*at).as_secs_f64() * rate < rate);
        }
        let (left, at) = keys.entry(key.clone()).or_insert((self.rate, now));
        *left = (*left + now.saturating_duration_since(*at).as_secs_f64() * self.rate).min(self.rate);
        *at = now;
        if *left >= 1.0 {
            *left -= 1.0;
            return Ok(());
        }
        Err(Duration::from_secs_f64((1.0 - *left) / self.rate))
    }

    pub fn take(&self, key: &K) -> Result<(), Duration> {
        self.take_at(key, Instant::now())
    }
}

/// Whether a client at `peer` is limited: none on this machine, nor one whose address isn't known.
pub fn limited(peer: Option<IpAddr>) -> bool {
    match peer {
        Some(IpAddr::V4(a)) => !a.is_loopback(),
        Some(IpAddr::V6(a)) => !a.is_loopback() && a.to_ipv4_mapped().is_none_or(|v4| !v4.is_loopback()),
        None => false,
    }
}

static REQUESTS: LazyLock<Bucket<String>> = LazyLock::new(|| Bucket::new(crate::http::env("CHRONOS_RATE_LIMIT", 100)));
static CONNECTIONS: LazyLock<Bucket<IpAddr>> = LazyLock::new(|| Bucket::new(crate::http::env("CHRONOS_CONN_RATE", 20)));

static CANCELS: LazyLock<Bucket<Option<IpAddr>>> =
    LazyLock::new(|| Bucket::new(crate::http::env("CHRONOS_CANCEL_RATE", 10)));
static ALL_CANCELS: LazyLock<Bucket<()>> =
    LazyLock::new(|| Bucket::new(crate::http::env("CHRONOS_CANCEL_RATE", 10u32).saturating_mul(10)));

/// A cancel request from `peer`: whether it is looked at (see the module's notes). One from this machine counts
/// against its own address only: a remote flood of them must not stop a local client's cancels.
pub fn cancel(peer: Option<IpAddr>) -> bool {
    cancel_in(&CANCELS, &ALL_CANCELS, peer)
}

fn cancel_in(each: &Bucket<Option<IpAddr>>, all: &Bucket<()>, peer: Option<IpAddr>) -> bool {
    each.take(&peer.map(address_key)).is_ok() && (!limited(peer) || all.take(&()).is_ok())
}

/// The address a client is counted under: an IPv6 address's /64 (a client is handed a /64 at least, and would
/// otherwise get a fresh count from each of its 2^64 addresses), an IPv4 address as itself, also when it comes as an
/// IPv4-mapped IPv6 one. (As `backoff` counts failed logins.)
pub fn address_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(std::net::Ipv6Addr::from(u128::from(v6) & !((1u128 << 64) - 1))),
        },
        v4 => v4,
    }
}

/// One HTTP request by the holder of token `who` (a name for it, never the token itself) from `peer`: Ok, or how
/// many whole seconds to wait (`Retry-After`).
pub fn request(who: &str, peer: Option<IpAddr>) -> Result<(), u64> {
    if !limited(peer) {
        return Ok(());
    }
    REQUESTS.take(&who.to_string()).map_err(|d| d.as_secs_f64().ceil().max(1.0) as u64)
}

/// A new connection from `peer`, on either port: whether it may be served.
pub fn connection(peer: Option<IpAddr>) -> bool {
    match peer {
        Some(ip) if limited(peer) => CONNECTIONS.take(&address_key(ip)).is_ok(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_spends_its_rate_a_second_and_waits_past_it() {
        let b = Bucket::new(10);
        let t = Instant::now();
        for _ in 0..10 {
            assert!(b.take_at(&"a", t).is_ok());
        }
        let wait = b.take_at(&"a", t).unwrap_err();
        assert!(wait > Duration::ZERO && wait <= Duration::from_millis(100), "{wait:?}");
        // another key has its own
        assert!(b.take_at(&"b", t).is_ok());
        // a tenth of a second later, one more
        assert!(b.take_at(&"a", t + Duration::from_millis(100)).is_ok());
        assert!(b.take_at(&"a", t + Duration::from_millis(100)).is_err());
        // a second later, a whole second's worth again, no more
        let later = t + Duration::from_secs(5);
        for _ in 0..10 {
            assert!(b.take_at(&"a", later).is_ok());
        }
        assert!(b.take_at(&"a", later).is_err());
    }

    #[test]
    fn zero_is_no_limit() {
        let b = Bucket::new(0);
        let t = Instant::now();
        assert!((0..10_000).all(|_| b.take_at(&1, t).is_ok()));
    }

    #[test]
    fn full_buckets_are_forgotten_past_the_kept_keys() {
        let b = Bucket::new(5);
        let t = Instant::now();
        for k in 0..KEPT {
            b.take_at(&k, t).unwrap();
        }
        b.take_at(&KEPT, t + Duration::from_secs(10)).unwrap();
        assert_eq!(b.keys.lock().unwrap().len(), 1, "the others are full again, so forgotten");
    }

    #[test]
    fn an_address_sends_only_so_many_cancel_requests_a_second() {
        // (the default, 10, unless CHRONOS_CANCEL_RATE is set for the test run)
        if std::env::var_os("CHRONOS_CANCEL_RATE").is_some() {
            return;
        }
        let one = Some("198.51.100.4".parse().unwrap());
        let sent = (0..30).filter(|_| cancel(one)).count();
        assert!((10..=11).contains(&sent), "{sent} of 30 looked at");
        // another address has its own
        assert!(cancel(Some("198.51.100.5".parse().unwrap())));
    }

    #[test]
    fn an_ipv6_clients_addresses_count_as_its_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff:ffff:ffff:ffff".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(address_key(a), address_key(b));
        assert_ne!(address_key(a), address_key(other));
        assert_eq!(address_key(a), "2001:db8:1:2::".parse::<IpAddr>().unwrap());
        // IPv4, and IPv4 as IPv6, as themselves
        let v4: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(address_key(v4), v4);
        assert_eq!(address_key("::ffff:203.0.113.9".parse().unwrap()), v4);
        // connections: one /64 shares one bucket (the default, 20 a second, unless CHRONOS_CONN_RATE is set)
        if std::env::var_os("CHRONOS_CONN_RATE").is_none() {
            let n = (0..60u16)
                .filter(|i| connection(Some(IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 9, 9, *i, 0, 0, 1)))))
                .count();
            assert!(n <= 21, "{n} of 60 from one /64 let in");
        }
    }

    #[test]
    fn cancels_from_this_machine_are_not_in_the_shared_count() {
        let (each, all) = (Bucket::new(10), Bucket::new(100));
        // empty the shared bucket from many addresses
        for i in 0..=255u8 {
            cancel_in(&each, &all, Some(IpAddr::V4(std::net::Ipv4Addr::new(198, 18, 7, i))));
        }
        assert!(!cancel_in(&each, &all, Some("198.18.8.1".parse().unwrap())), "the shared count is spent");
        for local in ["127.0.0.1", "::1"] {
            assert!(cancel_in(&each, &all, Some(local.parse().unwrap())), "{local}'s cancel is still looked at");
        }
        // an IPv6 client's /64 is one address
        let n = (0..30u16)
            .map(|i| IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 5, 5, i, 0, 0, 1)))
            .filter(|ip| cancel_in(&each, &Bucket::new(0), Some(*ip)))
            .count();
        assert!((10..=11).contains(&n), "{n} of 30 from one /64 looked at");
    }

    #[test]
    fn clients_on_this_machine_are_not_limited() {
        for ip in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(!limited(Some(ip.parse().unwrap())), "{ip}");
        }
        assert!(!limited(None));
        for ip in ["10.0.0.5", "203.0.113.9", "2001:db8::1"] {
            assert!(limited(Some(ip.parse().unwrap())), "{ip}");
        }
    }
}
