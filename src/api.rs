//! `chronos serve <folder>`: the database over HTTP, for any language (TypeScript and Python clients
//! in `clients/`). Every operation is `POST /v1/<op>` with a JSON body and a JSON reply; rows go in
//! and come out as JSON objects. `GET /v1/health` answers without auth (its version only to the server's or
//! admin token); `GET /metrics` gives Prometheus the database's metrics (see `chronos::metrics`), with the
//! server's token if it has one.
//!
//! Errors are `{"error": "...how to fix it..."}` with a status: 400 bad input, 404 no such branch
//! or row, 409 conflicts (merge conflicts come back as data), 500 storage.
//!
//! Listens on 127.0.0.1:7070 by default. Any other address needs a token (`--token` or
//! CHRONOS_TOKEN), sent as `Authorization: Bearer <token>`. A client that sends it, or no token on
//! a server with an admin token, acts as the guest agent (see `chronos::GUEST`, `crate::Mode`);
//! the admin token is the database's own user, and so is any client of a server with no token at
//! all (loopback only), or with `--unsafe` the server's token.
//! HTTPS with `--tls-cert` and `--tls-key` (see `tls`). Web pages are refused (see `admit`).
//! ponytail: one shared database, no per-client limits.

use crate::http;
use chronos::{Db, Error, Query, Resolve, sql};
use rustls::ServerConfig;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::sync::Arc;

const MAX_BODY: usize = 32 << 20;
/// The largest body a request that needs no token may send (`/v1/health`, `/metrics`): they take none, and a
/// client that isn't known mustn't make the server read 32 MB.
const MAX_UNAUTH_BODY: usize = 64 << 10;
/// The largest `POST /mcp` body: a tool call's arguments, never a bulk load (that's `/v1/batch` or SQL's COPY).
const MAX_MCP_BODY: usize = 8 << 20;

/// An error reply: status, and the `error` payload (a message, or an object with details).
pub struct Fail(pub u16, pub Value);

fn bad(msg: impl Into<String>) -> Fail {
    Fail(400, Value::String(msg.into()))
}

/// What reads the columns a change changes (see `chronos::sql::impact`), as JSON.
fn impact_json(i: chronos::sql::Impact) -> Value {
    let readers: Vec<Value> = i
        .readers
        .into_iter()
        .map(
            |r| json!({ "table": r.table, "columns": r.columns, "kind": r.kind, "reader": r.name, "detail": r.detail, "critical": r.critical }),
        )
        .collect();
    json!({ "readers": readers, "coverage": i.coverage })
}

fn fail(status: u16, msg: impl Into<String>) -> Fail {
    Fail(status, Value::String(msg.into()))
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        let status = match &e {
            Error::NoBranch(_) => 404,
            Error::Constraint { code: "42501", .. } => 403, // an agent may not
            Error::Constraint { code: "53400" | "53300", .. } => 429, // too fast, too many worlds or statements at once
            Error::Constraint { code: "53200", .. } => 413, // a query past its agent's memory limit
            Error::Constraint { code: "53100", .. } => 507, // the folder at its cap (CHRONOS_MAX_DISK_BYTES)
            Error::Constraint { code, .. } if !code.starts_with("23") => 400, // a row that doesn't fit its table
            Error::Exists(_)
            | Error::HasChildren(_)
            | Error::Conflicts(_)
            | Error::Stale { .. }
            | Error::Constraint { .. } => 409,
            Error::IsMain => 400,
            Error::Io(_) => 500,
        };
        fail(status, crate::msg(e))
    }
}

pub fn serve(db: &Arc<Db>, listen: &str, auth: &crate::Auth, tls: Option<Arc<ServerConfig>>) -> std::io::Result<()> {
    let l = TcpListener::bind(listen).map_err(|e| std::io::Error::other(format!("listen on {listen}: {e}")))?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    // the address bound, so `--listen 127.0.0.1:0` says which port the kernel picked
    let addr = l.local_addr()?;
    eprintln!("chronos: serving on {scheme}://{addr} (POST /v1/<op>; POST /mcp; GET /v1/health)");
    let reply = |r: Result<Value, Fail>| {
        let (status, body, content_type) = match r {
            Ok(Value::String(text)) => (200, text, "text/plain; version=0.0.4"), // /metrics
            Ok(v) => (200, v.to_string(), "application/json"),
            Err(Fail(status, error)) => (status, json!({ "error": error }).to_string(), "application/json"),
        };
        http::Response { status, content_type, body: body.into_bytes(), headers: String::new() }
    };
    // on every response: no content sniffing, nothing cached (replies carry rows), and over TLS, HTTPS only
    let headers = format!(
        "X-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\n{}",
        if tls.is_some() { "Strict-Transport-Security: max-age=31536000\r\n" } else { "" }
    );
    let admitted = |req: &http::Request| {
        let who = admit(db, auth, req).map_err(|e| reply(Err(e)))?;
        limit(req, &who)?;
        Ok(who)
    };
    http::serve(&l, tls, MAX_BODY, &headers, &admitted, &|req, who| {
        if req.path == "/mcp" {
            return mcp(db, auth, req, who);
        }
        if let Some(op) = req.path.strip_prefix("/studio/api/") {
            return studio(db, auth, req, who, op);
        }
        reply(handle(db, auth, req, who))
    });
    Ok(())
}

/// Who a request acts as, from its headers alone (its body isn't read yet): an agent's name, or
/// None for the database's own user; and whether it sent the admin token.
type Who = (Option<String>, bool);

fn admit(db: &Db, auth: &crate::Auth, req: &http::Request) -> Result<Who, Fail> {
    let token = auth.token.as_deref();
    // web pages: a browser sends Origin on a cross-site request, so a page can't use the API
    // through its reader's browser (CSRF); a JSON body can't be sent without a CORS preflight,
    // which is never approved; and without a server token, a Host name that isn't loopback is a
    // page's own name pointed at 127.0.0.1 (DNS rebinding)
    if req.header("Origin").is_some() {
        return Err(fail(
            403,
            "requests from web pages (with an Origin header) are refused: call the API from a program",
        ));
    }
    if token.is_none() && req.header("Host").is_some_and(|h| !loopback_host(h)) {
        return Err(fail(403, "without a server token, only localhost, 127.0.0.1 or [::1] may be the Host"));
    }
    let json_body = req
        .header("Content-Type")
        .is_some_and(|t| t.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json"));
    if req.header("Content-Length").is_some_and(|n| n != "0") && !json_body {
        return Err(fail(415, "send the body with Content-Type: application/json"));
    }
    // (from the header, before the body is read: they take no body, nor any token)
    let len = req.header("Content-Length").and_then(|n| n.trim().parse::<usize>().ok());
    if matches!(req.path.as_str(), "/v1/health" | "/metrics") && len.is_some_and(|n| n > MAX_UNAUTH_BODY) {
        return Err(fail(413, format!("{} takes no body (at most {} KB)", req.path, MAX_UNAUTH_BODY >> 10)));
    }
    if req.path == "/v1/health" {
        // (proves nobody, unless it brings the server's or the admin token, or the server has none and listens only
        // locally: else the connection stays one of its address's unknown ones, and closes after the reply)
        let bearer = req.header("Authorization").and_then(|v| v.strip_prefix("Bearer "));
        let proved = token.is_none()
            || bearer.is_some_and(|b| {
                token.is_some_and(|t| crate::same_secret(b, t))
                    || auth.admin.as_deref().is_some_and(|a| crate::same_secret(b, a))
            });
        if !proved {
            http::anonymous();
        }
        return Ok((None, false));
    }
    // (from the header, before the body is read)
    if req.path == "/mcp"
        && req.header("Content-Length").and_then(|n| n.trim().parse::<usize>().ok()).is_some_and(|n| n > MAX_MCP_BODY)
    {
        return Err(fail(413, format!("an MCP message may be at most {} MB", MAX_MCP_BODY >> 20)));
    }
    // the server's token (or none, listening only locally) acts as the database's own user; an
    // agent's token acts as that agent, with what it may do checked (see `chronos::agents`)
    let bearer = req.header("Authorization").and_then(|v| v.strip_prefix("Bearer "));
    // an address that sent too many wrong tokens waits before its next try (see `backoff`)
    // (counted from now, so many requests sent at once don't each get a free try; a token names nobody until it
    // matches, so only the address is counted)
    let mut attempt = None;
    if bearer.is_some() {
        match crate::backoff::begin(req.peer, None) {
            Ok(a) => attempt = Some(a),
            Err(left) => {
                let secs = left.as_secs_f64().ceil() as u64;
                db.record_login("", "http token, waiting after wrong tokens", req.peer, false);
                return Err(fail(429, format!("too many wrong tokens from this address: try again in {secs} s")));
            }
        }
    }
    let admin = bearer.is_some_and(|b| auth.admin.as_deref().is_some_and(|a| crate::same_secret(b, a)));
    let agent = match (bearer, token) {
        _ if admin => None,
        (Some(b), Some(t)) if crate::same_secret(b, t) => None,
        // a token that matches nobody (a typo, or a disabled or dropped agent's) is refused even
        // without a server token: taking it as the owner would give a stopped agent more rights
        (Some(b), _) => match db.agent_by_token(b) {
            Ok(a) => {
                // an agent made before agents had SCRAM verifiers: its token, given here, makes it one, so it can
                // log in over the Postgres port (which asks it for SCRAM, as any name: see `pg`)
                if a.verifier().is_none() {
                    let _ = db.upgrade_agent(&a.name, b);
                }
                Some(a.name)
            }
            Err(_) => {
                crate::backoff::failed(&mut attempt);
                // (the security audit: a wrong token names nobody, so the address alone, never the token)
                db.record_login("", "http token", req.peer, false);
                return Err(fail(401, "wrong token: send Authorization: Bearer <server or agent token>"));
            }
        },
        (None, Some(_)) => return Err(fail(401, "missing token: send Authorization: Bearer <token>")),
        (None, None) => None,
    };
    // the admin token's every use is in the security audit (an agent's or the server's token, a request among many,
    // is not: see `secaudit`)
    if admin {
        db.record_login("", "http admin token", req.peer, true);
    }
    Ok((agent, admin))
}

/// After `admit`: a request on a slot kept for the admin that doesn't send the admin token is refused (503), as one
/// past the connections' cap (see `http::RESERVE`); and one past its token's rate (or its address's, for a request
/// with no token) waits, 429 with `Retry-After` (see `rate`).
fn limit(req: &http::Request, (agent, admin): &Who) -> Result<(), http::Response> {
    let json = |status, error: &str, headers: String| http::Response {
        status,
        content_type: "application/json",
        body: json!({ "error": error }).to_string().into_bytes(),
        headers,
    };
    if http::reserved() && !admin {
        return Err(json(503, "too many connections", String::new()));
    }
    // a name for the token, never the token: agents by name, the admin's and the server's apart, and with no token
    // the client's address (a load balancer's health checks count as their address's, not the owner's)
    let who = match (agent, admin, req.header("Authorization")) {
        (_, true, _) => "admin".to_string(),
        (Some(a), _, _) => format!("agent:{a}"),
        (None, _, Some(_)) => "server".to_string(),
        (None, _, None) => format!("address:{}", req.peer.map_or("?".into(), |p| p.to_string())),
    };
    crate::rate::request(&who, req.peer).map_err(|secs| {
        json(429, &format!("too many requests: try again in {secs} s"), format!("Retry-After: {secs}\r\n"))
    })
}

/// A Host header naming this machine: localhost, 127.x.x.x or [::1], with or without a port.
fn loopback_host(h: &str) -> bool {
    let host = match h.strip_prefix('[') {
        Some(v6) => {
            return v6
                .split(']')
                .next()
                .and_then(|a| a.parse::<std::net::Ipv6Addr>().ok())
                .is_some_and(|a| a.is_loopback());
        }
        None => h.split_once(':').map_or(h, |(host, _)| host),
    };
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::Ipv4Addr>().is_ok_and(|a| a.is_loopback())
}

fn handle(db: &Db, auth: &crate::Auth, req: &http::Request, (agent, admin): Who) -> Result<Value, Fail> {
    let path = req.path.as_str();
    if path == "/v1/health" {
        // the exact version only to a caller with the server's or the admin token (or to anyone, with no server token:
        // then only this machine may call); a balancer's or a scanner's check gets the answer alone
        let bearer = req.header("Authorization").and_then(|v| v.strip_prefix("Bearer "));
        let known = |t: &Option<String>| t.as_deref().zip(bearer).is_some_and(|(t, b)| crate::same_secret(b, t));
        if auth.token.is_none() || known(&auth.token) || known(&auth.admin) {
            return Ok(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }));
        }
        return Ok(json!({ "ok": true }));
    }
    // the guest's rights, unless an agent's token or the admin token was sent (see `crate::Mode`)
    let agent = if agent.is_none() && auth.guest(admin) { Some(chronos::GUEST.to_string()) } else { agent };
    if path == "/metrics" {
        // the guest may read them: its `read` right already gives it SHOW METRICS
        if agent.as_deref().is_some_and(|a| a != chronos::GUEST) {
            return Err(fail(403, "metrics are for the server's or the admin token, not an agent's"));
        }
        let mut counters = db.counters();
        // client connections open now (HTTP and Postgres), not counting this one
        counters.push(("connections_open", http::live().saturating_sub(1) as u64));
        return Ok(Value::String(db.metrics().prometheus(&counters)));
    }
    if req.method != "POST" {
        return Err(fail(405, format!("use POST {path} with a JSON body")));
    }
    let op = path.strip_prefix("/v1/").ok_or_else(|| fail(404, format!("no such endpoint {path}; use /v1/<op>")))?;
    let body = std::str::from_utf8(&req.body).map_err(|_| bad("the body must be UTF-8 JSON"))?;
    let args: Value = if body.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(body).map_err(|e| bad(format!("body is not JSON: {e}")))?
    };
    match agent {
        Some(name) => call_as(db, &db.as_agent(&name)?, op, &args),
        None => call(db, op, &args),
    }
}

/// `POST /studio/api/<op>`: the Studio's calls (the `/v1` ops, plus `tables`, `status`, `sessions`; see `studio`) over
/// the server's own port, for a service that hosts the Studio's page itself (Chronos Cloud's dashboard). Off unless
/// `--studio-api`, and then only with the admin token: it acts as the database's owner, so the caller is the one that
/// decides which person may use it. A Studio call that names a path on this machine (`backup`) is refused by `studio`.
fn studio(db: &Arc<Db>, auth: &crate::Auth, req: &http::Request, (_, admin): Who, op: &str) -> http::Response {
    let json = |status, v: Value| http::Response {
        status,
        content_type: "application/json",
        body: v.to_string().into_bytes(),
        headers: String::new(),
    };
    if !auth.studio_api {
        return json(404, json!({ "error": "the Studio API is off: serve with --studio-api" }));
    }
    if !admin {
        return json(
            403,
            json!({ "error": "the Studio API takes the admin token: Authorization: Bearer <admin token>" }),
        );
    }
    if req.method != "POST" {
        return json(405, json!({ "error": format!("use POST /studio/api/{op} with a JSON body") }));
    }
    if op.is_empty() || op.contains('/') {
        return json(404, json!({ "error": format!("no such Studio call {op:?}") }));
    }
    let args: Value = match std::str::from_utf8(&req.body) {
        Ok(b) if b.trim().is_empty() => json!({}),
        Ok(b) => match serde_json::from_str(b) {
            Ok(v) => v,
            Err(e) => return json(400, json!({ "error": format!("body is not JSON: {e}") })),
        },
        Err(_) => return json(400, json!({ "error": "the body must be UTF-8 JSON" })),
    };
    // the page asks who it is before anything else (as the keyed Studio answers it: it has the owner's key)
    if op == "whoami" {
        return json(200, json!({ "mode": "key", "user": null }));
    }
    let (status, body) = crate::studio::serve_line(db, &json!({ "op": op, "args": args }));
    json(status, body)
}

/// `POST /mcp`: the MCP tools over HTTP (see `crate::mcp::http`), only ever as an agent: the one whose token came
/// with the request, or the guest (a client the server's token lets in, see `crate::Mode`). The admin token, and the
/// server's with `--unsafe`, are refused: an MCP client acting as the database's own user is `chronos mcp <folder>`
/// on its machine, where the OS says who started it.
fn mcp(db: &Arc<Db>, auth: &crate::Auth, req: &http::Request, (agent, admin): Who) -> http::Response {
    let json = |status, v: Value| http::Response {
        status,
        content_type: "application/json",
        body: v.to_string().into_bytes(),
        headers: String::new(),
    };
    let agent = if agent.is_none() && auth.guest(admin) { Some(chronos::GUEST.to_string()) } else { agent };
    if req.method != "POST" {
        return json(
            405,
            json!({ "error": "use POST /mcp with one JSON-RPC message as the body: replies come in the response, with no event stream" }),
        );
    }
    let Some(agent) = agent else {
        return json(
            403,
            json!({ "error": "MCP over HTTP acts as an agent: send an agent's token (CREATE AGENT makes one, and shows it once), \
                              or run chronos mcp <folder> on the database's machine" }),
        );
    };
    match crate::mcp::http(db, &agent, &req.body) {
        (status, Some(v)) => json(status, v),
        (status, None) => {
            http::Response { status, content_type: "application/json", body: vec![], headers: String::new() }
        }
    }
}

/// An agent's request: checked, then run as the database's own would be (logged as the agent's).
pub fn call_as(db: &Db, me: &chronos::Acting, op: &str, a: &Value) -> Result<Value, Fail> {
    // (`sql`, `simulate` and `replay` don't go through `call`: the same guard, first)
    private_worlds(db, a)?;
    let s = |k: &str| a.get(k).and_then(Value::as_str);
    let branch = s("branch").unwrap_or(chronos::MAIN);
    let _slot = if op == "sql" { None } else { db.slot(&me.agent)? }; // SQL takes one per statement
    match op {
        "get" | "find" | "world" | "branches" | "worlds" => me.may_read(branch)?,
        "history" | "check_reads" => me.may_see_changes(branch)?,
        // (its rows in conflict by key alone, and not one it may not read: `call` gives them whole)
        "live" if s("branch").is_some() => {
            me.may_see_changes(branch)?;
            return Ok(mask_live(db, &me.agent.name, db.live_status(branch, false)?));
        }
        "diff" => match s("to") {
            Some(to) => me.may_see_between(branch, to)?,
            None => me.may_see_changes(branch)?,
        },
        "put" | "delete" | "memory_update" | "memory_forget" => me.may_write(branch, 1)?,
        // its answer shows the near memories it found: reading too
        "memory_add" => {
            me.may_read(branch)?;
            me.may_write(branch, 1)?
        }
        "memory_history" => me.may_see_changes(branch)?,
        "memory_get" | "memory_search" | "memory_profile" => me.may_read(branch)?,
        "batch" => me.may_write(branch, a.get("rows").and_then(Value::as_array).map_or(0, Vec::len))?,
        "fork" => {
            let from = s("from").unwrap_or(chronos::MAIN);
            let name = s("name").filter(|n| !n.is_empty()).ok_or_else(|| bad("'name' is required (a string)"))?;
            let w = me.fork(from, name, a.get("meta").cloned().unwrap_or(Value::Null))?;
            return Ok(json!({ "ok": true, "world": world(&w) }));
        }
        "merge" if a.get("dry_run").and_then(Value::as_bool) == Some(true) => me.may_see_changes(branch)?,
        "merge" => match s("into") {
            Some(into) => me.may_merge_into(branch, into)?,
            None => me.may_merge(branch)?,
        },
        "discard" if a.get("cascade").and_then(Value::as_bool) == Some(true) => me.may_manage_tree(branch)?,
        "discard" | "set_meta" | "checkpoint" => me.may_manage(branch)?,
        "restore" => me.may_restore(branch)?,
        "undo_merge" => me.may_undo()?,
        "review" => {} // checked as it runs: the policy's reviewer, or an admin
        // certified merges: evidence is a change to the world, a proposal a merge's first step; deciding, merging
        // and withdrawing a proposal are checked as they run (never an agent's own approval)
        "attach_evidence" => me.may_write(branch, 0)?,
        "propose" => match s("into") {
            Some(into) => me.may_merge_into(branch, into)?,
            None => me.may_merge(branch)?,
        },
        "proposals" => me.may_list_all("proposals")?,
        "decide_proposal" | "merge_proposal" | "withdraw_proposal" => {}
        "sql" => return run_sql(db, a, Some(&me.agent.name)),
        "simulate" | "replay" => return simulate(db, op, a, Some(&me.agent.name)), // checked as it runs
        // every agent's results: the database's own user only (the admin token, or the server's with --unsafe)
        "merge_outcomes" => {
            return Err(fail(403, "merge outcomes are for the database's own user (the admin token), not an agent's"));
        }
        _ => me.may_admin()?,
    }
    row_security(db, Some(&me.agent.name), op, a)?;
    let mut out = call(db, op, a);
    if op == "merge"
        && let Err(Fail(409, body)) = &mut out
    {
        mask_conflicts(db, Some(&me.agent.name), a, body);
    }
    // any other refusal of the merge may quote rows (an attached database's versions, a unique key, what a merge check
    // found): for a caller that reads the world's masked columns masked, only what can't (see `withheld`)
    if op == "merge"
        && let Err(Fail(400 | 403 | 409, Value::String(m))) = &mut out
    {
        let mut hidden = merge_hidden(db, Some(&me.agent.name), a);
        // a merge check may read a masked table the world didn't change
        if hidden.is_empty() && m.contains("breaks merge check") && sql::reads_masked(db, Some(&me.agent.name)) {
            hidden.push("(tables a merge check reads)".into());
        }
        if !hidden.is_empty() {
            *m = withheld(m, &hidden);
        }
    }
    out
}

/// The tables the world of merge call `a` changed whose masked columns the caller reads masked, in it or in the
/// world it merges into (see `masks_in_merge`); on an error, a stand-in, so nothing is shown.
pub fn merge_hidden(db: &Db, agent: Option<&str>, a: &Value) -> Vec<String> {
    let branch = a.get("branch").and_then(Value::as_str).unwrap_or(chronos::MAIN);
    let target = merge_target(db, a);
    match db.diff_count(branch, None) {
        Ok(changed) => {
            changed.into_keys().filter(|t| masks_in_merge(db, agent, branch, target.as_deref(), t).0).collect()
        }
        Err(_) => vec!["(the world's tables)".into()],
    }
}

/// A merge's refusal `m`, for a caller that reads the masked columns of `hidden` (tables the world changed) masked:
/// what can't quote a row. Only the shape of its first line decides (rows come after it, and a row's text could say
/// anything): a conflict says how many (`N conflicts: ...`); a conflict with an attached database keeps that first
/// line (`N rows ... since main last had them ...`); a failed merge check, its name; what an agent may not do, in one
/// line that quotes nothing, stays; anything else only that it was refused.
pub fn withheld(m: &str, hidden: &[String]) -> String {
    let why = format!(
        "the rest isn't shown: the world changed {} with masked columns, which this caller reads masked (a person, or \
         an agent with 'unmask', sees it whole)",
        hidden.join(", ")
    );
    let first = m.lines().next().unwrap_or_default();
    let counted = |w: &str| {
        let (n, rest) = first.split_at(first.find(|c: char| !c.is_ascii_digit()).unwrap_or(first.len()));
        (!n.is_empty() && rest.starts_with(w)).then_some(n)
    };
    if let Some(n) = counted(" conflict")
        && first.contains("nothing was merged")
    {
        return format!(
            "{n} conflicts: both sides changed rows; nothing was merged. Their versions and keys aren't shown: {why}. \
             Settle them with resolve ours or theirs, or by columns"
        );
    }
    if counted(" row").is_some() && first.contains("since main last had them") {
        return format!("{first} {why}.");
    }
    // `merging <world> breaks merge check <name>, which finds <rows>; it breaks ...` (see `checks::broken`): the
    // first check's name, which comes before any row
    if let Some(rest) = first.strip_prefix("merging ")
        && let Some((world, after)) = rest.split_once(" breaks merge check ")
        && let Some(name) = after.split([',', ':', ' ', ';']).next().filter(|n| !n.is_empty())
    {
        return format!("merging {world} breaks merge check {name} (and maybe others); nothing was merged; {why}.");
    }
    // what an agent may not do, in one line that quotes nothing (`agent <name> may not ...: it needs '<right>'`)
    if !m.contains('\n') && m.starts_with("agent ") && m.contains(" may not ") && !m.contains(['{', '/', '"', '=', '(']) {
        return m.to_string();
    }
    format!("the merge was refused; nothing was merged; {why}.")
}



/// The world a merge call (`branch`, `into`) writes into: `into`, else the world's parent. None for main or a world
/// that isn't there (the merge refuses it).
pub fn merge_target(db: &Db, a: &Value) -> Option<String> {
    let s = |k: &str| a.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let branch = s("branch").unwrap_or(chronos::MAIN);
    s("into").map(String::from).or_else(|| db.branches().into_iter().find(|(n, _)| n == branch).and_then(|(_, p)| p))
}

/// Whether a caller reads the masked columns of `table` masked in world `branch` or `target` (as agent `agent`
/// without 'unmask'; None: a session that reads them masked with no agent acting), and whether its key is masked
/// too. On an error, both: the rows aren't shown.
pub fn masks_in_merge(db: &Db, agent: Option<&str>, branch: &str, target: Option<&str>, table: &str) -> (bool, bool) {
    let worlds = [Some(branch), target];
    let mut hide = false;
    let mut key = false;
    for w in worlds.into_iter().flatten() {
        let h = match agent {
            Some(agent) => sql::masks_hide(db, agent, w, &[table]),
            None => sql::masks_refuse(db, w, &[table]).map(|m| m.is_some()),
        };
        match h {
            Ok(false) => continue,
            Ok(true) => hide = true,
            Err(_) => return (true, true),
        }
        if sql::key_masked(db, w, table).unwrap_or(true) {
            key = true;
        }
    }
    (hide, key)
}

/// A merge refused for conflicts (409 `body`) answers with each row's versions: not those of tables whose masked
/// columns the caller reads masked in either world, which its merge was let through without showing (see
/// `row_security`). They read `(masked)`, and so does a key whose primary key has a masked column; the table and
/// which columns each side changed stay.
pub fn mask_conflicts(db: &Db, agent: Option<&str>, a: &Value, body: &mut Value) {
    let Some(cs) = body.get_mut("conflicts").and_then(Value::as_array_mut) else { return };
    let branch = a.get("branch").and_then(Value::as_str).unwrap_or(chronos::MAIN);
    let target = merge_target(db, a);
    for c in cs {
        let table = c["key"].as_str().and_then(|k| k.split_once('/')).map(|(t, _)| t.to_string());
        let (hide, key) = match &table {
            Some(t) => masks_in_merge(db, agent, branch, target.as_deref(), t),
            None => (true, true),
        };
        let Some(o) = c.as_object_mut() else { continue };
        if hide {
            for side in ["base", "ours", "theirs"] {
                if o.get(side).is_some_and(|v| !v.is_null()) {
                    o.insert(side.into(), json!("(masked)"));
                }
            }
        }
        if key {
            o.insert("key".into(), json!(format!("{}/(masked)", table.as_deref().unwrap_or("(masked)"))));
        }
    }
}

/// A live world's status as agent `agent` may see it: a row in conflict whose key has a masked column, or whose table
/// a policy limits for it, reads `table/(masked)`. Why the world is blocked and which reads went stale quote rows and
/// queries of any table, so they are withheld from an agent that some table of either world hides anything from.
fn mask_live(db: &Db, agent: &str, mut st: Value) -> Value {
    if !sql::row_security_possible(db) {
        return st;
    }
    let name = |k: &str| st[k].as_str().unwrap_or(chronos::MAIN).to_string();
    let worlds = [name("world"), name("parent")];
    // (what can't be told is hidden)
    let limited =
        |t: &str| worlds.iter().any(|w| !matches!(sql::row_security_refuses(db, agent, w, &[t], false), Ok(None)));
    // (its own changes are its tenant's: only what the texts quote may be another's)
    let others = |t: &str| worlds.iter().any(|w| !matches!(sql::tenant_refuses(db, agent, w, &[t], false), Ok(None)));
    let masked = |t: &str| masks_in_merge(db, Some(agent), &worlds[0], Some(&worlds[1]), t);
    for c in st["conflicts"].as_array_mut().into_iter().flatten() {
        let table = c["key"].as_str().and_then(|k| k.split_once('/')).map(|(t, _)| t.to_string());
        let hide = table.as_deref().is_none_or(|t| {
            let (hide, key) = masked(t);
            (hide && key) || limited(t)
        });
        if hide {
            c["key"] = json!(format!("{}/(masked)", table.as_deref().unwrap_or("(masked)")));
        }
    }
    let quotes = !st["reason"].is_null() && st["state"] == "blocked";
    let stale = st["stale_reads"].as_array().map_or(0, Vec::len);
    if !quotes && stale == 0 {
        return st;
    }
    let hidden = worlds.iter().any(|w| match sql::tables(db, w) {
        Ok(all) => all.iter().any(|t| masked(&t.name).0 || limited(&t.name) || others(&t.name)),
        Err(_) => true,
    });
    if hidden {
        let why = "not shown: it may quote rows this agent reads masked or not at all (a person sees it whole)";
        if quotes {
            st["reason"] = json!(why);
        }
        if stale > 0 {
            st["stale_reads"] = json!(vec![why; stale]);
        }
    }
    st
}

/// Row-level security for an agent's call of the row API, which reads and writes rows as they are:
/// 403 (42501) when a policy limits the agent's role (a role of its name) on a table whose rows `op`
/// reads or writes (get, find, put, delete, batch; diff and merge: the tables the world changed).
/// SQL applies the policies instead.
/// `agent` None: a session that reads masked columns masked with no agent acting (see `sql::masks_refuse`).
pub fn row_security(db: &Db, agent: Option<&str>, op: &str, a: &Value) -> Result<(), Fail> {
    // the privileges the same SQL would need, first: they hold whether or not any table has row security
    if let Some(agent) = agent {
        grants(db, agent, op, a)?;
    }
    if !sql::row_security_possible(db) {
        return Ok(());
    }
    let s = |k: &str| a.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let branch = s("branch").unwrap_or(chronos::MAIN);
    let target: Option<String>;
    let (tables, worlds): (Vec<String>, Vec<&str>) = match op {
        "get" | "put" | "delete" | "find" => (s("table").map(String::from).into_iter().collect(), vec![branch]),
        // the memory ops read and write their table's rows as they are, as the row ops do
        op if op.starts_with("memory_") => (vec![s("table").unwrap_or(chronos::memory::TABLE).to_string()], vec![branch]),
        "batch" => {
            let rows = a.get("rows").and_then(Value::as_array).into_iter().flatten();
            (rows.filter_map(|r| r.get("table").and_then(Value::as_str)).map(String::from).collect(), vec![branch])
        }
        "diff" => (
            db.diff_count(branch, s("to"))?.into_keys().collect(),
            [Some(branch), s("to")].into_iter().flatten().collect(),
        ),
        // the world it merges into: `into`, else its parent, whose policies apply to what lands there
        "merge" | "merge_preview" => {
            target = merge_target(db, a);
            (db.diff_count(branch, None)?.into_keys().collect(), [Some(branch), target.as_deref()].into_iter().flatten().collect())
        }
        _ => return Ok(()),
    };
    let names: Vec<&str> = tables.iter().map(String::as_str).collect();
    let rows_as_they_are = !matches!(op, "diff" | "merge" | "merge_preview");
    // a merge writes the world's rows and answers with counts, so masked columns don't stop it (an agent that may not
    // read them may still change them); its dry run shows the rows, and does. (A conflict's rows aren't shown either:
    // see `call_as`.)
    let shows_rows = op != "merge" || a.get("dry_run").and_then(Value::as_bool) == Some(true);
    // (a table shared by every tenant reads whole for an agent held to one, and isn't written: see
    // `sql::tenant_refuses`)
    let writes = matches!(op, "put" | "delete" | "batch" | "memory_add" | "memory_update" | "memory_forget");
    for w in worlds {
        let refused = match agent {
            Some(agent) if rows_as_they_are => match sql::tenant_refuses(db, agent, w, &names, writes) {
                Ok(None) => sql::row_security_refuses(db, agent, w, &names, shows_rows),
                other => other,
            },
            Some(agent) => sql::row_security_refuses(db, agent, w, &names, shows_rows),
            None if shows_rows => sql::masks_refuse(db, w, &names),
            None => Ok(None),
        };
        match refused {
            Ok(None) => {}
            Ok(Some(m)) => return Err(Fail(403, json!({ "message": m, "code": "42501" }))),
            Err(e) => return Err(Fail(400, json!({ "message": e.message, "code": e.code }))),
        }
    }
    Ok(())
}

/// The table and column privileges an agent's row op (get, find, put, delete, batch) needs, as the same SQL statement
/// would need them of the role of its name (see `sql::grants_refuse`): 403 (42501) without them.
fn grants(db: &Db, agent: &str, op: &str, a: &Value) -> Result<(), Fail> {
    let s = |k: &str| a.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let branch = s("branch").unwrap_or(chronos::MAIN);
    let fields = |r: Option<&Value>| -> Vec<String> {
        r.and_then(Value::as_object).map(|o| o.keys().cloned().collect()).unwrap_or_default()
    };
    let mut asks: Vec<(&str, String, Vec<String>)> = vec![];
    match op {
        "get" | "find" | "delete" => asks.extend(s("table").map(|t| (op, t.to_string(), vec![]))),
        "put" => asks.extend(s("table").map(|t| ("put", t.to_string(), fields(a.get("record"))))),
        "batch" => {
            for r in a.get("rows").and_then(Value::as_array).into_iter().flatten() {
                let Some(t) = r.get("table").and_then(Value::as_str) else { continue };
                match r.get("record") {
                    None | Some(Value::Null) => asks.push(("delete", t.to_string(), vec![])),
                    rec => asks.push(("put", t.to_string(), fields(rec))),
                }
            }
        }
        _ => return Ok(()),
    }
    for (op, t, cols) in asks {
        if let Err(e) = sql::grants_refuse(db, agent, branch, op, &t, &cols) {
            let status = if e.code == "42501" { 403 } else { 400 };
            return Err(Fail(status, json!({ "message": e.message, "code": e.code })));
        }
    }
    Ok(())
}

/// The `sql` op: one result per statement. With `agent`, it runs as that agent.
fn run_sql(db: &Db, a: &Value, agent: Option<&str>) -> Result<Value, Fail> {
    let branch = a.get("branch").and_then(Value::as_str).unwrap_or(chronos::MAIN);
    // an agent's statements are checked one by one, as over the Postgres port
    let mut session = crate::Closing(sql::Session::new(branch), db); // closed however this ends
    session.0.agent = agent.map(String::from);
    session.0.remote = true; // a client of the server: main's protection stays on for it
    session.0.client = Some(agent.unwrap_or("http").to_string()); // its reads are recorded (see `chronos::Read`)
    // `"confined": true`: its own world only (no merge, switch or statement on other worlds, roles, agents or
    // settings), for a caller that relays SQL it did not write (a gateway's run). Only ever narrows what it may do.
    session.0.confined = a.get("confined").and_then(Value::as_bool).unwrap_or(false);
    sql_in(db, a, session)
}

/// The `sql` op as role `role` (a Studio signed in with it): its statements run with the role's
/// privileges, as over the Postgres port (GRANTs, row-level security, what SET ROLE may become),
/// and it needs CONNECT on the world, as a connection to it does.
/// `oid` is the role's when it signed in: a name that is no longer that role (dropped, or dropped and made again) is
/// refused (401), never logged in as what the name is now (no role at all: the bootstrap superuser).
pub fn run_sql_as_role(db: &Db, a: &Value, role: &str, oid: i64) -> Result<Value, Fail> {
    private_worlds(db, a)?;
    let branch = a.get("branch").and_then(Value::as_str).unwrap_or(chronos::MAIN);
    let mut session = crate::Closing(sql::Session::new(branch), db);
    session.0.remote = true; // signed in over the network
    session.0.user = Some(role.to_string()); // current_user, session_user
    session.0.client = Some(role.to_string());
    log_in_as(db, &mut session.0, role, oid)?;
    session.0.may_connect(db).map_err(sql_fail)?;
    sql_in(db, a, session)
}

/// `session` logged in as role `role`, which must still be the role with oid `oid`: 401 (28000) if it isn't.
pub fn log_in_as(db: &Db, session: &mut sql::Session, role: &str, oid: i64) -> Result<(), Fail> {
    session.log_in(db, role).map_err(sql_fail)?;
    if session.login_role() != Some(oid) {
        let message = format!("role \"{role}\" is no longer the role that signed in: sign in again");
        return Err(Fail(401, json!({ "message": message, "code": "28000" })));
    }
    Ok(())
}

/// A SQL error as the `sql` op replies with it.
pub fn sql_fail(e: sql::SqlError) -> Fail {
    let status = match e.code {
        "42501" => 403,
        "53400" | "53300" => 429,
        "53200" => 413,
        "53100" => 507,
        c if c.starts_with("23") => 409,
        "3D000" | "42P01" => 404,
        c if c.starts_with("58") || c.starts_with("XX") => 500,
        _ => 400,
    };
    let mut body = json!({ "message": e.message, "code": e.code });
    // what a constraint violation names, as Postgres's ErrorResponse fields (`err.constraint` in node-postgres)
    if let Some(i) = &e.info {
        for (k, v) in [
            ("detail", &i.detail),
            ("hint", &i.hint),
            ("schema", &i.schema),
            ("table", &i.table),
            ("column", &i.column),
            ("constraint", &i.constraint),
        ] {
            if let Some(v) = v {
                body[k] = json!(v);
            }
        }
    }
    Fail(status, body)
}

/// Runs the `sql` op's statements in `session`, closed once they have run.
fn sql_in(db: &Db, a: &Value, mut session: crate::Closing<'_>) -> Result<Value, Fail> {
    let s = |k: &str| a.get(k).and_then(Value::as_str);
    let need = |k: &str| s(k).filter(|v| !v.is_empty()).ok_or_else(|| bad(format!("'{k}' is required (a string)")));
    let branch = s("branch").unwrap_or(chronos::MAIN);
    // {"sql": "select ... where id = $1", "params": [5]} -> one result per statement
    let params = match a.get("params") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(ps)) => ps.iter().map(sql::Value::from_json).collect(),
        Some(_) => return Err(bad("'params' must be an array of values for $1, $2, ...")),
    };
    // (several statements are one implicit transaction, as a simple Query over the Postgres port: all or nothing)
    let outs = session.0.run_script(db, need("sql")?, &params);
    drop(session);
    let outs = outs.map_err(sql_fail)?;
    // writes return the branch version, like put (clients pass it to merge)
    let wrote = outs.iter().any(|o| !o.tag.starts_with("SELECT") && o.tag != "SET");
    let version = if wrote { Some(db.version(branch)?) } else { None };
    let results: Vec<Value> = outs
        .into_iter()
        .map(|o| {
            let cols: Vec<&(String, sql::Type)> = o.columns.iter().flatten().collect();
            let rows: Vec<Value> = o
                .rows
                .iter()
                .map(|r| Value::Object(cols.iter().zip(r).map(|((n, t), v)| (n.clone(), cell(v, *t))).collect()))
                .collect();
            let names: Vec<&str> = cols.iter().map(|(n, _)| n.as_str()).collect();
            let types: Vec<String> = cols.iter().map(|(_, t)| t.pg_name().into_owned()).collect();
            json!({ "command": o.tag, "columns": names, "types": types, "rows": rows })
        })
        .collect();
    Ok(json!({ "results": results, "version": version }))
}

/// A SQL result's value as the `sql` op sends it: a numeric as its text, which keeps its scale (`15.00`) and every
/// digit (JSON readers take numbers as doubles); a real with float4's own digits (see `sql::Value::to_json_as`).
fn cell(v: &sql::Value, ty: sql::Type) -> Value {
    match v {
        sql::Value::Numeric(_) => Value::String(v.to_text()),
        v => v.to_json_as(ty),
    }
}

/// A simulation from a request: `from` (default main), `worlds`, `prefix`, `script`, `score`,
/// and optionally `keep` (a number, or "all"), `order` ("desc" or "asc"), `seed` and `threads`.
pub fn sim_spec(a: &Value) -> Result<chronos::Simulate, String> {
    let s = |k: &str| a.get(k).and_then(Value::as_str);
    let need = |k: &str, what: &str| s(k).filter(|v| !v.is_empty()).ok_or_else(|| format!("'{k}' is required: {what}"));
    let worlds = a.get("worlds").and_then(Value::as_u64).filter(|n| *n > 0);
    let worlds = worlds.ok_or("'worlds' is required: how many worlds to run")?;
    let mut spec = chronos::Simulate::new(
        s("from").unwrap_or(chronos::MAIN),
        worlds as usize,
        need("prefix", "world i is named <prefix>_<i>")?,
        need("script", "the SQL to run in each world ($1: its index, $2: its seed)")?,
        need("score", "a SELECT giving each world's score")?,
    );
    spec.ascending = match s("order") {
        None | Some("desc") => false,
        Some("asc") => true,
        Some(o) => return Err(format!("'order' must be desc (highest score best) or asc, not '{o}'")),
    };
    spec.keep = match a.get("keep") {
        None | Some(Value::Null) => None,
        Some(Value::String(k)) if k == "all" => None,
        Some(k) => Some(k.as_u64().ok_or("'keep' must be a number of worlds, or \"all\"")? as usize),
    };
    spec.seed = match a.get("seed") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_i64().ok_or("'seed' must be an integer")?,
    };
    spec.threads = a.get("threads").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok(spec)
}

/// The `simulate` and `replay` ops. With `agent`, they run as that agent: its worlds, its quotas.
fn simulate(db: &Db, op: &str, a: &Value, agent: Option<&str>) -> Result<Value, Fail> {
    if op == "replay" {
        let world = a.get("world").and_then(Value::as_str).ok_or_else(|| bad("'world' is required (a string)"))?;
        let r = db.replay(world, a.get("as").and_then(Value::as_str), agent)?;
        return Ok(json!({
            "world": r.world, "replay": r.replay, "identical": r.identical, "rows_differing": r.rows_differing,
            "score": r.score, "recorded_score": r.recorded, "error": r.error,
        }));
    }
    let mut spec = sim_spec(a).map_err(bad)?;
    spec.agent = agent.map(String::from);
    let r = db.simulate(&spec)?;
    let worlds: Vec<Value> = r
        .worlds
        .iter()
        .map(|w| {
            json!({
                "world": w.name, "id": w.id, "index": w.index, "seed": w.seed, "score": w.score, "error": w.error,
                "kept": w.kept,
            })
        })
        .collect();
    Ok(json!({
        "worlds": worlds, "base": r.base, "at": r.at,
        "timings": { "fork_ms": r.fork_ms, "run_ms": r.run_ms, "discard_ms": r.discard_ms, "total_ms": r.total_ms },
    }))
}

/// A world as JSON: its name, ID, lineage, version and metadata.
fn world(w: &chronos::World) -> Value {
    json!({
        "name": w.name, "id": w.id, "parent": w.parent, "depth": w.depth,
        "created": w.created, "version": w.version, "flagged": w.flagged, "meta": w.meta,
        "owner": w.owner, "expires": w.expires, "active": w.active, "pinned": w.pinned, "scope": w.scope,
        "checkpoints": w.checkpoints.iter().map(|(n, t)| json!({ "name": n, "at": t })).collect::<Vec<_>>(),
    })
}

/// An agent as JSON (never its token).
fn agent(a: &chronos::Agent) -> Value {
    json!({
        "name": a.name, "id": a.id, "can": a.can.iter().map(|c| c.name()).collect::<Vec<_>>(),
        "max_worlds": a.max_worlds, "writes_per_minute": a.writes_per_minute, "max_changes": a.max_changes,
        "world_ttl": a.world_ttl, "max_query_ms": a.max_query_ms, "max_concurrent": a.max_concurrent,
        "max_memory_mb": a.max_memory_mb, "max_idle_ms": a.max_idle_ms, "max_threads": a.max_threads, "priority": a.priority.name(), "created": a.created, "disabled": a.disabled, "policy": a.policy,
        "tenant": a.tenant_sql(), "expires": (a.expires > 0).then_some(a.expires),
        // whom its worlds are written back to Postgres as: the role, and the settings' names (their values may be an
        // end user's claims, shown to no one)
        "pg_role": a.act_as.as_ref().and_then(|w| w["role"].as_str()),
        "pg_settings": a.act_as.as_ref().map(|w| w["settings"].as_object().map_or(vec![], |o| o.keys().cloned().collect::<Vec<_>>())),
        // made before agents had SCRAM verifiers: one login over HTTP with its token makes it one (see `admit`)
        "needs_http_login": a.verifier().is_none(),
    })
}

/// An agent's settings from a request: `can` (a list), quotas, limits and `world_ttl` (ms) as numbers.
fn agent_spec(a: &Value) -> Result<chronos::AgentSpec, Fail> {
    let num = |k: &str| a.get(k).and_then(Value::as_u64);
    let can = match a.get("can") {
        None | Some(Value::Null) => None,
        Some(Value::Array(cs)) => Some(
            cs.iter()
                .map(|c| c.as_str().and_then(chronos::Can::parse).ok_or_else(|| bad(format!("{c} isn't a capability"))))
                .collect::<Result<Vec<_>, Fail>>()?,
        ),
        Some(_) => return Err(bad("'can' must be a list like [\"read\", \"fork\"]")),
    };
    let policy = match a.get("policy") {
        None => None,
        Some(Value::Null) => Some(String::new()), // none
        Some(Value::String(p)) => Some(p.clone()),
        Some(_) => return Err(bad("'policy' must be a merge policy's name, or null for none")),
    };
    let priority = match a.get("priority") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) => Some(
            chronos::Priority::parse(p).ok_or_else(|| bad(format!("priority must be 'normal' or 'low', not '{p}'")))?,
        ),
        Some(_) => return Err(bad("'priority' must be 'normal' or 'low'")),
    };
    Ok(chronos::AgentSpec {
        can,
        max_worlds: num("max_worlds"),
        writes_per_minute: num("writes_per_minute"),
        max_changes: num("max_changes"),
        world_ttl: num("world_ttl"),
        max_query_ms: num("max_query_ms"),
        max_concurrent: num("max_concurrent"),
        max_memory_mb: num("max_memory_mb"),
        max_idle_ms: num("max_idle_ms"),
        max_threads: num("max_threads"),
        priority,
        max_depth: num("max_depth"),
        max_children: num("max_children"),
        disabled: a.get("disabled").and_then(Value::as_bool),
        policy,
        tenant: a.get("tenant").cloned(),
        valid_for: num("valid_for"),
        pg_role: match a.get("pg_role") {
            None => None,
            Some(Value::Null) => Some(String::new()), // none
            Some(Value::String(r)) => Some(r.clone()),
            Some(_) => return Err(bad("'pg_role' must be a Postgres role's name, or null for none")),
        },
        pg_settings: a.get("pg_settings").cloned(),
    })
}

/// Rows are stored as canonical JSON text; replies carry them as JSON again.
fn row(v: &str) -> Value {
    serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.into()))
}

fn key(table: &str, id: &str) -> Result<String, Fail> {
    // (an id may be empty: `t/`, a SQL table's row whose text key is '')
    if table.is_empty() || table.contains('/') {
        return Err(bad("table must be non-empty, and can't contain '/'"));
    }
    if chronos::reserved_table(table) {
        return Err(fail(403, "tables starting with _sonos are the database's own; see the agents and worlds ops"));
    }
    Ok(format!("{table}/{id}"))
}

/// A session's transaction world (`_tx_*`) is its own, whoever asks: 404 for a request that names one
/// (as a world, as one at a moment `w@...`, or as the world a replay makes), as for a world that isn't.
pub(crate) fn private_worlds(db: &Db, a: &Value) -> Result<(), Fail> {
    let s = |k: &str| a.get(k).and_then(Value::as_str);
    let private = |w: &&str| db.private_world(w) || db.private_world(w.split_once('@').map_or(*w, |(n, _)| n));
    match ["branch", "from", "into", "name", "world", "as", "to"].iter().filter_map(|k| s(k)).find(private) {
        Some(w) => Err(fail(404, format!("no world {w}"))),
        None => Ok(()),
    }
}

pub fn call(db: &Db, op: &str, a: &Value) -> Result<Value, Fail> {
    let out = call_op(db, op, a);
    // what a durable world read through this call is on disk before the answer goes out (see `Db::persist_reads`)
    db.persist_reads(a.get("branch").and_then(Value::as_str).unwrap_or(chronos::MAIN));
    out
}

fn call_op(db: &Db, op: &str, a: &Value) -> Result<Value, Fail> {
    let s = |k: &str| a.get(k).and_then(Value::as_str);
    let need = |k: &str| s(k).filter(|v| !v.is_empty()).ok_or_else(|| bad(format!("'{k}' is required (a string)")));
    // a session's transaction world is its own, whoever asks (agents are refused by their checks too)
    private_worlds(db, a)?;
    let branch = s("branch").unwrap_or(chronos::MAIN);
    let id_of = |k: &str| k.split_once('/').map_or(k, |(_, id)| id).to_string();
    // (a row's id, which may be the empty text)
    let id = || s("id").ok_or_else(|| bad("'id' is required (a string)"));
    match op {
        // agent memory (see `chronos::memory`): the op's JSON answer as it is
        op if op.strip_prefix("memory_").is_some_and(|m| chronos::memory::OPS.contains(&m)) => {
            Ok(chronos::memory::call(db, branch, &op["memory_".len()..], a)?)
        }
        "get" => {
            let (t, id) = (need("table")?, id()?);
            match db.get(branch, &chronos::sql::row_key_of(db, branch, &key(t, id)?))? {
                Some(v) => Ok(json!({ "id": id, "row": row(&v) })),
                None => Err(fail(404, format!("no row {t}/{id} on {branch}"))),
            }
        }
        "put" => {
            let rec = a.get("record").filter(|r| r.is_object()).ok_or_else(|| bad("'record' must be a JSON object"))?;
            let k = chronos::sql::row_key_of(db, branch, &key(need("table")?, id()?)?);
            let version = db.put(branch, &k, &rec.to_string())?;
            Ok(json!({ "ok": true, "version": version }))
        }
        "delete" => {
            let k = chronos::sql::row_key_of(db, branch, &key(need("table")?, id()?)?);
            if db.get(branch, &k)?.is_none() {
                return Err(fail(404, format!("no row {k} on {branch}")));
            }
            let version = db.del(branch, &k)?;
            Ok(json!({ "ok": true, "version": version }))
        }
        "batch" => {
            // [{"table", "id", "record": {...} | null}], applied atomically
            let rows = a.get("rows").and_then(Value::as_array).ok_or_else(|| bad("'rows' must be an array"))?;
            let mut items = vec![];
            for r in rows {
                let t = r.get("table").and_then(Value::as_str).unwrap_or("");
                let id = r.get("id").and_then(Value::as_str).ok_or_else(|| bad("each row needs an 'id' (a string)"))?;
                let rec = match r.get("record") {
                    None | Some(Value::Null) => None,
                    Some(o) if o.is_object() => Some(o.to_string()),
                    Some(_) => return Err(bad("each record must be a JSON object, or null to delete")),
                };
                items.push((chronos::sql::row_key_of(db, branch, &key(t, id)?), rec));
            }
            let refs: Vec<(&str, Option<&str>)> = items.iter().map(|(k, v)| (k.as_str(), v.as_deref())).collect();
            let version = db.batch(branch, &refs)?;
            Ok(json!({ "ok": true, "count": items.len(), "version": version }))
        }
        "find" => {
            let filters = match a.get("where") {
                None | Some(Value::Null) => vec![],
                Some(Value::Object(o)) => o.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                Some(_) => return Err(bad("'where' must be an object of field: value")),
            };
            let vector = match (s("vector_field"), a.get("vector")) {
                (Some(f), Some(v)) => Some((
                    f.to_string(),
                    serde_json::from_value::<Vec<f32>>(v.clone())
                        .map_err(|_| bad("'vector' must be an array of numbers"))?,
                )),
                (None, None) => None,
                _ => return Err(bad("give both 'vector' and 'vector_field'")),
            };
            let q = Query {
                table: need("table")?.into(),
                filters,
                text: s("text").map(String::from),
                vector,
                k: a.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize,
                offset: a.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize,
                ef: a.get("ef").and_then(Value::as_u64).unwrap_or(0) as usize,
            };
            let (total, hits) = db.find(branch, &q)?;
            let next = (q.offset.saturating_add(hits.len()) < total && hits.len() == q.k).then(|| q.offset + q.k);
            let hits: Vec<Value> = hits
                .into_iter()
                .map(|h| json!({ "id": chronos::sql::show_id(&id_of(&h.key)), "score": h.score, "row": row(&h.row) }))
                .collect();
            Ok(json!({ "total": total, "hits": hits, "next_offset": next }))
        }
        "fork" => {
            let from = db.world(s("from").unwrap_or(chronos::MAIN))?.name; // a name or a world's ID
            let w = db.fork_with(&from, need("name")?, a.get("meta").cloned().unwrap_or(Value::Null))?;
            Ok(json!({ "ok": true, "world": world(&w) }))
        }
        "branches" | "worlds" => {
            let b: Vec<Value> = db.visible_worlds().iter().filter(|w| !w.name.starts_with("_tx_")).map(world).collect();
            Ok(json!({ "branches": b }))
        }
        "world" => Ok(world(&db.world(need("branch")?)?)),
        "set_meta" => {
            let meta = a.get("meta").cloned().ok_or_else(|| bad("'meta' must be a JSON object"))?;
            Ok(world(&db.set_meta(&db.world(need("branch")?)?.name, meta)?))
        }
        "history" => {
            let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let events: Vec<Value> = db
                .history(&db.world(need("branch")?)?.name, limit)?
                .into_iter()
                .map(|e| json!({ "at": e.at, "world": e.world, "event": e.what, "rows": e.rows }))
                .collect();
            Ok(json!({ "events": events }))
        }
        "create_agent" | "alter_agent" => {
            let name = need("name")?;
            let spec = agent_spec(a)?;
            if op == "create_agent" {
                let (ag, token) = db.create_agent(name, &spec)?;
                return Ok(json!({ "agent": agent(&ag), "token": token }));
            }
            Ok(json!({ "agent": agent(&db.alter_agent(name, &spec)?) }))
        }
        "drop_agent" => {
            db.drop_agent(need("name")?)?;
            Ok(json!({ "ok": true }))
        }
        "agents" => Ok(json!({ "agents": db.agents()?.iter().map(agent).collect::<Vec<_>>() })),
        "audit" => {
            let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let events: Vec<Value> = db
                .audit(s("agent"), limit)?
                .into_iter()
                .map(|e| {
                    json!({ "at": e.at, "agent": e.agent, "world": e.world, "action": e.action, "rows": e.rows, "run": e.run })
                })
                .collect();
            Ok(json!({ "events": events }))
        }
        // what a world that checks its reads read that changed since its fork, nothing changed (see `check_reads`)
        "check_reads" => {
            let b = db.world(need("branch")?)?.name;
            let changed: Vec<Value> = db
                .reads_changed(&b)?
                .into_iter()
                .map(|(against, why)| json!({ "checked_against": against, "changed": why }))
                .collect();
            Ok(json!({ "ok": true, "branch": b, "stale": !changed.is_empty(), "changed": changed }))
        }
        "merge_outcomes" => {
            let by_policy = s("by") == Some("policy");
            let out = db.merge_outcomes(by_policy)?;
            let rows: Vec<Value> = out
                .rows
                .iter()
                .map(|o| {
                    let mut r = json!({
                        "worlds": o.worlds, "on_rules": o.on_rules, "no_policy": o.no_policy, "approved": o.approved,
                        "rejected": o.rejected, "discarded": o.discarded, "open": o.open,
                        "partly_merged": o.partly_merged, "before_window": o.before_window, "conflicts": o.conflicts,
                        "stale_reads": o.stale_reads, "check_refusals": o.check_refusals, "holds": o.holds,
                        "effects_discarded": o.effects_discarded, "refusals_capped": o.refusals_capped,
                        "rules_rate": o.rules_rate(),
                    });
                    let name = (!o.name.is_empty()).then(|| o.name.clone());
                    if by_policy {
                        r["policy"] = json!(name);
                    } else {
                        r["agent"] = json!(name);
                        r["policy"] = json!((!o.policy.is_empty()).then(|| o.policy.clone()));
                    }
                    r
                })
                .collect();
            // with no log (in memory) there is no window: since is null
            Ok(json!({ "since": (out.since > 0).then_some(out.since), "outcomes": rows }))
        }
        "backup" => {
            // a path on the server's machine: refused where SQL's BACKUP is (`serve --studio-api`, see NO_SERVER_PATHS)
            if sql::NO_SERVER_PATHS.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(fail(
                    403,
                    "backup names a path on the server's machine, which --studio-api refuses: run chronos <folder> backup <dir>",
                ));
            }
            let b = db.backup(need("to")?).map_err(Error::from)?;
            Ok(json!({ "files": b.files, "bytes": b.bytes }))
        }
        "verify" => {
            let v = db.verify().map_err(Error::from)?;
            let found: Vec<_> =
                db.constraint_violations()?.into_iter().map(|(w, p)| json!({ "world": w, "problem": p })).collect();
            Ok(json!({ "pages": v.pages, "bytes": v.bytes, "log_records": v.log_records, "violations": found }))
        }
        "checkpoint" => {
            let at = db.checkpoint_world(need("branch")?, need("name")?)?;
            Ok(json!({ "ok": true, "at": at }))
        }
        // worlds that follow their parent: where each is, and its rows in conflict (see `live`)
        "live" => match a.get("branch").and_then(Value::as_str) {
            Some(b) => Ok(db.live_status(b, true)?),
            None => {
                let all = db.live_worlds().into_iter().filter_map(|w| db.live_status(&w, false).ok());
                Ok(json!({ "worlds": all.collect::<Vec<_>>(), "source": db.live_source() }))
            }
        },
        // a folder attached to Postgres: main takes Postgres's rows as they are now (see chronos::attach::refresh)
        "refresh" => match db.attached() {
            None => Err(fail(409, "this folder isn't attached to a database (chronos attach makes one that is)")),
            Some(_) => chronos::attach::refresh(db).map(|r| r.to_json()).map_err(|e| fail(502, e)),
        },
        // what the folder is attached to, and how old main's rows are (no secret)
        "attached" => Ok(match db.attached() {
            None => json!({ "attached": false }),
            Some(att) => {
                json!({
                    "attached": true,
                    "source": att.source(),
                    // which database that is, and what it can do besides the write-back and the refresh
                    "kind": att.kind().as_str(),
                    "capabilities": att.capabilities().to_json(),
                    // whether each merge's rows are kept in the source to undo it by, and for how long
                    "undo": {"ready": att.keeps_undo(), "window_days": chronos::attach::window_days()},
                    "copied_at": att.at,
                    "refreshed_at": att.refreshed_at(),
                    "as_of": att.as_of(),
                    "pending": att.pending(),
                    "tables": att.tables().iter().map(|t| json!({
                        "name": t.name,
                        "sql": t.sql,
                        // the table's name in the source's SQL ("postgres": the same, its name before MySQL)
                        "source_table": t.pg,
                        "postgres": t.pg,
                        // whether a world may insert rows (not where the source alone numbers them, in a way
                        // this folder can't follow)
                        "inserts": t.seqs.iter().all(|sq| sq.pg.is_some()),
                        "key": t.key.iter().map(|&i| t.cols[i].name.clone()).collect::<Vec<_>>(),
                        "columns": ({
                            // (masked ones with how: SET MASKED on main)
                            let m = chronos::attach::masks(db, t);
                            t.cols.iter().map(|c| {
                                let mut j = json!({"name": c.name, "type": c.ty});
                                if let Some((_, how)) = m.iter().find(|(n, _)| *n == c.name) {
                                    j["mask"] = json!(how);
                                }
                                j
                            }).collect::<Vec<_>>()
                        }),
                    })).collect::<Vec<_>>(),
                })
            }
        }),
        "attach_evidence" => {
            // {branch, kind, uri, sha256, note}, or {branch, evidence: {kind, uri, sha256, note}}
            let mut spec = match a.get("evidence") {
                None | Some(Value::Null) => serde_json::Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => return Err(bad("'evidence' must be an object: {kind, uri, sha256, note}")),
            };
            for k in ["kind", "uri", "sha256", "note"] {
                if let Some(v) = a.get(k).filter(|v| !v.is_null()) {
                    spec.insert(k.into(), v.clone());
                }
            }
            let item = db.attach_evidence(need("branch")?, &Value::Object(spec))?;
            Ok(json!({ "ok": true, "evidence": item }))
        }
        "propose" => {
            let mut p = db.propose_merge(need("branch")?, s("into"))?;
            if let Some(m) = p.as_object_mut() {
                m.remove("reads"); // what it read: kept for its certificate, shown as the certificate's part
            }
            Ok(json!({ "ok": true, "proposal": p }))
        }
        "proposals" => Ok(json!({ "proposals": db.proposals()? })),
        "decide_proposal" => {
            let approve = match need("verdict")? {
                "approve" => true,
                "reject" => false,
                v => return Err(bad(format!("'verdict' must be approve or reject, not '{v}'"))),
            };
            db.decide_proposal(need("id")?, approve, s("reason").unwrap_or(""), None)?;
            Ok(json!({ "ok": true }))
        }
        "withdraw_proposal" => {
            db.withdraw_proposal(need("id")?)?;
            Ok(json!({ "ok": true }))
        }
        "merge_proposal" => Ok(json!({ "ok": true, "merged": db.merge_proposal(need("id")?)? })),
        "review" => {
            let verdict = match need("verdict")? {
                "approve" => chronos::Verdict::Approve,
                "reject" => chronos::Verdict::Reject,
                "pass" => chronos::Verdict::Pass,
                v => return Err(bad(format!("'verdict' must be approve, reject or pass, not '{v}'"))),
            };
            let n = db.decide_review(need("branch")?, verdict, s("reason").unwrap_or(""))?;
            let mut out = json!({ "ok": true, "merged": n });
            if let Some(id) = chronos::attach::take_merge_id() {
                out["merge"] = json!(id);
            }
            Ok(out)
        }
        // by the merges' ids (a folder attached to a database): the rows each wrote, kept there, put back through it
        "undo_merge" if a.get("ids").is_some() => {
            let ids: Vec<String> = a["ids"]
                .as_array()
                .ok_or_else(|| bad("'ids' must be a list of merge ids"))?
                .iter()
                .map(|v| v.as_str().map(String::from).ok_or_else(|| bad("'ids' must be a list of merge ids")))
                .collect::<Result<_, _>>()?;
            let flag = |k: &str| a.get(k).and_then(Value::as_bool) == Some(true);
            let o = chronos::attach::UndoOptions {
                skip_changed: flag("skip_changed"),
                dry_run: flag("dry_run"),
                allow_cascade: flag("allow_cascade"),
            };
            // rows changed since (40001) and a cascade (2BP01) answer 409 with their code: a caller tells them apart
            let u = db.undo_merges(&ids, o).map_err(|e| match &e {
                Error::Constraint { code, message } if *code == "40001" || *code == chronos::attach::CASCADE => {
                    Fail(409, json!({ "message": message, "code": code }))
                }
                _ => e.into(),
            })?;
            let effects: Vec<Value> =
                u.effects.iter().map(|e| json!({ "id": e.id, "channel": e.channel, "state": e.state })).collect();
            let rows: Vec<Value> = u
                .rows
                .iter()
                .map(|r| {
                    json!({ "merge": r.merge, "table": r.table, "op": r.op, "key": r.key, "before": r.before,
                            "after": r.after, "status": r.status, "now": r.now })
                })
                .collect();
            Ok(
                json!({ "ok": true, "dry_run": u.dry_run, "undone": u.undone, "skipped": u.skipped, "already": u.already, "merge": u.merge,
                       "rows": rows, "cascades": u.cascades, "effects_not_undone": effects }),
            )
        }
        "undo_merge" => {
            let skip = a.get("skip_changed").and_then(Value::as_bool) == Some(true);
            let u = db.undo_merge(need("branch")?, skip)?;
            let effects: Vec<Value> =
                u.effects.iter().map(|e| json!({ "id": e.id, "channel": e.channel, "state": e.state })).collect();
            Ok(json!({ "ok": true, "parent": u.parent, "at": u.at, "undone": u.rows, "skipped": u.skipped,
                       "effects_not_undone": effects }))
        }
        "restore" if s("checkpoint").is_some() => {
            let b = db.world(need("branch")?)?.name;
            let t = db.checkpoint_time(&b, need("checkpoint")?)?;
            Ok(json!({ "ok": true, "restored": db.restore(&b, t)? }))
        }
        "restore" => {
            let at = need("at")?;
            let t = chronos::sql::moment(at)
                .ok_or_else(|| bad(format!("'at' must be a time or a time ago, not '{at}'")))?;
            Ok(json!({ "ok": true, "restored": db.restore(&db.world(need("branch")?)?.name, t)? }))
        }
        "diff" => {
            let b = need("branch")?;
            let count = a.get("count").and_then(Value::as_bool) == Some(true);
            let limit = match a.get("limit") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| bad("'limit' must be a whole number"))? as usize),
            };
            let after = match a.get("after") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_str().ok_or_else(|| bad("'after' must be the 'next' of a previous page"))?),
            };
            // per table, with what it deletes, updates and inserts ("kinds"), tables that delete most first
            // ("summary"): what a review leads with
            let total = |db: &Db| -> Result<Value, Error> {
                // one diff walk: the per-table totals ("tables") are the sum of the kinds, so there
                // is no need to walk the change a second time with diff_count
                let kinds = chronos::sql::by_deletes(db.diff_kinds(b, s("to"))?);
                let tables: std::collections::BTreeMap<String, usize> =
                    kinds.iter().map(|(t, c)| (t.clone(), c.total())).collect();
                let summary: Vec<Value> = kinds
                    .iter()
                    .map(|(t, c)| json!({ "table": t, "deleted": c.deleted, "updated": c.updated, "inserted": c.inserted }))
                    .collect();
                let mut out = json!({ "total": tables.values().sum::<usize>(), "tables": tables, "summary": summary });
                // what its merge would send (NOTIFY ON MERGE), which the rows don't show
                if s("to").is_none() {
                    let effects: Vec<Value> = db
                        .world_effects(b)?
                        .into_iter()
                        .map(|e| json!({ "id": e.id, "channel": e.channel, "payload": e.payload, "by": e.by, "queued": e.at }))
                        .collect();
                    out["effects"] = json!(effects);
                }
                Ok(out)
            };
            // "version": the branch's, read first, so merging at it merges no more than this shows
            let version = match s("to") {
                None => Some(db.version(b)?),
                Some(_) => None,
            };
            // a page after the first sends the version the first returned: a branch written to since
            // is refused (409), else a row added before the cursor would be skipped by the pages yet
            // in a later page's version, and merging at that would take it in unseen
            let pinned = a.get("version").and_then(Value::as_u64);
            let unchanged = |db: &Db| -> Result<(), Fail> {
                match (pinned, version) {
                    (Some(p), Some(_)) if db.version(b)? != p => Err(Fail(
                        409,
                        json!({
                            "message": format!(
                                "{b} changed since version {p}, which this review started at: read its diff again from the first page"
                            )
                        }),
                    )),
                    _ => Ok(()),
                }
            };
            unchanged(db)?;
            // "readers": true adds what in the database reads the columns the whole diff changes
            let readers = match a.get("readers").and_then(Value::as_bool) == Some(true) {
                true => {
                    let changes = match s("to") {
                        Some(to) => db.diff_between(b, to)?,
                        None => db.diff(b)?,
                    };
                    let i = chronos::sql::impact(db, s("to").unwrap_or(b), &changes).map_err(|e| bad(e.message))?;
                    Some(impact_json(i))
                }
                false => None,
            };
            let with = |mut out: Value| {
                if let Some(r) = &readers {
                    out["readers"] = r["readers"].clone();
                    out["coverage"] = r["coverage"].clone();
                }
                if let Some(v) = version {
                    out["version"] = json!(v);
                }
                out
            };
            if count && limit.is_none() && after.is_none() {
                return Ok(with(total(db)?));
            }
            let show = |changes: &[chronos::Change]| -> Vec<Value> {
                let described = chronos::sql::describe(changes);
                let columns: std::collections::HashMap<&str, &Vec<String>> =
                    described.iter().map(|d| (d.key.as_str(), &d.columns)).collect();
                changes
                    .iter()
                    .map(|c| {
                        json!({
                            "key": chronos::sql::show_key(&c.key), "before": c.before.as_deref().map(row), "after": c.after.as_deref().map(row),
                            "columns": columns.get(c.key.as_str()),
                        })
                    })
                    .collect()
            };
            if limit.is_some() || after.is_some() {
                // a page: walks the diff only as far as the page (plus a full count if asked)
                if a.get("sql").and_then(Value::as_bool) == Some(true) {
                    return Err(bad("'sql' can't be paged; leave out 'limit' and 'after'"));
                }
                // "deletes": true pages through only the rows deleted, false only the others (deletes first)
                let deletes = match a.get("deletes") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_bool().ok_or_else(|| bad("'deletes' must be true or false"))?),
                };
                let (changes, next) = db.diff_page_of(b, s("to"), after, limit.unwrap_or(usize::MAX), deletes)?;
                unchanged(db)?; // and not while it was read
                let mut out = json!({ "changes": show(&changes), "next": next });
                if count {
                    let t = total(db)?;
                    out["total"] = t["total"].clone();
                    out["tables"] = t["tables"].clone();
                }
                return Ok(with(out));
            }
            let changes = match s("to") {
                Some(to) => db.diff_between(b, to)?,
                None => db.diff(b)?,
            };
            let described = chronos::sql::describe(&changes);
            if a.get("sql").and_then(Value::as_bool) == Some(true) {
                let after = db.view(s("to").unwrap_or(b))?;
                let sql = chronos::sql::diff_sql(&after, &described).map_err(|e| bad(e.message))?;
                return Ok(with(json!({ "sql": sql })));
            }
            Ok(with(json!({ "changes": show(&changes) })))
        }
        "merge" => {
            let how = match s("resolve").unwrap_or("fail") {
                "fail" => Resolve::Fail,
                "ours" => Resolve::Ours,
                "theirs" => Resolve::Theirs,
                r => return Err(bad(format!("resolve must be fail, ours or theirs, not '{r}'"))),
            };
            let b = need("branch")?;
            // "version": what your last write returned (catches writes lost in a crash);
            // "confirm": true takes the branch as it is now, after you've checked its diff
            let expected = match (a.get("version").and_then(Value::as_u64), a.get("confirm").and_then(Value::as_bool)) {
                (Some(v), _) => Some(v),
                (None, Some(true)) => Some(db.version(b)?),
                _ => None,
            };
            // "picks": {"table/id": "ours" | "theirs" | {row} | null}: rows settled one by one
            let mut picks = std::collections::HashMap::new();
            if let Some(ps) = a.get("picks") {
                let ps = ps.as_object().ok_or_else(|| bad("'picks' must be an object of \"table/id\": choice"))?;
                for (k, p) in ps {
                    let pick = match p {
                        Value::String(s) if s == "ours" => chronos::Pick::Ours,
                        Value::String(s) if s == "theirs" => chronos::Pick::Theirs,
                        Value::Null => chronos::Pick::Row(None),
                        Value::Object(_) => chronos::Pick::Row(Some(p.to_string())),
                        _ => {
                            return Err(bad(format!(
                                "pick for {k} must be \"ours\", \"theirs\", a row object, or null to delete"
                            )));
                        }
                    };
                    picks.insert(chronos::sql::row_key_of(db, b, k), pick);
                }
            }
            let columns = a.get("columns").and_then(Value::as_bool) == Some(true);
            // "only_tables": ["t", ...], "only_keys": ["t/1", ...]: merge just those, the branch stays;
            // "into": another world to merge into instead of the parent (the branch stays too)
            let names = |k: &str| -> Result<Vec<String>, Fail> {
                let v = match a.get(k) {
                    None | Some(Value::Null) => return Ok(vec![]),
                    Some(Value::Array(v)) => v.iter().map(|x| x.as_str().map(String::from)).collect(),
                    Some(_) => None,
                };
                v.ok_or_else(|| bad(format!("'{k}' must be an array of strings")))
            };
            let into = s("into").map(|y| db.world(y).map(|w| w.name)).transpose()?;
            let o = chronos::MergeOptions {
                how,
                expected,
                picks,
                columns,
                only_tables: names("only_tables")?,
                only_keys: names("only_keys")?.iter().map(|k| chronos::sql::row_key_of(db, b, k)).collect(),
                into,
                // "target": a dry run's, so rows settled are settled against what it saw (409 otherwise)
                target: a.get("target").and_then(Value::as_u64),
                // "confirm_deletes": the rows it deletes, as the person approving read them (a policy's
                // confirm_deletes_over asks for it; a wrong count is refused with the real one)
                confirm_deletes: a.get("confirm_deletes").and_then(Value::as_u64),
                // "operation": the caller's id for this merge into main; the same id and request again returns what
                // the first did (see the merge ledger)
                operation: a.get("operation").and_then(Value::as_str).map(String::from),
                serial_read: false,
            };
            if a.get("dry_run").and_then(Value::as_bool) == Some(true) {
                let plan = db.merge_preview(b, &o)?;
                // the rows it deletes first, marked ("delete": true), then the rest
                let mut ordered: Vec<&chronos::Planned> = plan.rows.iter().collect();
                let deletes = |p: &chronos::Planned| {
                    p.outcome != "conflict" && p.result.is_none() && p.theirs.is_some() && !p.key.starts_with("_sonos_")
                };
                ordered.sort_by_key(|&p| !deletes(p));
                let mut by_table: std::collections::BTreeMap<String, chronos::sql::Counts> = Default::default();
                for p in plan.rows.iter().filter(|p| p.outcome != "conflict" && p.result != p.theirs) {
                    let t = p.key.split_once('/').map_or(p.key.as_str(), |(t, _)| t);
                    by_table.entry(t.to_string()).or_default().add(p.theirs.is_some(), p.result.is_some());
                }
                let summary: Vec<Value> = chronos::sql::by_deletes(by_table)
                    .iter()
                    .map(|(t, c)| json!({ "table": t, "deleted": c.deleted, "updated": c.updated, "inserted": c.inserted }))
                    .collect();
                let rows: Vec<Value> = ordered
                    .into_iter()
                    .map(|p| {
                        json!({
                            "key": chronos::sql::show_key(&p.key), "outcome": p.outcome, "detail": p.detail, "delete": deletes(p),
                            "base": p.base.as_deref().map(row), "ours": p.ours.as_deref().map(row),
                            "theirs": p.theirs.as_deref().map(row), "result": p.result.as_deref().map(row),
                            "columns": p.columns.as_ref().map(chronos::sql::column_changes),
                        })
                    })
                    .collect();
                // what reads the columns it would change, in the world it merges into
                let keys: std::collections::HashSet<&str> = plan.rows.iter().map(|p| p.key.as_str()).collect();
                let changes: Vec<chronos::Change> =
                    db.diff(b)?.into_iter().filter(|c| keys.contains(c.key.as_str())).collect();
                let target = match &o.into {
                    Some(y) => y.clone(),
                    None => db.world(b)?.parent.unwrap_or_else(|| chronos::MAIN.into()),
                };
                let i = chronos::sql::impact(db, &target, &changes).map_err(|e| bad(e.message))?;
                // "version": pass it back to merge only what this showed (409 if the branch changed since)
                let mut out = json!({ "rows": rows, "summary": summary, "conflicts": plan.conflicts, "blocked": plan.blocked, "version": plan.version, "target": plan.target });
                // the person merging it gives the count of rows it deletes (its policy's confirm_deletes_over)
                if let Some(c) = &plan.confirm_deletes {
                    out["confirm_deletes"] = json!({ "deletes": c.deletes, "over": c.over, "policy": c.policy });
                }
                // into main of a folder attached to Postgres: the rows it would write, as Postgres has them now
                if let Some(l) = &plan.live {
                    out["postgres"] = json!({
                        "source": l.source, "at": l.at, "error": l.error, "triggers": l.triggers,
                        "stale_reads": l.stale_reads,
                        "summary": chronos::sql::live_summary(l),
                        "rows": l.rows.iter().map(|r| json!({
                            "key": chronos::sql::show_key(&r.key), "changed": r.changed,
                            "postgres": r.postgres.as_deref().map(row),
                        })).collect::<Vec<_>>(),
                    });
                }
                let i = impact_json(i);
                out["readers"] = i["readers"].clone();
                out["coverage"] = i["coverage"].clone();
                return Ok(out);
            }
            match db.merge_kept(b, &o) {
                Ok((n, kept)) => {
                    // the branch stays (merged in part, or into another world): its version as the merge
                    // left it, which a partial merge moved, for the next merge's "version"
                    let mut out = json!({ "merged": n });
                    // (written to an attached database: the merge's id there, which undoes it later)
                    if let Some(id) = chronos::attach::take_merge_id() {
                        out["merge"] = json!(id);
                    }
                    if let Some(v) = kept {
                        out["version"] = json!(v);
                    }
                    Ok(out)
                }
                Err(Error::Conflicts(cs)) => {
                    let conflicts: Vec<Value> = cs
                        .iter()
                        .map(|c| {
                            json!({
                                "key": chronos::sql::show_key(&c.key),
                                "base": c.base.as_deref().map(row),
                                "ours": c.ours.as_deref().map(row),
                                "theirs": c.theirs.as_deref().map(row),
                                "explain": c.explain(),
                            })
                        })
                        .collect();
                    Err(Fail(
                        409,
                        json!({
                            "message": format!(
                                "{} rows changed on both sides; nothing merged. Retry with resolve: ours or theirs, \
                                 columns: true, or picks (see dry_run: true)",
                                cs.len()
                            ),
                            "conflicts": conflicts,
                        }),
                    ))
                }
                Err(e) => Err(e.into()),
            }
        }
        "discard" if a.get("cascade").and_then(Value::as_bool) == Some(true) => {
            let n = db.discard_tree(&db.world(need("branch")?)?.name)?;
            Ok(json!({ "ok": true, "discarded": n }))
        }
        "discard" => {
            db.discard(need("branch")?)?;
            Ok(json!({ "ok": true }))
        }
        "sql" => run_sql(db, a, None),
        "simulate" | "replay" => simulate(db, op, a, None),
        _ => Err(fail(
            404,
            format!(
                "no operation '{op}': use sql, get, put, delete, batch, find, fork, branches, diff, merge, discard, \
                 simulate or replay"
            ),
        )),
    }
}

#[cfg(test)]
mod limits {
    use super::{admit, handle, limit};
    use crate::http::Request;

    /// A health check gives the exact version only to a caller with the server's or the admin token.
    #[test]
    fn health_gives_its_version_only_to_a_known_token() {
        let db = chronos::Db::new();
        let mut a = auth();
        a.admin = Some("adm".into());
        let health = |h: &[(&str, &str)], a: &crate::Auth| {
            let r = handle(&db, a, &Request::of("GET", "/v1/health", h, FAR), (None, false)).ok().unwrap();
            assert_eq!(r["ok"], true);
            r["version"].as_str().map(String::from)
        };
        assert_eq!(health(&[], &a), None, "no token: no version");
        assert_eq!(health(&[("Authorization", "Bearer nope")], &a), None, "a wrong token: no version");
        let v = Some(env!("CARGO_PKG_VERSION").to_string());
        assert_eq!(health(&[("Authorization", "Bearer tok")], &a), v);
        assert_eq!(health(&[("Authorization", "Bearer adm")], &a), v);
        let local = crate::Auth { token: None, ..auth() };
        assert_eq!(health(&[], &local), v, "no server token: only this machine may call, so it is told");
    }

    fn auth() -> crate::Auth {
        crate::Auth { token: Some("tok".into()), admin: None, mode: crate::Mode::Default, studio_api: false }
    }

    const FAR: Option<std::net::IpAddr> = Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 7)));

    /// `/v1/health` and `/metrics` take no token, so no big body either: refused from the header (the body is never
    /// read); a token's request may still send 32 MB, and a health check with no body is as it was.
    #[test]
    fn a_request_with_no_token_sends_no_big_body() {
        let db = chronos::Db::new();
        let json = ("Content-Type", "application/json");
        for path in ["/v1/health", "/metrics"] {
            let big = Request::of("GET", path, &[json, ("Content-Length", "1048576")], FAR);
            assert_eq!(admit(&db, &auth(), &big).err().map(|f| f.0), Some(413), "{path}");
        }
        assert!(admit(&db, &auth(), &Request::of("GET", "/v1/health", &[], FAR)).is_ok());
        let ten = (10 << 20).to_string();
        let sql = Request::of(
            "POST",
            "/v1/sql",
            &[json, ("Content-Length", ten.as_str()), ("Authorization", "Bearer tok")],
            FAR,
        );
        assert!(admit(&db, &auth(), &sql).is_ok(), "a token's 10 MB request is admitted");
    }

    /// A token past its rate gets 429 with Retry-After; another token, and a client on this machine, are not held.
    #[test]
    fn a_token_past_its_rate_waits() {
        let req = |peer| Request::of("POST", "/v1/sql", &[("Authorization", "Bearer x")], peer);
        let agent = |name: &str| (Some(name.to_string()), false);
        let r = req(FAR);
        let refused = (0..1000).find_map(|_| limit(&r, &agent("limits-test-a")).err()).expect("refused past the rate");
        assert_eq!(refused.status, 429);
        assert!(refused.headers.starts_with("Retry-After: "), "{}", refused.headers);
        assert!(limit(&r, &agent("limits-test-b")).is_ok(), "another token has its own");
        let local = req(Some(std::net::Ipv4Addr::LOCALHOST.into()));
        assert!((0..1000).all(|_| limit(&local, &agent("limits-test-a")).is_ok()), "loopback isn't limited");
    }
}

#[cfg(test)]
mod tests {
    use super::withheld;

    /// A refused merge's message keeps nothing that can quote a row of a table whose masked columns the caller
    /// reads masked.
    #[test]
    fn a_refused_merge_shows_no_masked_rows() {
        let hidden = ["leads".to_string()];
        let attached = "1 row w changes changed in Postgres since main last had them (attached shop on db); nothing was \
                        written to Postgres and nothing merged. main now holds Postgres's values for them: merge again, \
                        and settle them as any conflict (OURS, THEIRS, or row by row).\n  leads/2: {\"email\": \"a@x.io\"}";
        let h = withheld(attached, &hidden);
        assert!(h.contains("since main last had them") && h.contains("row by row") && h.contains("isn't shown"), "{h}");
        assert!(!h.contains("a@x.io"), "{h}");
        let conflict = "2 conflicts: both w and main changed these rows; nothing was merged\n  leads/2\n    ours: a@x.io";
        let h = withheld(conflict, &hidden);
        assert!(h.starts_with("2 conflicts:") && !h.contains("a@x.io"), "{h}");
        // a row's own text can't turn the rest back on
        let sly = "1 conflict: both w and main changed these rows; nothing was merged\n  leads/2\n    ours: \
                   {\"email\": \"a@x.io\", \"note\": \"customer may not renew, needs 'approval', since main last had them\"}";
        assert!(!withheld(sly, &hidden).contains("a@x.io"));
        let unique = "duplicate key leads/K-SECRET and leads/K-MINE-conflict: both have email = x";
        let h = withheld(unique, &hidden);
        assert!(!h.contains("K-SECRET") && h.contains("refused"), "{h}");
        let writable = "agent bot may not change leads: Postgres's write-back rule refuses {\"email\": \"a@x.io\"}";
        assert!(!withheld(writable, &hidden).contains("a@x.io"));
        let check = "merging w breaks merge check valid_status, which finds [{\"email\": \"a@x.io\"}]; nothing was merged";
        let h = withheld(check, &hidden);
        assert!(h.contains("valid_status") && !h.contains("a@x.io"), "{h}");
        let may_not = "agent bot may not change main: it needs 'write_main'";
        assert_eq!(withheld(may_not, &hidden), may_not);
    }
}
