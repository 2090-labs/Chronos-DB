//! Fixes from the 2026-11-30 bug hunt (part E): the security audit records role, grant, system and file actions and
//! chains its lines; `audit_required` refuses what can't be recorded; `chronos eval`'s commands get no secrets; the
//! folder settings in a bucket, an attached folder's side files and the merge ledger are bound to the database's key;
//! a restore follows no symbolic link; a key file others can read is refused.
//!
//! No test here sets this process's environment (the CLI ones set the child's only).

use chronos::sql::{Session, run};
use chronos::{AgentSpec, Can, Db, MAIN, Open, Resolve, Setting};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("chronos-sec-audit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// (action, target) pairs in the trail, newest first.
fn trail(db: &Db) -> Vec<(String, String)> {
    db.security_events(200).into_iter().map(|e| (e.action, e.target)).collect()
}

/// Whether the trail has `action` on a target holding each of `parts`.
fn has(t: &[(String, String)], action: &str, parts: &[&str]) -> bool {
    t.iter().any(|(a, tg)| a == action && parts.iter().all(|p| tg.contains(p)))
}

/// The month files of a folder's audit, oldest first.
fn months(dir: &Path) -> Vec<PathBuf> {
    let mut m: Vec<PathBuf> = std::fs::read_dir(dir.join("audit"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    m.sort();
    m
}

fn chronos_cli() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_chronos"));
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

/// M10: roles, grants, history_retention, synchronous_commit, WAL shipping and BACKUP are in the security audit, a
/// password never; only the database's own user shortens history_retention.
#[test]
fn m10_roles_grants_and_system_changes_are_audited() {
    let dir = tmp("m10");
    let db = Db::open(&dir).unwrap();
    for q in [
        "create table t (id int primary key)",
        "create role r login superuser password 'hunter2-secret'",
        "alter role r nosuperuser password 'other-secret'",
        "grant select, insert on table t to r",
        "revoke insert on table t from r",
        "alter system set history_retention = '2 days'",
        "alter system set synchronous_commit = normal",
        "alter system set wal_shipping = async",
    ] {
        run(&db, MAIN, q, &[]).unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    let to = tmp("m10-backup");
    run(&db, MAIN, &format!("backup database to '{}'", to.display()), &[]).unwrap();
    run(&db, MAIN, "revoke all on table t from r; drop role r", &[]).unwrap();
    let t = trail(&db);
    assert!(has(&t, "create role", &["r WITH", "SUPERUSER", "LOGIN", "PASSWORD (set)"]), "{t:?}");
    assert!(has(&t, "alter role", &["r WITH", "NOSUPERUSER", "PASSWORD (set)"]), "{t:?}");
    assert!(has(&t, "grant", &["SELECT, INSERT ON TABLE", "TO r"]), "{t:?}");
    assert!(has(&t, "revoke", &["INSERT ON TABLE", "FROM r"]), "{t:?}");
    assert!(has(&t, "drop role", &["r"]), "{t:?}");
    assert!(has(&t, "alter system", &["history_retention = "]), "{t:?}");
    assert!(has(&t, "alter system", &["synchronous_commit = normal"]), "{t:?}");
    assert!(has(&t, "alter system", &["wal_shipping = async"]), "{t:?}");
    assert!(has(&t, "backup", &[&to.display().to_string()]), "{t:?}");
    assert!(!t.iter().any(|(_, tg)| tg.contains("secret")), "no password in the trail: {t:?}");
    for m in months(&dir) {
        assert!(!std::fs::read_to_string(m).unwrap().contains("secret"), "nor in its files");
    }
    // an admin agent may lengthen history_retention, not shorten it
    db.create_agent("boss", &AgentSpec { can: Some(vec![Can::Admin]), ..Default::default() }).unwrap();
    let mut s = Session::new(MAIN);
    s.agent = Some("boss".into());
    s.run(&db, "alter system set history_retention = '3 days'", &[]).unwrap();
    assert_eq!(s.run(&db, "alter system set history_retention = '1 hour'", &[]).unwrap_err().code, "42501");
    assert_eq!(s.run(&db, "alter system set history_retention = '0'", &[]).unwrap_err().code, "42501");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&to);
}

/// M14: the audit's lines are chained. A line removed or changed breaks it; lines an older Chronos wrote (no
/// `prev`) are an unchained prefix; in an encrypted folder a line can't be forged without the key. With
/// audit_required on, an action whose line can't be written is refused.
#[test]
fn m14_the_audit_is_chained_and_audit_required_refuses() {
    // an older Chronos's line, then chained ones after it
    let dir = tmp("m14");
    {
        let db = Db::open(&dir).unwrap();
        db.create_agent("a", &AgentSpec::default()).unwrap();
    }
    let month = months(&dir).pop().unwrap();
    let text = std::fs::read_to_string(&month).unwrap();
    let mut old: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert!(old.get("prev").is_some(), "a new line carries its link: {old}");
    old.as_object_mut().unwrap().remove("prev");
    std::fs::write(&month, format!("{old}\n")).unwrap();
    {
        let db = Db::open(&dir).unwrap();
        db.create_agent("b", &AgentSpec::default()).unwrap();
        db.create_agent("c", &AgentSpec::default()).unwrap();
        db.create_agent("d", &AgentSpec::default()).unwrap();
        let v = db.verify_security_audit().unwrap();
        assert_eq!((v.lines, v.chained), (4, 3), "{v:?}");
        assert!(v.problems.is_empty(), "{v:?}");
    }
    let v = chronos::secaudit::verify(&dir, None).unwrap();
    assert!(v.problems.is_empty(), "read from the files alone too: {v:?}");
    // a line taken out of the middle breaks the chain
    let lines: Vec<String> = std::fs::read_to_string(&month).unwrap().lines().map(String::from).collect();
    let cut: Vec<&String> = lines.iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, l)| l).collect();
    std::fs::write(&month, cut.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    let v = chronos::secaudit::verify(&dir, None).unwrap();
    assert!(!v.problems.is_empty(), "a removed line is found: {v:?}");
    let _ = std::fs::remove_dir_all(&dir);

    // encrypted: a line made without the key doesn't link
    let dir = tmp("m14-enc");
    let key = [9u8; 32];
    let o = Open { key: Some(key), ..Default::default() };
    {
        let db = Db::open_with(&dir, &o).unwrap();
        db.create_agent("a", &AgentSpec::default()).unwrap();
        db.create_agent("b", &AgentSpec::default()).unwrap();
    }
    assert!(chronos::secaudit::verify(&dir, Some(&key)).unwrap().problems.is_empty());
    let month = months(&dir).pop().unwrap();
    let last = std::fs::read_to_string(&month).unwrap().lines().last().unwrap().to_string();
    let forged = serde_json::json!({
        "at": 1, "actor": "", "action": "drop agent", "target": "a", "addr": "", "outcome": "ok",
        "prev": blake3::hash(last.as_bytes()).to_hex().to_string(),
    });
    let mut f = std::fs::OpenOptions::new().append(true).open(&month).unwrap();
    std::io::Write::write_all(&mut f, format!("{forged}\n").as_bytes()).unwrap();
    drop(f);
    let v = chronos::secaudit::verify(&dir, Some(&key)).unwrap();
    assert!(!v.problems.is_empty(), "a forged line is found: {v:?}");
    let _ = std::fs::remove_dir_all(&dir);

    // audit_required: the audit can't be written (its folder is read-only), so the change is refused
    let dir = tmp("m14-required");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("settings"), r#"{"audit_required":1}"#).unwrap();
    let db = Db::open(&dir).unwrap();
    assert_eq!(db.setting(Setting::AuditRequired), 1);
    assert_eq!(run(&db, MAIN, "show audit_required", &[]).unwrap()[0].rows[0][0].to_text(), "on", "shown as on or off");
    use std::os::unix::fs::PermissionsExt;
    let audit = dir.join("audit");
    for m in months(&dir) {
        std::fs::remove_file(m).unwrap();
    }
    std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o500)).unwrap();
    let e = run(&db, MAIN, "alter system set max_worlds = 7", &[]).unwrap_err();
    std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(e.code, "58030", "{e:?}");
    assert_eq!(db.setting(Setting::MaxWorlds), 0, "nothing changed");
    // writable again: it goes through, recorded first
    run(&db, MAIN, "alter system set max_worlds = 7", &[]).unwrap();
    assert_eq!(db.setting(Setting::MaxWorlds), 7);
    assert!(has(&trail(&db), "alter system", &["max_worlds = 7"]));
    // an admin agent may not turn it off
    db.create_agent("boss", &AgentSpec { can: Some(vec![Can::Admin]), ..Default::default() }).unwrap();
    let mut s = Session::new(MAIN);
    s.agent = Some("boss".into());
    assert_eq!(s.run(&db, "alter system set audit_required = off", &[]).unwrap_err().code, "42501");
    run(&db, MAIN, "alter system set audit_required = off", &[]).unwrap();
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// M11: a shell command `chronos eval` runs gets no secret from the environment chronos was started with.
#[test]
fn m11_eval_commands_get_no_secrets() {
    let base = tmp("m11");
    std::fs::create_dir_all(&base).unwrap();
    let runs = base.join("runs.json");
    let check = "test -z \"$CHRONOS_KEY\" && test -z \"$CHRONOS_TOKEN\" && test -z \"$CHRONOS_ADMIN_TOKEN\" \
                 && test -z \"$CHRONOS_SOURCE_URL\" && test -z \"$SOME_OTHER_SECRET\" && test -n \"$PATH\" \
                 && test -n \"$DATABASE_URL\" && test -n \"$CHRONOS_WORLD\"";
    std::fs::write(&runs, serde_json::json!([{ "name": "clean", "command": check }]).to_string()).unwrap();
    let o = chronos_cli()
        .arg(base.join("db"))
        .args(["eval", runs.to_str().unwrap(), "--json"])
        .env("CHRONOS_KEY", "ab".repeat(32))
        .env("CHRONOS_TOKEN", "t".repeat(32))
        .env("CHRONOS_ADMIN_TOKEN", "a".repeat(32))
        .env("CHRONOS_SOURCE_URL", "postgres://u:pw@127.0.0.1:1/x")
        .env("SOME_OTHER_SECRET", "x")
        .output()
        .unwrap();
    let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success(), "{out}{err}");
    let _ = std::fs::remove_dir_all(&base);
}

/// M16: an encrypted database publishes its folder settings sealed, and a new folder takes none that isn't.
#[cfg(feature = "s3")]
#[test]
fn m16_folder_settings_in_the_bucket_are_sealed() {
    let (a, b, bucket) = (tmp("m16-a"), tmp("m16-b"), tmp("m16-bucket"));
    let url = format!("file://{}", bucket.display());
    let key = [5u8; 32];
    let o = Open { remote: Some(url.clone()), key: Some(key), ..Default::default() };
    {
        let db = Db::open_with(&a, &o).unwrap();
        db.set_setting(Setting::MaxWorlds, 33).unwrap();
        db.put(MAIN, "k", "1").unwrap();
        db.checkpoint().unwrap();
    }
    let published = std::fs::read(bucket.join("folder-settings")).unwrap();
    assert!(published.starts_with(b"SONOSENC"), "sealed");
    assert!(!String::from_utf8_lossy(&published).contains("max_worlds"));
    // one planted in the clear is ignored by a new folder
    let planted = serde_json::json!({ "settings": "{\"max_worlds\":77,\"protect_main\":0}" }).to_string();
    std::fs::write(bucket.join("folder-settings"), planted).unwrap();
    let db = Db::open_with(&b, &o).unwrap();
    assert_ne!(db.setting(Setting::MaxWorlds), 77, "a planted setting is not taken");
    assert_eq!(db.get(MAIN, "k").unwrap().as_deref(), Some("1"));
    drop(db);
    for d in [&a, &b, &bucket] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Low: an encrypted attached folder seals its record (and a plaintext one an older Chronos wrote is sealed when
/// opened).
#[test]
fn low_attached_record_is_sealed_in_an_encrypted_folder() {
    let dir = tmp("attached");
    let key = [3u8; 32];
    let o = Open { key: Some(key), ..Default::default() };
    let url = chronos::pgclient::parse("postgres://u:pw@db.example.com:6543/shop").unwrap();
    {
        let db = Db::open_with(&dir, &o).unwrap();
        chronos::attach::Attached::new(&dir, &url, vec![]).sealed_for(&db).save().unwrap();
    }
    let stored = std::fs::read(dir.join("attached")).unwrap();
    assert!(stored.starts_with(b"SONOSENC") && !String::from_utf8_lossy(&stored).contains("example"));
    {
        let db = Db::open_with(&dir, &o).unwrap();
        assert_eq!(db.attached().map(|a| a.source()), Some("shop on db.example.com:6543".to_string()));
        // as an older Chronos left it: in the clear
        chronos::attach::Attached::new(&dir, &url, vec![]).save().unwrap();
    }
    assert!(std::fs::read_to_string(dir.join("attached")).unwrap().contains("example"));
    let db = Db::open_with(&dir, &o).unwrap();
    assert!(db.attached().is_some(), "read");
    assert!(std::fs::read(dir.join("attached")).unwrap().starts_with(b"SONOSENC"), "and sealed now");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Low: in an encrypted database the merge ledger's rows are keyed (`hash_v` 2) and verify.
#[test]
fn low_the_ledger_is_keyed_in_an_encrypted_database() {
    let dir = tmp("ledger");
    let o = Open { key: Some([4u8; 32]), ..Default::default() };
    {
        let db = Db::open_with(&dir, &o).unwrap();
        for w in ["a", "b"] {
            db.fork(MAIN, w).unwrap();
            db.put(w, &format!("t/{w}"), "1").unwrap();
            db.merge(w, Resolve::Fail).unwrap();
        }
        let rows = db.ledger_rows().unwrap();
        assert_eq!(rows.len(), 2);
        for r in &rows {
            assert_eq!(r["hash_v"], 2, "{r}");
            // not the plain hash an unkeyed writer could make
            let mut body = r.as_object().unwrap().clone();
            let stored = body.remove("hash").unwrap();
            let mut h = blake3::Hasher::new();
            h.update(r["prev_hash"].as_str().unwrap().as_bytes());
            h.update(b"\n");
            h.update(serde_json::Value::Object(body).to_string().as_bytes());
            assert_ne!(stored.as_str().unwrap(), h.finalize().to_hex().as_str());
        }
        assert!(db.verify_ledger().unwrap().iter().all(|r| r.1), "{:?}", db.verify_ledger());
    }
    let db = Db::open_with(&dir, &o).unwrap();
    assert!(db.verify_ledger().unwrap().iter().all(|r| r.1), "after a restart too");
    drop(db);
    // an unencrypted database's rows are as before
    let plain = tmp("ledger-plain");
    let db = Db::open(&plain).unwrap();
    db.fork(MAIN, "a").unwrap();
    db.put("a", "t/1", "1").unwrap();
    db.merge("a", Resolve::Fail).unwrap();
    assert!(db.ledger_rows().unwrap()[0].get("hash_v").is_none());
    assert!(db.verify_ledger().unwrap().iter().all(|r| r.1));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&plain);
}

/// Low: a restore refuses a symbolic link planted in a backup.
#[test]
fn low_restore_follows_no_symbolic_link() {
    let (dir, backup, restored) = (tmp("link-db"), tmp("link-backup"), tmp("link-restored"));
    let secret = tmp("link-secret");
    std::fs::write(&secret, "not the database's").unwrap();
    {
        let db = Db::open(&dir).unwrap();
        db.put(MAIN, "k", "1").unwrap();
        db.backup(&backup).unwrap();
    }
    std::os::unix::fs::symlink(&secret, backup.join("pages").join("pack-999999")).unwrap();
    let e = Db::from_backup(&backup, &restored, None).err().expect("refused");
    assert!(e.to_string().contains("symbolic link"), "{e}");
    assert!(!std::fs::read(restored.join("pages").join("pack-999999")).is_ok_and(|b| b == b"not the database's"));
    for d in [&dir, &backup, &restored] {
        let _ = std::fs::remove_dir_all(d);
    }
    let _ = std::fs::remove_file(&secret);
}

/// Low: a CHRONOS_KEY_FILE others can read is refused, and --token on the command line is warned about.
#[test]
fn low_key_file_permissions_and_token_flags() {
    use std::os::unix::fs::PermissionsExt;
    let base = tmp("keyfile");
    std::fs::create_dir_all(&base).unwrap();
    let kf = base.join("key");
    std::fs::write(&kf, "cd".repeat(32)).unwrap();
    std::fs::set_permissions(&kf, std::fs::Permissions::from_mode(0o644)).unwrap();
    let db = base.join("db");
    let o = chronos_cli()
        .args(["audit", "export", db.to_str().unwrap()])
        .env_remove("CHRONOS_KEY")
        .env("CHRONOS_KEY_FILE", &kf)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && err.contains("can be read by others"), "{err}");
    // --token still works, with a warning
    let o = chronos_cli().args(["keygen", "--token", &"x".repeat(32)]).output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success() && err.contains("--token on the command line"), "{err}");
    let _ = std::fs::remove_dir_all(&base);
}

/// The lines of a month's file, each ended, as they're stored.
fn ended(lines: &[&str]) -> String {
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// Q1: the audit's head is kept apart from its months: lines cut from the end of the newest month, a deleted head,
/// or an old month deleted are found; lines past the head (a login not yet synced) and pruning by audit_retention
/// aren't.
#[test]
fn q1_the_audits_head_is_anchored() {
    let verify = |d: &Path| chronos::secaudit::verify(d, None).unwrap();
    let dir = tmp("q1");
    {
        let db = Db::open(&dir).unwrap();
        for n in ["a", "b", "c"] {
            db.create_agent(n, &AgentSpec::default()).unwrap();
        }
        db.record_login("x", "postgres scram", None, false);
        let v = db.verify_security_audit().unwrap();
        assert!(v.problems.is_empty(), "{v:?}");
    }
    assert!(dir.join("audit/head").is_file());
    let month = months(&dir).pop().unwrap();
    let full = std::fs::read_to_string(&month).unwrap();
    let lines: Vec<&str> = full.lines().collect();
    assert_eq!(lines.len(), 4, "{full}");
    // the login cut: it was past the head (a power cut may lose it), so that's fine
    std::fs::write(&month, ended(&lines[..3])).unwrap();
    let v = verify(&dir);
    assert!(v.problems.is_empty(), "{v:?}");
    // the last privileged line cut too: found
    std::fs::write(&month, ended(&lines[..2])).unwrap();
    let v = verify(&dir);
    assert!(v.problems.iter().any(|p| p.contains("cut from its end")), "{v:?}");
    // the head deleted: found, since its lines were written with one
    std::fs::write(&month, &full).unwrap();
    assert!(verify(&dir).problems.is_empty());
    std::fs::remove_file(dir.join("audit/head")).unwrap();
    let v = verify(&dir);
    assert!(v.problems.iter().any(|p| p.contains("head") && p.contains("missing")), "{v:?}");
    let _ = std::fs::remove_dir_all(&dir);

    // an old month kept (audit_retention of 100 years): deleted by hand it's found, pruned by retention it isn't
    for prune in [false, true] {
        let dir = tmp(if prune { "q1-pruned" } else { "q1-deleted" });
        std::fs::create_dir_all(&dir).unwrap();
        let years = 100u64 * 365 * 86_400_000;
        std::fs::write(dir.join("settings"), format!(r#"{{"audit_retention":{years}}}"#)).unwrap();
        drop(Db::open(&dir).unwrap());
        let old = dir.join("audit/2000-01.jsonl");
        std::fs::write(&old, "{\"at\":946684800000,\"action\":\"old\"}\n").unwrap();
        let db = Db::open(&dir).unwrap();
        db.create_agent("a", &AgentSpec::default()).unwrap();
        db.create_agent("b", &AgentSpec::default()).unwrap();
        let v = db.verify_security_audit().unwrap();
        assert!(v.problems.is_empty() && v.lines == 3, "{v:?}");
        if prune {
            run(&db, MAIN, "alter system set audit_retention = '30 days'", &[]).unwrap();
            assert!(!old.exists(), "pruned");
            let v = db.verify_security_audit().unwrap();
            assert!(v.problems.is_empty(), "pruning isn't tampering: {v:?}");
            drop(db);
            let v = verify(&dir);
            assert!(v.problems.is_empty(), "read from the files alone too: {v:?}");
        } else {
            drop(db);
            std::fs::remove_file(&old).unwrap();
            let v = verify(&dir);
            assert!(v.problems.iter().any(|p| p.contains("2000-01") && p.contains("not pruned")), "{v:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Q2: with audit_required on, an agent's creation and its token's rotation are written to the audit first, and
/// refused when they can't be: the agent isn't made, its token isn't changed.
#[test]
fn q2_agent_actions_are_audited_before_they_run() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp("q2");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("settings"), r#"{"audit_required":1}"#).unwrap();
    {
        let db = Db::open(&dir).unwrap();
        run(&db, MAIN, "create agent keep", &[]).unwrap();
    }
    // a new process, its audit folder read-only (its head can't be rewritten)
    let db = Db::open(&dir).unwrap();
    let audit = dir.join("audit");
    let before = db.agent("keep").unwrap().rotated;
    std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o500)).unwrap();
    let made = run(&db, MAIN, "create agent bot", &[]).map(|_| ());
    let rotated = run(&db, MAIN, "alter agent keep rotate token", &[]).map(|_| ());
    std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(made.unwrap_err().code, "58030");
    assert_eq!(rotated.unwrap_err().code, "58030");
    assert!(db.agent("bot").is_err(), "not made");
    assert_eq!(db.agent("keep").unwrap().rotated, before, "not rotated");
    // writable again: both go through, recorded
    run(&db, MAIN, "create agent bot", &[]).unwrap();
    run(&db, MAIN, "alter agent keep rotate token", &[]).unwrap();
    assert_ne!(db.agent("keep").unwrap().rotated, before);
    let t = trail(&db);
    assert!(has(&t, "create agent", &["bot"]) && has(&t, "rotate token", &["keep"]), "{t:?}");
    assert!(db.verify_security_audit().unwrap().problems.is_empty());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
