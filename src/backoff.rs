//! Failed logins, for both servers (the Postgres port, the HTTP API and the Studio's sign-in), counted per client
//! address and per role or agent name: after `FREE` wrong passwords or tokens (CHRONOS_LOGIN_FREE_TRIES changes how
//! many) under either, the next try waits, a wait that doubles with each further failure up to `CAP`, so guessing a
//! token is slow however many connections, or addresses, it takes. A login counts from the moment it begins under
//! its address, so connections opened at once don't each get a free try before any has failed; one that succeeds
//! gives its place back. Under a name only failures count: anyone may open logins for a name, and a few left hanging
//! before their proof would otherwise lock its own client out without one wrong guess. Failures are forgotten `FORGET` after the last one (not when a login succeeds: a client holding one good
//! credential could otherwise go on guessing others at full speed). In memory only: a restart forgets them.
//!
//! A role's count means many addresses guessing its password slow its own logins too, for at most `CAP` a try, and
//! only past the free tries.
//!
//!   try ─> `begin(ip, name)`: Err(left) ─> refused at once (Postgres 28P01, HTTP 429), saying how long
//!          Ok(attempt) ─> the login's own check ─> wrong: `attempt.failed()`; right: dropped

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Wrong tries an address gets before it must wait: CHRONOS_LOGIN_FREE_TRIES, else `FREE`.
static FREE_TRIES: LazyLock<u32> = LazyLock::new(|| crate::http::env("CHRONOS_LOGIN_FREE_TRIES", FREE));
const FREE: u32 = 10;
/// The first wait, which doubles with each failure after it.
const FIRST: Duration = Duration::from_secs(1);
/// The longest wait.
const CAP: Duration = Duration::from_secs(60);
/// An address's failures are forgotten this long after its last one.
const FORGET: Duration = Duration::from_secs(15 * 60);
/// The addresses kept at most: past it, those quiet longest go first.
const MOST: usize = 65_536;

/// What failures are counted under: a client's address (see `key`), or the role or agent name a login was for, so
/// many addresses guessing one role's password share its count too.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Key {
    Addr(IpAddr),
    Name(String),
}

/// Per key: the failures counted, when the last one was, and the logins under way now.
#[derive(Clone, Copy)]
struct Count {
    fails: u32,
    last: Instant,
    in_flight: u32,
}

static FAILS: LazyLock<Mutex<HashMap<Key, Count>>> = LazyLock::new(Default::default);
/// Told whenever a login under way ends, for those waiting their turn behind it (see `begin`).
static ENDED: Condvar = Condvar::new();
/// How long a login waits for its turn behind logins under way before it is refused.
const PATIENCE: Duration = Duration::from_secs(10);

/// How long a key waits after `n` failures.
fn delay(n: u32) -> Duration {
    after(n, *FREE_TRIES)
}

/// How long a key waits after `n` failures when `free` are free.
fn after(n: u32, free: u32) -> Duration {
    match n.saturating_sub(free) {
        0 => Duration::ZERO,
        k => FIRST.saturating_mul(1u32 << (k - 1).min(16)).min(CAP),
    }
}

/// The address failures are counted under: an IPv6 address's /64 (one client is handed a /64 at least, and would
/// otherwise get a fresh budget from each of its 2^64 addresses), an IPv4 address as itself, also when it comes as
/// an IPv4-mapped IPv6 one.
fn key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(std::net::Ipv6Addr::from(u128::from(v6) & !((1u128 << 64) - 1))),
        },
        v4 => v4,
    }
}

/// The keys a login from `ip` for `name` is counted under.
fn keys(ip: Option<IpAddr>, name: Option<&str>) -> Vec<Key> {
    ip.map(|ip| Key::Addr(key(ip))).into_iter().chain(name.map(|n| Key::Name(n.to_string()))).collect()
}

/// The wait left for a key at `now` for its failures (forgotten `FORGET` after the last).
fn left(c: &Count, now: Instant) -> Duration {
    (c.last + delay(fails(c, now))).saturating_duration_since(now)
}

fn fails(c: &Count, now: Instant) -> u32 {
    if now.duration_since(c.last) >= FORGET { 0 } else { c.fails }
}

/// Whether a key's logins under way already fill what its failures leave free: one more might be one guess too
/// many, so it waits for its turn (one of them ends) instead of going ahead. A pool opening many connections at once
/// with the right password is let through as each before it succeeds; many guesses at once take their turns. With
/// none under way it is never full: past the free tries, the wait (`left`) is what holds a login back, and once it
/// is over the next one goes. A name is never full: anyone may open logins for it without a credential, so only its
/// failures hold it back (guesses at once from one address still take that address's turns).
fn full(k: &Key, c: &Count, now: Instant) -> bool {
    matches!(k, Key::Addr(_)) && c.in_flight > 0 && fails(c, now).saturating_add(c.in_flight) > *FREE_TRIES
}

/// Keeps the table under `MOST` keys before `k` is added: those quiet longest go first, never one with a login
/// under way.
fn room(m: &mut HashMap<Key, Count>, k: &Key, now: Instant) {
    if m.len() < MOST || m.contains_key(k) {
        return;
    }
    m.retain(|_, c| c.in_flight > 0 || now.duration_since(c.last) < FORGET);
    if m.len() >= MOST {
        // (still full: the quieter half goes)
        let mut ages: Vec<Instant> = m.values().map(|c| c.last).collect();
        ages.sort();
        let cut = ages[ages.len() / 2];
        m.retain(|_, c| c.in_flight > 0 || c.last > cut);
    }
}

/// A login under way, counted from the moment it began: `failed` if its password or token was wrong; dropped
/// otherwise (it succeeded, or the client went away), which gives its place back.
pub struct Attempt {
    keys: Vec<Key>,
}

/// A login from `ip` for role or agent `name` (None where the credential names nobody, as a bearer token): Ok while
/// neither the address nor the name must wait, else how long the longer wait is. Counts it as under way at once;
/// where those under way already fill the free tries, waits for its turn (at most `PATIENCE`).
pub fn begin(ip: Option<IpAddr>, name: Option<&str>) -> Result<Attempt, Duration> {
    begin_at(ip, name, Instant::now(), PATIENCE)
}

fn begin_at(ip: Option<IpAddr>, name: Option<&str>, now: Instant, patience: Duration) -> Result<Attempt, Duration> {
    let keys = keys(ip, name);
    let deadline = now + patience;
    let mut m = FAILS.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        let t = Instant::now().max(now);
        let wait = keys.iter().filter_map(|k| m.get(k)).map(|c| left(c, t)).max().unwrap_or_default();
        if !wait.is_zero() {
            return Err(wait);
        }
        if !keys.iter().any(|k| m.get(k).is_some_and(|c| full(k, c, t))) {
            break;
        }
        // its turn comes when one under way ends; past its patience, it is told to come back in a while
        let rest = deadline.saturating_duration_since(Instant::now());
        if rest.is_zero() {
            return Err(FIRST);
        }
        m = ENDED.wait_timeout(m, rest).unwrap_or_else(|p| p.into_inner()).0;
    }
    let t = Instant::now().max(now);
    for k in &keys {
        room(&mut m, k, t);
        let quiet = t.checked_sub(FORGET).unwrap_or(t);
        let c = m.entry(k.clone()).or_insert(Count { fails: 0, last: quiet, in_flight: 0 });
        c.in_flight += 1;
    }
    Ok(Attempt { keys })
}

impl Attempt {
    /// Its password or token was wrong: a failure for its address and its name.
    pub fn failed(self) {
        self.failed_at(Instant::now());
    }

    fn failed_at(mut self, now: Instant) {
        let mut m = FAILS.lock().unwrap_or_else(|p| p.into_inner());
        for k in std::mem::take(&mut self.keys) {
            if let Some(c) = m.get_mut(&k) {
                c.in_flight = c.in_flight.saturating_sub(1);
                c.fails = if now.duration_since(c.last) >= FORGET { 1 } else { c.fails.saturating_add(1) };
                c.last = now;
            }
        }
        ENDED.notify_all();
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        let mut m = FAILS.lock().unwrap_or_else(|p| p.into_inner());
        for k in &self.keys {
            if let Some(c) = m.get_mut(k) {
                c.in_flight = c.in_flight.saturating_sub(1);
            }
        }
        ENDED.notify_all();
    }
}

/// `Attempt::failed` for a login that may not be counted (a trusted one): a no-op on None.
pub fn failed(a: &mut Option<Attempt>) {
    if let Some(a) = a.take() {
        a.failed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn past_the_free_tries_a_login_goes_once_its_wait_is_over() {
        let ip: IpAddr = "198.51.100.77".parse().unwrap();
        let t = Instant::now();
        for _ in 0..=*FREE_TRIES {
            begin_at(Some(ip), None, t, Duration::ZERO).unwrap().failed_at(t);
        }
        assert!(begin_at(Some(ip), None, t, Duration::ZERO).is_err(), "one past the free tries: it waits");
        // the wait over, and nothing under way: it goes at once (not held for a turn nobody will give back)
        let later = t + FIRST + Duration::from_millis(10);
        let a = begin_at(Some(ip), None, later, Duration::ZERO).expect("its turn");
        // a second at once, while the first is under way, waits its turn
        assert!(begin_at(Some(ip), None, later, Duration::ZERO).is_err());
        drop(a);
    }

    #[test]
    fn an_ipv6_clients_addresses_share_one_count() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff:1:2:3".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(key(a), key(b));
        assert_ne!(key(a), key(other));
        let mapped: IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        assert_eq!(key(mapped), "192.0.2.7".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn waits_double_after_the_free_tries_up_to_the_cap() {
        let delay = |n| after(n, FREE);
        assert_eq!((0..=FREE).map(delay).max(), Some(Duration::ZERO));
        assert_eq!(delay(FREE + 1), FIRST);
        assert_eq!(delay(FREE + 2), FIRST * 2);
        assert_eq!(delay(FREE + 3), FIRST * 4);
        assert_eq!(delay(FREE + 40), CAP);
        assert_eq!(delay(u32::MAX), CAP);
        if *FREE_TRIES != FREE {
            return; // (CHRONOS_LOGIN_FREE_TRIES is set)
        }
        let ip: Option<IpAddr> = Some("192.0.2.7".parse().unwrap());
        for _ in 0..FREE {
            begin(ip, None).unwrap().failed();
        }
        let ok = begin(ip, None).expect("the free tries");
        ok.failed();
        assert!(begin(ip, None).is_err_and(|w| w <= FIRST && !w.is_zero()));
        assert!(begin(Some("192.0.2.8".parse().unwrap()), None).is_ok(), "per address");
        assert!(begin(None, None).is_ok());
    }

    #[test]
    fn logins_opened_at_once_count_before_they_fail() {
        if *FREE_TRIES != FREE {
            return;
        }
        let ip: Option<IpAddr> = Some("192.0.2.20".parse().unwrap());
        let now = Instant::now();
        // 20 at once, none answered yet: only the free tries (and the one past them, as before) go ahead
        let held: Vec<Attempt> = (0..20).filter_map(|_| begin_at(ip, None, now, Duration::ZERO).ok()).collect();
        assert_eq!(held.len(), FREE as usize + 1);
        // they fail: the address waits
        for a in held {
            a.failed_at(now);
        }
        assert!(begin_at(ip, None, now, Duration::ZERO).is_err());
        // a login that succeeds gives its place back
        let ip2: Option<IpAddr> = Some("192.0.2.21".parse().unwrap());
        for _ in 0..50 {
            drop(begin_at(ip2, None, now, Duration::ZERO).unwrap());
        }
        assert!(begin_at(ip2, None, now, Duration::ZERO).is_ok(), "successes never count");
    }

    #[test]
    fn many_addresses_guessing_one_role_share_its_count() {
        if *FREE_TRIES != FREE {
            return;
        }
        let now = Instant::now();
        for i in 0..=FREE {
            let ip: Option<IpAddr> = Some(format!("198.51.100.{}", i + 1).parse().unwrap());
            begin_at(ip, Some("alice-359"), now, Duration::ZERO).unwrap().failed_at(now);
        }
        // a new address, the same role: waits
        let fresh: Option<IpAddr> = Some("203.0.113.99".parse().unwrap());
        assert!(begin_at(fresh, Some("alice-359"), now, Duration::ZERO).is_err());
        // another role from it doesn't
        assert!(begin_at(fresh, Some("bob-359"), now, Duration::ZERO).is_ok());
        // and its failures are forgotten in time
        assert!(begin_at(fresh, Some("alice-359"), now + FORGET, Duration::ZERO).is_ok());
    }

    #[test]
    fn logins_left_hanging_for_a_name_dont_lock_it_out() {
        if *FREE_TRIES != FREE {
            return;
        }
        let now = Instant::now();
        // many addresses open logins for one name and never send a proof
        let ip = |s: String| -> Option<IpAddr> { Some(s.parse().unwrap()) };
        let held: Vec<Attempt> = (0..3 * FREE)
            .filter_map(|i| begin_at(ip(format!("198.51.100.{}", 100 + i)), Some("carol-m15"), now, Duration::ZERO).ok())
            .collect();
        assert_eq!(held.len(), 3 * FREE as usize, "a name isn't held for logins under way");
        // the name's own client still logs in
        assert!(begin_at(ip("203.0.113.15".into()), Some("carol-m15"), now, Duration::ZERO).is_ok());
        // one address still takes turns for its own logins under way
        let one = ip("192.0.2.150".into());
        let mine: Vec<Attempt> =
            (0..20).filter_map(|i| begin_at(one, Some(&format!("dave-m15-{i}")), now, Duration::ZERO).ok()).collect();
        assert_eq!(mine.len(), FREE as usize + 1);
        drop(held);
    }
}
