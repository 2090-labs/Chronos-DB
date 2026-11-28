//! TLS on both ports of `chronos serve`, with a throwaway self-signed certificate: HTTPS with curl,
//! and the Postgres protocol with psql (verify-full). Plain connections are refused.

use crate::common;

use std::path::Path;
use std::process::{Child, Command, Stdio};

struct Server(Child, std::path::PathBuf);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn cert(dir: &Path) {
    let ok = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "1"])
        .args(["-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1"])
        .arg("-keyout")
        .arg(dir.join("key.pem"))
        .arg("-out")
        .arg(dir.join("cert.pem"))
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "openssl could not make a certificate");
}

#[test]
fn https_and_postgres_over_tls() {
    let dir = std::env::temp_dir().join(format!("chronos-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    cert(&dir);
    let s = common::serve(
        Command::new(env!("CARGO_BIN_EXE_chronos"))
            .arg("serve")
            .arg(dir.join("db"))
            .arg("--tls-cert")
            .arg(dir.join("cert.pem"))
            .arg("--tls-key")
            .arg(dir.join("key.pem")),
        true,
    );
    let (http, pg) = (s.http, s.pg);
    let server = Server(s.child, dir.clone());
    let ca = dir.join("cert.pem");
    let curl = |url: &str, body: Option<&str>| {
        let mut c = Command::new("curl");
        c.args(["-s", "-w", "\n%{http_code}", "--cacert"]).arg(&ca).arg(url);
        if let Some(b) = body {
            c.args(["-X", "POST", "-H", "Content-Type: application/json", "-d", b]);
        }
        let out = String::from_utf8(c.output().unwrap().stdout).unwrap();
        let (body, code) = out.rsplit_once('\n').unwrap();
        (code.to_string(), body.to_string())
    };
    let base = format!("https://localhost:{http}");
    assert_eq!(curl(&format!("{base}/v1/health"), None).0, "200");
    // big enough that curl asks `Expect: 100-continue` first
    let big = format!(r#"{{"table": "t", "id": "1", "record": {{"pad": "{}"}}}}"#, "x".repeat(5000));
    assert_eq!(curl(&format!("{base}/v1/put"), Some(&big)).0, "200");
    let (code, got) = curl(&format!("{base}/v1/get"), Some(r#"{"table": "t", "id": "1"}"#));
    assert!(code == "200" && got.contains(&"x".repeat(5000)), "{code}");
    assert_eq!(curl(&format!("http://localhost:{http}/v1/health"), None).0, "000", "no plain HTTP");

    let psql = |mode: &str| {
        Command::new("psql")
            .arg(format!("postgres://localhost:{pg}/main?sslmode={mode}&sslrootcert={}", ca.display()))
            .args(["-tAc", "select count(*) from t"])
            .output()
    };
    match psql("verify-full") {
        Err(_) => eprintln!("psql not installed: skipping the Postgres half"),
        Ok(o) => {
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "1");
            let o = psql("disable").unwrap();
            assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("requires TLS"));
        }
    }
    drop(server);
}

/// Runs openssl with `args` in `dir`; false if it failed.
fn openssl(dir: &Path, args: &[&str]) -> bool {
    Command::new("openssl").args(args).current_dir(dir).stderr(Stdio::null()).status().unwrap().success()
}

/// A throwaway CA in `dir` (`<name>.pem`, `<name>.key`).
fn ca(dir: &Path, name: &str) {
    let (pem, key) = (format!("{name}.pem"), format!("{name}.key"));
    assert!(
        openssl(
            dir,
            &[
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "1",
                "-subj",
                &format!("/CN={name}"),
                "-keyout",
                &key,
                "-out",
                &pem,
            ]
        ),
        "openssl could not make a CA"
    );
}

/// A client certificate for `cn` signed by CA `by`: `<file>.crt` and `<file>.key` (0600, as libpq wants).
fn client(dir: &Path, cn: &str, by: &str, file: &str) {
    std::fs::write(dir.join("client.ext"), "extendedKeyUsage = clientAuth\n").unwrap();
    let (key, csr, crt) = (format!("{file}.key"), format!("{file}.csr"), format!("{file}.crt"));
    let made = openssl(
        dir,
        &[
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-subj",
            &format!("/CN={cn}"),
            "-keyout",
            &key,
            "-out",
            &csr,
        ],
    ) && openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            &csr,
            "-CA",
            &format!("{by}.pem"),
            "-CAkey",
            &format!("{by}.key"),
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            "client.ext",
            "-out",
            &crt,
        ],
    );
    assert!(made, "openssl could not make a client certificate");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.join(&key), std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Client certificates on the Postgres port: one signed by the client CA whose CN is the user logs that role in with
/// no password; another CN, another CA, or none is refused under `require`; under `optional` a client with no
/// certificate logs in with a password as before.
#[test]
fn client_certificates_log_in_by_their_common_name() {
    if Command::new("psql").arg("--version").output().is_err() {
        eprintln!("psql not installed: skipping");
        return;
    }
    let dir = std::env::temp_dir().join(format!("chronos-tls-client-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    cert(&dir);
    ca(&dir, "clients");
    ca(&dir, "other");
    client(&dir, "ada", "clients", "ada");
    client(&dir, "ada", "other", "ada-other");
    // the role, before the server starts
    let mut c = Command::new(env!("CARGO_BIN_EXE_chronos"))
        .arg(dir.join("db"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    c.stdin.take().unwrap().write_all(b"create role ada login;\n").unwrap();
    assert!(c.wait().unwrap().success());

    let start = |mode: &str| {
        let s = common::serve(
            Command::new(env!("CARGO_BIN_EXE_chronos"))
                .arg("serve")
                .arg(dir.join("db"))
                .args(["--token", "the-server-token-0123456789"])
                .arg("--tls-cert")
                .arg(dir.join("cert.pem"))
                .arg("--tls-key")
                .arg(dir.join("key.pem"))
                .arg("--tls-client-ca")
                .arg(dir.join("clients.pem"))
                .args(["--tls-client-cert", mode]),
            true,
        );
        let pg = s.pg;
        (s.child, pg)
    };
    let psql = |pg: u16, user: &str, cert: Option<&str>| {
        let mut url = format!(
            "postgres://{user}@localhost:{pg}/main?sslmode=verify-full&sslrootcert={}",
            dir.join("cert.pem").display()
        );
        if let Some(c) = cert {
            url.push_str(&format!(
                "&sslcert={}&sslkey={}",
                dir.join(format!("{c}.crt")).display(),
                dir.join(format!("{c}.key")).display()
            ));
        }
        let o = Command::new("psql")
            .arg(url)
            .args(["-tAc", "select current_user"])
            .env("PGPASSWORD", "the-server-token-0123456789")
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        )
    };

    let (child, pg) = start("require");
    let server = Server(child, std::path::PathBuf::new());
    let (ok, out, err) = psql(pg, "ada", Some("ada"));
    assert!(ok && out == "ada", "her certificate logs her in, no password asked: {out} {err}");
    let (ok, _, err) = psql(pg, "bob", Some("ada"));
    assert!(!ok && err.contains("common name"), "another user's certificate: {err}");
    let (ok, _, _) = psql(pg, "ada", Some("ada-other"));
    assert!(!ok, "a certificate from another CA fails the handshake");
    let (ok, _, _) = psql(pg, "ada", None);
    assert!(!ok, "require: no certificate, no connection, password or not");
    drop(server);

    let (child, pg) = start("optional");
    let server = Server(child, dir.clone());
    let (ok, out, err) = psql(pg, "ada", Some("ada"));
    assert!(ok && out == "ada", "{out} {err}");
    let (ok, _, err) = psql(pg, "someone", None);
    assert!(ok, "optional: no certificate, the server's token as before: {err}");
    let (ok, _, _) = psql(pg, "ada", Some("ada-other"));
    assert!(!ok, "a certificate sent is still checked against the client CA");
    drop(server);
}
