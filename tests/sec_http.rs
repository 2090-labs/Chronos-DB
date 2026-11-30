//! Security fixes on the HTTP port and the Studio (bug hunt of 2026-11-30): a health check without a token isn't a
//! known connection and isn't kept open; `/v1/backup` and Studio's import are refused on a hosted
//! `serve --studio-api`; a signed-in Studio role's `tables` needs CONNECT, as its `sql` does.

use crate::common;

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const ADMIN: &str = "ADMIN-ADMIN-ADMIN-ADMIN-7";
const SERVER: &str = "SERVER-SERVER-SERVER-SERVER-7";

struct Running(Child, PathBuf);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chronos-sec-http-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn serve(tag: &str, args: &[&str]) -> (Running, u16) {
    let dir = scratch(tag);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chronos"));
    cmd.args(["serve", dir.to_str().unwrap()]).args(args);
    let s = common::serve(&mut cmd, false);
    (Running(s.child, dir), s.http)
}

/// An HTTP/1.1 request (keep-alive unless it says otherwise) on `c`: (status, head, body).
fn ask(c: &mut TcpStream, method: &str, path: &str, headers: &str, body: &str) -> (u16, String, Value) {
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}Content-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    c.write_all(req.as_bytes()).unwrap();
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut head = String::new();
    loop {
        let mut line = String::new();
        assert!(r.read_line(&mut line).unwrap() > 0, "closed mid-reply: {head}");
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let len: usize = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
        .unwrap_or(0);
    let mut b = vec![0; len];
    r.read_exact(&mut b).unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn connect(port: u16) -> TcpStream {
    let c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    c
}

/// Whether the server closed `c` (EOF, or a reset).
fn closed(c: &mut TcpStream) -> bool {
    let mut b = [0u8; 1];
    matches!(c.read(&mut b), Ok(0) | Err(_))
}

/// M2: a health check without a token proves nobody: its connection closes after the reply, so it can't be held
/// open as a known one past the per-address limit. With the server's token, the connection stays open.
#[test]
fn a_health_check_without_a_token_is_not_kept_open() {
    let (_s, port) = serve("health", &["--token", SERVER, "--admin-token", ADMIN]);
    let mut c = connect(port);
    let (status, head, v) = ask(&mut c, "GET", "/v1/health", "", "");
    assert_eq!((status, v["ok"].as_bool()), (200, Some(true)), "{v}");
    assert!(head.to_ascii_lowercase().contains("connection: close"), "{head}");
    assert!(closed(&mut c), "the connection is closed after the one reply");
    // asked for keep-alive, the same
    let mut c = connect(port);
    let (status, head, _) = ask(&mut c, "GET", "/v1/health", "Connection: keep-alive\r\n", "");
    assert_eq!(status, 200);
    assert!(head.to_ascii_lowercase().contains("connection: close"), "{head}");
    assert!(closed(&mut c));
    // a token proved: kept open, and a second request is served on it
    let mut c = connect(port);
    let auth = format!("Authorization: Bearer {SERVER}\r\n");
    let (status, head, v) = ask(&mut c, "GET", "/v1/health", &auth, "");
    assert_eq!(status, 200, "{v}");
    assert!(head.to_ascii_lowercase().contains("connection: keep-alive"), "{head}");
    assert_eq!(ask(&mut c, "GET", "/v1/health", &auth, "").0, 200, "served again on the same connection");
}

/// L-5: on a hosted `serve --studio-api`, `/v1/backup` names a path on the server's machine and is refused, as SQL's
/// BACKUP is; nothing is written.
#[test]
fn backup_is_refused_under_the_studio_api() {
    let (_s, port) = serve("backup", &["--studio-api", "--admin-token", ADMIN]);
    let target = scratch("backup-target");
    let body = json!({ "to": target.to_str().unwrap() }).to_string();
    let auth = format!("Authorization: Bearer {ADMIN}\r\n");
    let (status, _, v) = ask(&mut connect(port), "POST", "/v1/backup", &auth, &body);
    assert_eq!(status, 403, "{v}");
    assert!(v["error"].as_str().unwrap_or_default().contains("path on the server"), "{v}");
    assert!(!target.exists(), "nothing was written");
}

/// L-7: on a hosted `serve --studio-api`, Studio's import refuses a host on the server's own network (loopback,
/// private, link-local), before connecting.
#[test]
fn the_hosted_studio_import_refuses_private_addresses() {
    let (_s, port) = serve("import", &["--studio-api", "--admin-token", ADMIN]);
    let auth = format!("Authorization: Bearer {ADMIN}\r\n");
    for host in ["127.0.0.1", "localhost", "10.0.0.1", "169.254.169.254", "::1", "fe80::1"] {
        let body = json!({ "host": host, "port": 5432, "user": "postgres", "password": "x" }).to_string();
        let (status, _, v) = ask(&mut connect(port), "POST", "/studio/api/import_postgres", &auth, &body);
        assert_eq!(status, 403, "{host}: {v}");
        assert!(v["error"].as_str().unwrap_or_default().contains("private"), "{host}: {v}");
    }
}

// ------------------------------------------------------------------ chronos studio --login

const ADMIN_PW: &str = "admin-pw-0777";

/// A folder with a superuser role `admin` that signs in with `ADMIN_PW`.
fn with_admin(tag: &str) -> PathBuf {
    let dir = scratch(tag);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("db");
    let sql = format!("create role admin login superuser password '{ADMIN_PW}';");
    let o = Command::new(env!("CARGO_BIN_EXE_chronos")).arg(&db).arg(&sql).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    db
}

/// `chronos studio <db> --login` on a free loopback port, once it listens.
fn studio_login(db: &Path) -> (Running, u16) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chronos"));
    cmd.args(["studio", db.to_str().unwrap(), "--login", "--no-open", "--port", "0"])
        .env("CHRONOS_LOGIN_FREE_TRIES", "1000000")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let running = Running(child, db.parent().unwrap().to_path_buf());
    loop {
        let mut line = String::new();
        assert!(err.read_line(&mut line).unwrap_or(0) > 0, "studio didn't start");
        if let Some(url) = line.trim().strip_prefix("chronos: studio on ") {
            let addr = url.split(' ').next().unwrap().trim_end_matches('/');
            let port = addr.rsplit(':').next().unwrap().parse().unwrap();
            std::thread::spawn(move || {
                let mut rest = String::new();
                let _ = err.read_to_string(&mut rest);
            });
            return (running, port);
        }
    }
}

/// A browser on a `--login` Studio, with the session cookie it was given.
struct Browser {
    port: u16,
    cookie: Option<String>,
}

impl Browser {
    fn call(&mut self, op: &str, args: Value) -> (u16, Value) {
        let p = self.port;
        let cookie = self.cookie.as_ref().map_or(String::new(), |c| format!("Cookie: chronos_studio={c}\r\n"));
        let mut c = connect(p);
        let req = format!(
            "POST /studio/api/{op} HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nOrigin: http://127.0.0.1:{p}\r\n{cookie}\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{args}",
            args.to_string().len()
        );
        c.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out);
        let (head, body) = out.split_once("\r\n\r\n").unwrap_or((&out, ""));
        if let Some(line) = head.lines().find(|l| l.to_ascii_lowercase().starts_with("set-cookie:")) {
            let pair = line.split_once(':').unwrap().1.trim().split(';').next().unwrap();
            let value = pair.strip_prefix("chronos_studio=").unwrap();
            self.cookie = (!value.is_empty()).then(|| value.to_string());
        }
        let status = head.split(' ').nth(1).unwrap_or("0").parse().unwrap_or(0);
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    fn ok(&mut self, op: &str, args: Value) -> Value {
        let (status, v) = self.call(op, args.clone());
        assert_eq!(status, 200, "{op} {args}: {v}");
        v
    }

    fn sign_in(port: u16, user: &str, password: &str) -> Browser {
        let mut b = Browser { port, cookie: None };
        b.ok("login", json!({ "user": user, "password": password }));
        b
    }
}

/// L-11: a signed-in role's `tables` needs CONNECT on the world, as its `sql` does.
#[test]
fn a_signed_in_roles_tables_needs_connect() {
    let db = with_admin("tables-connect");
    let (_s, port) = studio_login(&db);
    let mut admin = Browser::sign_in(port, "admin", ADMIN_PW);
    admin.ok("sql", json!({ "sql": "create role carol login password 'carol-pw'; create table t (id int)" }));
    admin.ok("fork", json!({ "from": "main", "name": "shut_w" }));
    admin.ok("sql", json!({ "sql": "revoke connect on database shut_w from public", "branch": "shut_w" }));
    let mut carol = Browser::sign_in(port, "carol", "carol-pw");
    assert_eq!(carol.call("tables", json!({ "branch": "main" })).0, 200);
    let (status, v) = carol.call("tables", json!({ "branch": "shut_w" }));
    assert_eq!(status, 403, "{v}");
    assert_eq!(carol.call("sql", json!({ "sql": "select 1", "branch": "shut_w" })).0, 403, "as sql is");
    // granted, it answers
    admin.ok("sql", json!({ "sql": "grant connect on database shut_w to carol", "branch": "shut_w" }));
    assert_eq!(carol.call("tables", json!({ "branch": "shut_w" })).0, 200);
}

/// Re-login by name: a session whose role was dropped (and made again under the same name, another oid) is
/// signed out for `sql` and `tables`, never run as what the name is now.
#[test]
fn a_dropped_and_remade_role_is_signed_out() {
    let db = with_admin("relogin");
    let (_s, port) = studio_login(&db);
    let mut admin = Browser::sign_in(port, "admin", ADMIN_PW);
    admin.ok("sql", json!({ "sql": "create role dave login password 'dave-pw'" }));
    let mut dave = Browser::sign_in(port, "dave", "dave-pw");
    assert_eq!(dave.call("tables", json!({})).0, 200);
    admin.ok("sql", json!({ "sql": "drop role dave; create role dave login superuser password 'dave-pw'" }));
    let (status, v) = dave.call("sql", json!({ "sql": "select current_user" }));
    assert_eq!(status, 401, "{v}");
    let mut dave = Browser::sign_in(port, "dave", "dave-pw");
    admin.ok("sql", json!({ "sql": "drop role dave" }));
    assert_eq!(dave.call("tables", json!({})).0, 401);
}

/// Gateway H1: `"confined": true` on `/v1/sql` holds the statements to their own world. A merge, a switch, a
/// statement on worlds, roles or agents is refused (42501); a change to the world itself runs. Without the flag, the
/// same merge runs as before.
#[test]
fn a_confined_sql_request_changes_its_own_world_only() {
    let (_s, port) = serve("confined", &["--admin-token", ADMIN]);
    let auth = format!("Authorization: Bearer {ADMIN}\r\n");
    let sql = |q: &str, confined: bool, branch: &str| {
        let body = json!({ "sql": q, "branch": branch, "confined": confined }).to_string();
        ask(&mut connect(port), "POST", "/v1/sql", &auth, &body)
    };
    assert_eq!(sql("create table t (id int primary key, v text)", false, "main").0, 200);
    assert_eq!(sql("create world w", false, "main").0, 200);
    let (status, _, v) = sql("insert into t values (1, 'a')", true, "w");
    assert_eq!(status, 200, "a change in its own world runs: {v}");
    for q in [
        "merge world w",
        "use world main",
        "set chronos.world = 'main'",
        "create world x",
        "drop world w",
        "create role r",
        "create agent z",
        "propose merge world w",
    ] {
        let (status, _, v) = sql(q, true, "w");
        assert_eq!(status, 403, "{q} is refused when confined: {v}");
    }
    let (status, _, v) = sql("insert into t values (2, 'b'); merge world w", true, "w");
    assert_eq!(status, 403, "a merge after a change, in one request, too: {v}");
    let (status, _, v) = sql("merge world w", false, "main");
    assert_eq!(status, 200, "without the flag, as before: {v}");
}

/// Low (secrets): tokens given as `--token` / `--admin-token` don't stay in the process list. The server starts
/// itself again without them (the same pid), and they still work.
#[cfg(unix)]
#[test]
fn tokens_on_the_command_line_leave_the_process_list() {
    let (s, port) = serve("ps", &["--token", SERVER, "--admin-token", ADMIN]);
    let pid = s.0.id().to_string();
    let ps = Command::new("ps").args(["-ww", "-o", "command=", "-p", &pid]).output().unwrap();
    let shown = String::from_utf8_lossy(&ps.stdout);
    assert!(shown.contains("serve"), "the same process, still serving: {shown}");
    assert!(!shown.contains(SERVER) && !shown.contains(ADMIN), "{shown}");
    let mut c = connect(port);
    let (status, _, v) = ask(&mut c, "GET", "/v1/health", &format!("Authorization: Bearer {SERVER}\r\n"), "");
    assert_eq!((status, v["ok"].as_bool()), (200, Some(true)), "{v}");
}
