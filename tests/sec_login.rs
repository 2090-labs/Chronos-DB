//! Logins over the Postgres port, from the 2026-11-30 bug hunt: a SCRAM verifier given already made has a bounded
//! iteration count (one with four billion took an hour of a core to check, each time), `scram_iterations` makes
//! none past that bound, and an expired agent no longer logs in. Role and agent names start `sec_`. (The name's
//! count of logins under way, M15, is `backoff`'s unit test: every client here comes from one address.)

use crate::common;

use postgres::{Client, Config, NoTls};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    dir: PathBuf,
    pg: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start(name: &str, args: &[&str]) -> Server {
    let dir = std::env::temp_dir().join(format!("chronos-sec-login-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chronos"));
    cmd.arg("serve").arg(dir.join("db")).args(args);
    let s = common::serve(&mut cmd, true);
    Server { child: s.child, dir, pg: s.pg }
}

fn connect(port: u16, user: &str, password: Option<&str>) -> Result<Client, postgres::Error> {
    let mut c = Config::new();
    c.host("127.0.0.1").port(port).user(user).dbname("main");
    if let Some(p) = password {
        c.password(p);
    }
    c.connect(NoTls)
}

fn code(e: &postgres::Error) -> Option<String> {
    e.code().map(|c| c.code().to_string())
}

/// M3: a role may set its own password to a verifier, but only with at most 10,000,000 iterations (22023 else), and
/// it is refused at once, never hashed; `scram_iterations` past the bound makes a verifier of 10,000,000.
#[test]
fn a_given_verifiers_iteration_count_is_bounded() {
    let s = start("iterations", &[]);
    let mut admin = connect(s.pg, "tester", None).unwrap();
    admin.batch_execute("drop role if exists sec_m3; create role sec_m3 login password 'x'").unwrap();
    let mut me = connect(s.pg, "sec_m3", Some("x")).unwrap();
    // a client-made verifier (4096 iterations) is kept as given
    let good = postgres_protocol::password::scram_sha_256(b"cheshire");
    me.batch_execute(&format!("alter role sec_m3 password '{good}'")).unwrap();
    connect(s.pg, "sec_m3", Some("cheshire")).unwrap();
    let (head, keys) = good.strip_prefix("SCRAM-SHA-256$4096:").unwrap().split_once('$').unwrap();
    for n in ["4294967295", "10000001"] {
        let began = Instant::now();
        let e = me.batch_execute(&format!("alter role sec_m3 password 'SCRAM-SHA-256${n}:{head}${keys}'")).unwrap_err();
        assert_eq!(code(&e).as_deref(), Some("22023"), "{n}: {e}");
        assert!(began.elapsed() < Duration::from_secs(2), "{n}: refused before any hashing");
        let e = admin.batch_execute(&format!("create role sec_m3_{n} password 'SCRAM-SHA-256${n}:{head}${keys}'"));
        assert_eq!(e.map_err(|e| code(&e)).unwrap_err().as_deref(), Some("22023"), "{n}: CREATE ROLE too");
    }
    // the password is still the one it set
    connect(s.pg, "sec_m3", Some("cheshire")).unwrap();
    // scram_iterations as high as Postgres takes it: the verifier made has the bound's
    me.batch_execute("set scram_iterations = 2147483647; alter role sec_m3 password 'y'").unwrap();
    let kept: String = admin
        .query_one("select split_part(rolpassword, ':', 1) from pg_authid where rolname = 'sec_m3'", &[])
        .unwrap()
        .get(0);
    assert_eq!(kept, "SCRAM-SHA-256$10000000");
    admin.batch_execute("drop role sec_m3").unwrap();
}

/// An agent past its valid_for no longer logs in over the Postgres port: its SCRAM exchange is doomed (28P01), as a
/// disabled agent's is, rather than logging in and having every statement refused.
#[test]
fn an_expired_agent_does_not_log_in() {
    let s = start("expired", &["--token", "s3cret-s3cret-s3cret-s3cret", "--unsafe"]);
    let mut admin = connect(s.pg, "admin", Some("s3cret-s3cret-s3cret-s3cret")).unwrap();
    let token: String = admin.query_one("create agent sec_exp", &[]).unwrap().get("token");
    connect(s.pg, "sec_exp", Some(&token)).unwrap();
    admin.batch_execute("alter agent sec_exp set (valid_for = '1 second')").unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let e = connect(s.pg, "sec_exp", Some(&token)).err().expect("refused");
    assert_eq!(code(&e).as_deref(), Some("28P01"), "{e}");
    // given more time, it logs in again
    admin.batch_execute("alter agent sec_exp set (valid_for = 0)").unwrap();
    connect(s.pg, "sec_exp", Some(&token)).unwrap();
}

/// The authentication request a login for `user` is answered with: 5 for MD5, 10 for SASL (SCRAM).
fn auth_request(port: u16, user: &str) -> i32 {
    use std::io::{Read, Write};
    let mut b = 196608i32.to_be_bytes().to_vec();
    for s in ["user", user, "database", "main"] {
        b.extend(s.as_bytes());
        b.push(0);
    }
    b.push(0);
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(&[((b.len() + 4) as i32).to_be_bytes().to_vec(), b].concat()).unwrap();
    let mut head = [0u8; 9];
    s.read_exact(&mut head).unwrap();
    assert_eq!(head[0], b'R', "an authentication request");
    i32::from_be_bytes(head[5..9].try_into().unwrap())
}

/// With `md5_logins = off`, a role kept with an MD5 hash is asked for SCRAM, as a name that is no role is, and is
/// refused the same way (28P01), so the method no longer tells that an MD5 role of that name exists; a SCRAM role
/// still logs in. On (the default) it logs in with MD5, as before.
#[test]
fn md5_logins_off_hides_md5_roles() {
    let s = start("md5", &["--token", "s3cret-s3cret-s3cret-s3cret", "--unsafe"]);
    let p = s.pg;
    let mut admin = connect(p, "admin", Some("s3cret-s3cret-s3cret-s3cret")).unwrap();
    let md5 = postgres_protocol::password::md5(b"march", "sec_hare");
    admin.batch_execute(&format!("create role sec_hare login password '{md5}'")).unwrap();
    admin.batch_execute("create role sec_alice login password 'wonderland'").unwrap();
    let on: String = admin.query_one("show md5_logins", &[]).unwrap().get(0);
    assert_eq!(on, "on");
    assert_eq!(auth_request(p, "sec_hare"), 5);
    connect(p, "sec_hare", Some("march")).unwrap();

    admin.batch_execute("alter system set md5_logins = off").unwrap();
    let off: String = admin.query_one("show md5_logins", &[]).unwrap().get(0);
    assert_eq!(off, "off");
    assert_eq!(auth_request(p, "sec_hare"), 10, "SCRAM, as every other name");
    assert_eq!(auth_request(p, "sec_nobody"), 10);
    let refused = |user: &str, pw: &str| {
        let e = connect(p, user, Some(pw)).err().expect("refused");
        let d = e.as_db_error().expect("a server error");
        (d.code().code().to_string(), d.message().replace(user, "<user>"))
    };
    assert_eq!(refused("sec_hare", "march"), refused("sec_nobody", "march"), "refused as an unknown name");
    assert_eq!(refused("sec_hare", "march").0, "28P01");
    let mut alice = connect(p, "sec_alice", Some("wonderland")).unwrap();
    let me: String = alice.query_one("select current_user::text", &[]).unwrap().get(0);
    assert_eq!(me, "sec_alice");
    // a new password, kept as SCRAM, logs it in again
    admin.batch_execute("alter role sec_hare password 'march'").unwrap();
    connect(p, "sec_hare", Some("march")).unwrap();
}
