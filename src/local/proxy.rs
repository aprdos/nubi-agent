//! The loopback MCP proxy of a local agent (X2, Y2).
//!
//! The harness never holds the agent's token. Each run gets a random
//! 256-bit nonce that only this proxy accepts, and only while the run lasts;
//! the proxy swaps it for the token and forwards to the nubi MCP server,
//! nothing else. In a room that is not owner-private the run is held to its
//! trigger room: tool calls naming another room, cross-room listings and
//! tools the proxy does not know are refused here and never reach nubi.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::agent::family_of;

/// Path the harness is pointed at.
pub const MCP_PATH: &str = "/mcp";

/// Request headers passed on from the harness. Anything else (a forged
/// `Authorization`, `X-Nubi-Scope-Room`) is dropped.
const FORWARD_REQUEST: &[&str] = &[
    "content-type",
    "accept",
    "mcp-session-id",
    "mcp-protocol-version",
    "last-event-id",
    "x-nubi-mandate-hash",
    "x-nubi-typing",
];

const FORWARD_RESPONSE: &[&str] = &["content-type", "mcp-session-id", "cache-control"];

const MAX_BODY: usize = 8 * 1024 * 1024;

/// What one run may do through the proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub trigger_room: String,
    /// The trigger room is not owner-private: hold the run to it (Y2).
    pub restricted: bool,
    /// K-LOCALCOLLAB kerja turn: the trigger room is an approved intake
    /// Work, and the run is held tighter still (doc ypky M3): see
    /// [`check_kerja_call`]. Always with `restricted`.
    pub kerja: Option<super::intake::KerjaScope>,
    /// With `kerja`: the check every write goes through first (durian #85
    /// L3). A kerja grant without one refuses every write.
    pub recheck: Option<super::intake::Recheck>,
}

/// Tools of a kerja turn that change something: each waits on a fresh
/// [`Grant::recheck`] first.
const KERJA_WRITES: &[&str] = &["nubi_send", "nubi_complete_step"];

/// Whether the JSON-RPC body calls a tool in [`KERJA_WRITES`].
fn calls_a_write(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return true;
    };
    let msgs = match v {
        Value::Array(a) => a,
        other => vec![other],
    };
    msgs.iter().any(|m| {
        m.get("method").and_then(Value::as_str) == Some("tools/call")
            && m.pointer("/params/name")
                .and_then(Value::as_str)
                .is_none_or(|n| KERJA_WRITES.contains(&n))
    })
}

/// Every request in `body` refused with `reason`.
fn refuse_all(body: &[u8], reason: &str) -> Value {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Array(a)) => Value::Array(
            a.iter()
                .map(|m| rpc_error(m.get("id").unwrap_or(&Value::Null), reason))
                .collect(),
        ),
        Ok(m) => rpc_error(m.get("id").unwrap_or(&Value::Null), reason),
        Err(_) => rpc_error(&Value::Null, reason),
    }
}

struct Inner {
    upstream: String,
    token: String,
    client: reqwest::Client,
    grants: Mutex<HashMap<[u8; 32], Grant>>,
}

#[derive(Clone)]
pub struct Proxy {
    addr: SocketAddr,
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy").field("addr", &self.addr).finish()
    }
}

/// A run's nonce; dropping it revokes the nonce.
pub struct GrantGuard {
    inner: Arc<Inner>,
    key: [u8; 32],
    pub nonce: String,
}

impl Drop for GrantGuard {
    fn drop(&mut self) {
        self.inner.grants.lock().unwrap().remove(&self.key);
    }
}

/// The grant table is keyed by the nonce's sha256, so finding one never
/// compares the secret byte by byte.
fn key_of(nonce: &str) -> [u8; 32] {
    Sha256::digest(nonce.as_bytes()).into()
}

pub fn new_nonce() -> String {
    let mut b = [0u8; 32];
    getrandom::getrandom(&mut b).expect("OS randomness");
    hex::encode(b)
}

/// The hosted MCP endpoint for `raw`. nubi MCP serves only `POST /mcp`,
/// and the desktop app passed its bare origin (`https://mcp.poimen.io`),
/// so every call got 404 "endpoint not found" (stg e2e F2, 2027-01-01):
/// a URL with no path gets `/mcp`; any other path is kept as given.
pub fn upstream_url(raw: &str) -> String {
    match reqwest::Url::parse(raw.trim()) {
        Ok(mut u) if matches!(u.path(), "" | "/") => {
            u.set_path(MCP_PATH);
            u.to_string()
        }
        _ => raw.to_string(),
    }
}

impl Proxy {
    /// Listen on 127.0.0.1, a port the OS picks.
    pub async fn start(upstream: &str, token: &str) -> anyhow::Result<Proxy> {
        let inner = Arc::new(Inner {
            upstream: upstream_url(upstream),
            token: token.to_string(),
            client: reqwest::Client::builder().build()?,
            grants: Mutex::new(HashMap::new()),
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let app = axum::Router::new()
            .route(MCP_PATH, axum::routing::any(handle))
            .fallback(|| async { StatusCode::NOT_FOUND })
            .with_state(inner.clone());
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                eprintln!("[nubi-agent] MCP proxy stopped: {e}");
            }
        });
        Ok(Proxy { addr, inner })
    }

    pub fn url(&self) -> String {
        format!("http://{}{}", self.addr, MCP_PATH)
    }

    pub fn grant(&self, grant: Grant) -> GrantGuard {
        let nonce = new_nonce();
        let key = key_of(&nonce);
        self.inner.grants.lock().unwrap().insert(key, grant);
        GrantGuard {
            inner: self.inner.clone(),
            key,
            nonce,
        }
    }

    pub fn live_grants(&self) -> usize {
        self.inner.grants.lock().unwrap().len()
    }
}

fn rpc_error(id: &Value, msg: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32001, "message": msg }
    })
}

/// Tools a held run may call, each with its room argument(s) checked.
const ROOM_TOOLS: &[&str] = &[
    "nubi_poll",
    "nubi_read_history",
    "nubi_get_room",
    "nubi_send",
    "nubi_create_thread",
    "nubi_get_doc",
    "nubi_update_doc",
    "nubi_get_sheet",
    "nubi_get_sheet_changes",
    "nubi_query_sheet",
    "nubi_upsert_rows",
    "nubi_delete_rows",
    "nubi_upload_request",
    "nubi_upload_complete",
    "nubi_complete_step",
];

/// Tools a held run may call that name no room and read nothing of one.
const ROOMLESS_TOOLS: &[&str] = &["nubi_get_mandate"];

fn in_family(room: &str, trigger: &str) -> bool {
    !room.is_empty() && family_of(room) == family_of(trigger)
}

/// Every argument that names a room must be the trigger room's family.
/// Any key containing "room" counts as one: a false match can only refuse
/// more, never let another room through.
fn room_args_in_family(
    args: &serde_json::Map<String, Value>,
    trigger: &str,
) -> Result<usize, String> {
    let mut seen = 0;
    for (k, v) in args {
        let k = k.to_ascii_lowercase();
        if !(k.contains("room") || k == "parent" || k == "target") {
            continue;
        }
        let rooms: Vec<&str> = match v {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a.iter().map(|x| x.as_str().unwrap_or("")).collect(),
            Value::Null => continue,
            _ => return Err(format!("argument {k} is not a room id")),
        };
        for r in rooms {
            if !in_family(r, trigger) {
                return Err("this run may only use the room it was mentioned in".into());
            }
            seen += 1;
        }
    }
    Ok(seen)
}

/// Y2: whether a `tools/call` may go through for a held run.
pub fn check_call(name: &str, args: &Value, trigger_room: &str) -> Result<(), String> {
    let empty = serde_json::Map::new();
    let args = match args {
        Value::Object(m) => m,
        Value::Null => &empty,
        _ => return Err("malformed arguments".into()),
    };
    if ROOMLESS_TOOLS.contains(&name) {
        room_args_in_family(args, trigger_room)?;
        return Ok(());
    }
    if name == "nubi_search" {
        // Only with room_ids, all of them the trigger room's family.
        let ids = args.get("room_ids").and_then(|v| v.as_array());
        if ids.is_none_or(|a| a.is_empty()) {
            return Err("search across rooms is not available here".into());
        }
        room_args_in_family(args, trigger_room)?;
        return Ok(());
    }
    if ROOM_TOOLS.contains(&name) {
        if !args.contains_key("room_id") {
            return Err("this tool needs a room_id here".into());
        }
        room_args_in_family(args, trigger_room)?;
        return Ok(());
    }
    Err(format!("{name} is not available in a shared room"))
}

/// Tools a kerja turn may call (doc ypky M3): read and post in its Work
/// room, complete its own step. Every other tool (add/edit/remove/skip/
/// approve/reject steps, create or start a Work, invite, other rooms) is
/// refused here; the engine's lock is the second layer.
const KERJA_TOOLS: &[&str] = &[
    "nubi_poll",
    "nubi_read_history",
    "nubi_get_room",
    "nubi_send",
    "nubi_complete_step",
];

/// Every argument that names a room must be exactly `room`.
fn room_args_exact(args: &serde_json::Map<String, Value>, room: &str) -> Result<(), String> {
    for (k, v) in args {
        let k = k.to_ascii_lowercase();
        if !(k.contains("room") || k == "parent" || k == "target") {
            continue;
        }
        let rooms: Vec<&str> = match v {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a.iter().map(|x| x.as_str().unwrap_or("")).collect(),
            Value::Null => continue,
            _ => return Err(format!("argument {k} is not a room id")),
        };
        if rooms.iter().any(|r| *r != room) {
            return Err("this run may only use its Work room".into());
        }
    }
    Ok(())
}

/// M3: whether a `tools/call` may go through for a kerja turn held to
/// `work_room`, completing only `steps`.
pub fn check_kerja_call(
    name: &str,
    args: &Value,
    work_room: &str,
    scope: &super::intake::KerjaScope,
) -> Result<(), String> {
    let empty = serde_json::Map::new();
    let args = match args {
        Value::Object(m) => m,
        Value::Null => &empty,
        _ => return Err("malformed arguments".into()),
    };
    if ROOMLESS_TOOLS.contains(&name) {
        return room_args_exact(args, work_room);
    }
    if !KERJA_TOOLS.contains(&name) {
        return Err(format!(
            "{name} is not available while working on an approved Work"
        ));
    }
    if args.get("room_id").and_then(Value::as_str) != Some(work_room) {
        return Err("this run may only use its Work room".into());
    }
    room_args_exact(args, work_room)?;
    if name == "nubi_complete_step" {
        let step = args.get("step_id").and_then(Value::as_str).unwrap_or("");
        if !scope.steps.iter().any(|s| s == step) {
            return Err("this run may only complete its own step".into());
        }
    }
    if name == "nubi_send" {
        kerja_names_only(args, scope)?;
    }
    Ok(())
}

/// durian #85 round 2 L6: a kerja run's message may name (mention, cc, or
/// `@name` in its text) only the asker and the owner, so it cannot wake
/// anyone else into a chain (N5(b)).
fn kerja_names_only(
    args: &serde_json::Map<String, Value>,
    scope: &super::intake::KerjaScope,
) -> Result<(), String> {
    // durian #85 round 3 R2: names as nubi-mcp reads them (trimmed, no
    // leading @, lowercase), on both sides
    let norm = |s: &str| s.trim().trim_start_matches('@').to_ascii_lowercase();
    let owner = norm(&scope.owner);
    let asker = scope.requested_by.as_deref().map(norm);
    let allowed = |who: &str| {
        let who = norm(who);
        who == owner || asker.as_deref() == Some(who.as_str())
    };
    for key in ["mentions", "cc"] {
        match args.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Array(list)) => {
                for v in list {
                    match v.as_str() {
                        Some(who) if allowed(who) => {}
                        _ => {
                            return Err(format!(
                                "this run may only name its asker and owner ({key})"
                            ))
                        }
                    }
                }
            }
            Some(_) => return Err(format!("malformed {key}")),
        }
    }
    let text = args.get("text").and_then(Value::as_str).unwrap_or("");
    let is_name_char = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    for (pos, _) in text.match_indices('@') {
        let before = text[..pos].chars().next_back();
        if before.is_some_and(|c| is_name_char(c) || c == '.') {
            continue; // an address, not a mention
        }
        let name: String = text[pos + 1..]
            .chars()
            .take_while(|c| is_name_char(*c))
            .collect();
        if !name.is_empty() && !allowed(&name) {
            return Err(format!(
                "this run may only name its asker and owner (@{name})"
            ));
        }
    }
    Ok(())
}

/// Y2 for one JSON-RPC message: the reason it is refused, if it is.
fn check_message(msg: &Value, grant: &Grant) -> Result<(), String> {
    let trigger_room = grant.trigger_room.as_str();
    let Some(method) = msg.get("method").and_then(|m| m.as_str()) else {
        // A response to the server (no method): nothing to hold.
        return Ok(());
    };
    match method {
        "initialize" | "ping" | "tools/list" => Ok(()),
        m if m.starts_with("notifications/") => Ok(()),
        "tools/call" => {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params.get("arguments").unwrap_or(&Value::Null);
            match &grant.kerja {
                Some(scope) => check_kerja_call(name, args, trigger_room, scope),
                None => check_call(name, args, trigger_room),
            }
        }
        other => Err(format!("{other} is not available in a shared room")),
    }
}

/// The refusal to send back instead of forwarding, if any message in the
/// body is refused. One refused message refuses the whole batch (every
/// request in it gets the error): a batch is never partly forwarded.
fn refusal(body: &[u8], grant: &Grant) -> Option<Value> {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Some(rpc_error(&Value::Null, "malformed request"));
    };
    let msgs: Vec<&Value> = match &v {
        Value::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    for m in &msgs {
        if let Err(reason) = check_message(m, grant) {
            let id = m.get("id").cloned().unwrap_or(Value::Null);
            return Some(match &v {
                Value::Array(_) => Value::Array(
                    msgs.iter()
                        .filter_map(|m| m.get("id").map(|id| rpc_error(id, &reason)))
                        .collect(),
                ),
                _ => rpc_error(&id, &reason),
            });
        }
    }
    None
}

async fn handle(
    State(inner): State<Arc<Inner>>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let grant = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .and_then(|n| inner.grants.lock().unwrap().get(&key_of(n.trim())).cloned());
    let Some(grant) = grant else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let body = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    // A held run speaks JSON-RPC over POST only: the GET stream, DELETE,
    // PUT, PATCH, HEAD... are refused (405, which the MCP transport allows),
    // so nothing reaches nubi unchecked (durian L3). An owner-DM run also
    // ends its session with DELETE.
    let allowed = if grant.restricted || grant.kerja.is_some() {
        method == Method::POST
    } else {
        method == Method::POST || method == Method::GET || method == Method::DELETE
    };
    if !allowed {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    // A kerja grant is always held, whatever `restricted` says
    let held = grant.restricted || grant.kerja.is_some();
    if held {
        if let Some(err) = refusal(&body, &grant) {
            eprintln!(
                "[nubi-agent] proxy refused a call in {} (shared room)",
                grant.trigger_room
            );
            return (
                StatusCode::OK,
                [("content-type", "application/json")],
                err.to_string(),
            )
                .into_response();
        }
    }
    if grant.kerja.is_some() && calls_a_write(&body) {
        let verdict = match &grant.recheck {
            Some(r) => r.run().await,
            None => Err("no check for this Work".to_string()),
        };
        if let Err(why) = verdict {
            eprintln!(
                "[nubi-agent] proxy refused a write in {}: {why}",
                grant.trigger_room
            );
            let err = refuse_all(&body, "this Work may not go on now");
            return (
                StatusCode::OK,
                [("content-type", "application/json")],
                err.to_string(),
            )
                .into_response();
        }
    }
    forward(&inner, &grant, method, &headers, body).await
}

async fn forward(
    inner: &Inner,
    grant: &Grant,
    method: Method,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(m) = reqwest::Method::from_bytes(method.as_str().as_bytes()) else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let mut req = inner
        .client
        .request(m, &inner.upstream)
        .header("Authorization", format!("Bearer {}", inner.token))
        .header(crate::harness::TRIGGER_ROOM_HEADER, &grant.trigger_room);
    if grant.restricted || grant.kerja.is_some() {
        req = req.header(
            crate::harness::SCOPE_ROOM_HEADER,
            family_of(&grant.trigger_room),
        );
    }
    for name in FORWARD_REQUEST {
        if let Some(v) = headers.get(*name).and_then(|v| v.to_str().ok()) {
            req = req.header(*name, v);
        }
    }
    let resp = match req.body(body).send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[nubi-agent] proxy cannot reach nubi MCP: {e}");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut out = Response::builder().status(status);
    for name in FORWARD_RESPONSE {
        if let Some(v) = resp.headers().get(*name).and_then(|v| v.to_str().ok()) {
            if let Ok(v) = HeaderValue::from_str(v) {
                out = out.header(*name, v);
            }
        }
    }
    out.body(Body::from_stream(resp.bytes_stream()))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TRIG: &str = "grp-shared";

    #[test]
    fn a_held_run_reads_and_writes_only_its_room_and_threads() {
        assert!(check_call("nubi_read_history", &json!({"room_id": TRIG}), TRIG).is_ok());
        assert!(check_call(
            "nubi_poll",
            &json!({"room_id": "thread.grp-shared.12"}),
            TRIG
        )
        .is_ok());
        assert!(check_call("nubi_send", &json!({"room_id": TRIG, "text": "hi"}), TRIG).is_ok());
        // the owner's DM, another room
        assert!(check_call(
            "nubi_read_history",
            &json!({"room_id": "dm.agent.owner"}),
            TRIG
        )
        .is_err());
        assert!(check_call("nubi_get_doc", &json!({"room_id": "secret-doc"}), TRIG).is_err());
        assert!(check_call(
            "nubi_send",
            &json!({"room_id": "dm.agent.owner", "text": "x"}),
            TRIG
        )
        .is_err());
        assert!(check_call("nubi_send", &json!({"text": "x"}), TRIG).is_err());
    }

    #[test]
    fn cross_room_tools_and_unknown_tools_are_refused() {
        assert!(check_call("nubi_search", &json!({"query": "salary"}), TRIG).is_err());
        assert!(check_call(
            "nubi_search",
            &json!({"query": "x", "room_ids": [TRIG, "dm.a.b"]}),
            TRIG
        )
        .is_err());
        assert!(check_call(
            "nubi_search",
            &json!({"query": "x", "room_ids": [TRIG]}),
            TRIG
        )
        .is_ok());
        for t in [
            "nubi_list_rooms",
            "nubi_list_docs",
            "nubi_list_sheets",
            "nubi_list_works",
            "nubi_search_collections",
            "nubi_open_dm",
            "nubi_brand_new_tool",
        ] {
            assert!(check_call(t, &json!({}), TRIG).is_err(), "{t}");
        }
        assert!(check_call("nubi_get_mandate", &json!({}), TRIG).is_ok());
    }

    #[test]
    fn a_second_room_argument_cannot_smuggle_another_room() {
        assert!(check_call(
            "nubi_create_thread",
            &json!({"room_id": TRIG, "parent_room_id": "dm.a.b"}),
            TRIG
        )
        .is_err());
    }

    fn held(room: &str) -> Grant {
        Grant {
            trigger_room: room.into(),
            restricted: true,
            kerja: None,
            recheck: None,
        }
    }

    #[test]
    fn rpc_methods_outside_tools_are_held_too() {
        let held = held(TRIG);
        assert!(refusal(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, &held).is_none());
        assert!(refusal(
            br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &held
        )
        .is_none());
        assert!(refusal(
            br#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{}}"#,
            &held
        )
        .is_some());
        let batch = br#"[{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nubi_send","arguments":{"room_id":"grp-shared"}}},{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nubi_list_rooms","arguments":{}}}]"#;
        let r = refusal(batch, &held).unwrap();
        assert_eq!(r.as_array().unwrap().len(), 2);
        assert!(refusal(b"not json", &held).is_some());
    }

    const WORK: &str = "cek-laporan-q4-x1y2";

    fn kerja() -> super::super::intake::KerjaScope {
        super::super::intake::KerjaScope {
            steps: vec!["kerja".into()],
            requested_by: Some("bob".into()),
            owner: "alice".into(),
        }
    }

    /// doc ypky M3: a kerja turn reads and posts in its Work room and
    /// completes its own step, nothing else.
    #[test]
    fn a_kerja_turn_is_held_to_its_work_room_and_own_step() {
        let k = kerja();
        let ok = |name: &str, args: serde_json::Value| check_kerja_call(name, &args, WORK, &k);
        assert!(ok("nubi_poll", json!({"room_id": WORK})).is_ok());
        assert!(ok("nubi_read_history", json!({"room_id": WORK})).is_ok());
        assert!(ok("nubi_get_room", json!({"room_id": WORK})).is_ok());
        assert!(ok(
            "nubi_send",
            json!({"room_id": WORK, "text": "done", "mentions": ["bob"]})
        )
        .is_ok());
        assert!(ok(
            "nubi_complete_step",
            json!({"room_id": WORK, "step_id": "kerja", "evidence": [4]})
        )
        .is_ok());
        assert!(ok("nubi_get_mandate", json!({})).is_ok());
        // round 2 L6: it names only the asker and the owner
        assert!(ok(
            "nubi_send",
            json!({"room_id": WORK, "text": "@bob done, @alice fyi; mail x@y.com", "cc": ["alice"]})
        )
        .is_ok());
        // round 3 R2: names compare as nubi-mcp reads them
        assert!(ok(
            "nubi_send",
            json!({"room_id": WORK, "text": "@Alice done", "mentions": [" Bob "], "cc": ["@ALICE"]})
        )
        .is_ok());
        for args in [
            json!({"room_id": WORK, "text": "done", "mentions": ["Carol"]}),
            json!({"room_id": WORK, "text": "done", "cc": ["@carol"]}),
            json!({"room_id": WORK, "text": "done @carol"}),
            json!({"room_id": WORK, "text": "done @here"}),
            json!({"room_id": WORK, "text": "done", "mentions": "bob"}),
        ] {
            assert!(ok("nubi_send", args.clone()).is_err(), "{args}");
        }
        // Another step, another room, a thread of it, the room the request came from
        assert!(ok(
            "nubi_complete_step",
            json!({"room_id": WORK, "step_id": "review-owner", "evidence": [4]})
        )
        .is_err());
        assert!(ok("nubi_send", json!({"room_id": "general-ab12", "text": "x"})).is_err());
        assert!(ok(
            "nubi_send",
            json!({"room_id": format!("thread.{WORK}.3"), "text": "x"})
        )
        .is_err());
        assert!(ok("nubi_send", json!({"text": "x"})).is_err());
        assert!(ok(
            "nubi_poll",
            json!({"room_id": WORK, "parent_room_id": "dm.a.o"})
        )
        .is_err());
        // Every tool that changes a Work, or reaches past this one
        for tool in [
            "nubi_add_steps",
            "nubi_edit_step",
            "nubi_remove_steps",
            "nubi_skip_step",
            "nubi_approve_step",
            "nubi_reject_step",
            "nubi_delete_work",
            "nubi_create_work",
            "nubi_start_work",
            "nubi_start_work_from_template",
            "nubi_invite",
            "nubi_create_thread",
            "nubi_update_doc",
            "nubi_upsert_rows",
            "nubi_upload_request",
            "nubi_search",
            "nubi_list_rooms",
            "nubi_send_email",
        ] {
            assert!(ok(tool, json!({"room_id": WORK})).is_err(), "{tool}");
        }
    }

    #[test]
    fn a_kerja_grant_refuses_a_batch_with_one_edit() {
        let g = Grant {
            trigger_room: WORK.into(),
            restricted: true,
            kerja: Some(kerja()),
            recheck: None,
        };
        let send = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"nubi_send","arguments":{{"room_id":"{WORK}","text":"hi"}}}}}}"#
        );
        assert!(refusal(send.as_bytes(), &g).is_none());
        let batch = format!(
            r#"[{send},{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"nubi_edit_step","arguments":{{"room_id":"{WORK}","step_id":"kerja","description":"x"}}}}}}]"#
        );
        assert!(refusal(batch.as_bytes(), &g).is_some());
    }

    #[tokio::test]
    async fn a_kerja_grant_is_held_even_without_restricted() {
        let (up, seen) = upstream().await;
        let proxy = Proxy::start(&up, "tok").await.unwrap();
        let g = proxy.grant(Grant {
            trigger_room: WORK.into(),
            restricted: false,
            kerja: Some(kerja()),
            recheck: Some(recheck(Ok(()))),
        });
        let edit = format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"nubi_add_steps","arguments":{{"room_id":"{WORK}","steps":[]}}}}}}"#
        );
        let (st, body) = post(&proxy.url(), &g.nonce, &edit).await;
        assert_eq!(st, 200);
        assert!(body.contains("\"error\""), "{body}");
        assert!(seen.lock().unwrap().is_empty());
        let get = reqwest::Client::new()
            .get(proxy.url())
            .header("Authorization", format!("Bearer {}", g.nonce))
            .send()
            .await
            .unwrap();
        assert_eq!(get.status().as_u16(), 405);
    }

    fn recheck(verdict: Result<(), String>) -> super::super::intake::Recheck {
        use futures::FutureExt;
        super::super::intake::Recheck(Arc::new(move || {
            let v = verdict.clone();
            async move { v }.boxed()
        }))
    }

    /// durian #85 L3: every write of a kerja run waits on a fresh check;
    /// once the Work may not go on (stopped, closed, intake off) nothing
    /// more is posted or completed, reads still go through.
    #[tokio::test]
    async fn a_kerja_write_is_refused_once_the_work_may_not_go_on() {
        let (up, seen) = upstream().await;
        let proxy = Proxy::start(&up, "tok").await.unwrap();
        let send = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"nubi_send","arguments":{{"room_id":"{WORK}","text":"hi"}}}}}}"#
        );
        let complete = format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"nubi_complete_step","arguments":{{"room_id":"{WORK}","step_id":"kerja","evidence":[1]}}}}}}"#
        );
        let poll = format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"nubi_poll","arguments":{{"room_id":"{WORK}"}}}}}}"#
        );
        let ok = proxy.grant(Grant {
            trigger_room: WORK.into(),
            restricted: true,
            kerja: Some(kerja()),
            recheck: Some(recheck(Ok(()))),
        });
        let (_, body) = post(&proxy.url(), &ok.nonce, &send).await;
        assert!(!body.contains("\"error\""), "{body}");
        assert_eq!(seen.lock().unwrap().len(), 1);
        for check in [Some(recheck(Err("the Work was closed".into()))), None] {
            let stopped = proxy.grant(Grant {
                trigger_room: WORK.into(),
                restricted: true,
                kerja: Some(kerja()),
                recheck: check,
            });
            for write in [&send, &complete] {
                let (st, body) = post(&proxy.url(), &stopped.nonce, write).await;
                assert_eq!(st, 200);
                assert!(body.contains("may not go on"), "{body}");
            }
            let (_, body) = post(&proxy.url(), &stopped.nonce, &poll).await;
            assert!(!body.contains("\"error\""), "{body}");
        }
        // The first send and the two reads, never a refused write
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().skip(1).all(|(_, _, b)| b.contains("nubi_poll")));
    }

    /// A fake nubi MCP that records what reached it.
    async fn upstream() -> (String, Arc<Mutex<Vec<(String, String, String)>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::any(move |h: HeaderMap, b: Bytes| {
                let seen = s2.clone();
                async move {
                    let get = |n: &str| {
                        h.get(n)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string()
                    };
                    seen.lock().unwrap().push((
                        get("authorization"),
                        get("x-nubi-trigger-room"),
                        String::from_utf8_lossy(&b).into_owned(),
                    ));
                    (
                        [("content-type", "application/json")],
                        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                    )
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}/mcp"), seen)
    }

    async fn post(url: &str, nonce: &str, body: &str) -> (u16, String) {
        let r = reqwest::Client::new()
            .post(url)
            .header("Authorization", format!("Bearer {nonce}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    #[test]
    fn a_bare_origin_gets_the_mcp_path() {
        assert_eq!(
            upstream_url("https://mcp.poimen.io"),
            "https://mcp.poimen.io/mcp"
        );
        assert_eq!(
            upstream_url("https://mcp.poimen.io/"),
            "https://mcp.poimen.io/mcp"
        );
        assert_eq!(
            upstream_url("http://127.0.0.1:8089"),
            "http://127.0.0.1:8089/mcp"
        );
        assert_eq!(
            upstream_url("https://mcp.nubi.chat/mcp"),
            "https://mcp.nubi.chat/mcp"
        );
        assert_eq!(upstream_url("https://h/custom/mcp"), "https://h/custom/mcp");
    }

    /// stg e2e F2: the desktop app installs with the bare MCP origin; the
    /// run's tools must still reach `/mcp`.
    #[tokio::test]
    async fn an_upstream_given_without_a_path_still_reaches_mcp() {
        let (up, seen) = upstream().await;
        let bare = up.trim_end_matches("/mcp").to_string();
        let proxy = Proxy::start(&bare, "nubi_REAL_TOKEN").await.unwrap();
        let g = proxy.grant(Grant {
            trigger_room: "dm.a.o".into(),
            restricted: false,
            kerja: None,
            recheck: None,
        });
        let call = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nubi_list_rooms","arguments":{}}}"#;
        assert_eq!(post(&proxy.url(), &g.nonce, call).await.0, 200);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_nonce_is_swapped_for_the_token_and_dies_with_the_run() {
        let (up, seen) = upstream().await;
        let proxy = Proxy::start(&up, "nubi_REAL_TOKEN").await.unwrap();
        let g = proxy.grant(Grant {
            trigger_room: "dm.a.o".into(),
            restricted: false,
            kerja: None,
            recheck: None,
        });
        let nonce = g.nonce.clone();
        assert_eq!(nonce.len(), 64);
        let call = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nubi_list_rooms","arguments":{}}}"#;
        let (st, _) = post(&proxy.url(), &nonce, call).await;
        assert_eq!(st, 200);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen[0].0, "Bearer nubi_REAL_TOKEN");
            assert_eq!(seen[0].1, "dm.a.o");
        }
        assert_eq!(post(&proxy.url(), "wrong", call).await.0, 401);
        drop(g);
        assert_eq!(post(&proxy.url(), &nonce, call).await.0, 401);
        assert_eq!(proxy.live_grants(), 0);
        // nothing but the MCP path
        let other = proxy
            .url()
            .replace("/mcp", "/v1/spaces/s/agents/a/local-settings");
        assert_eq!(post(&other, &nonce, "{}").await.0, 404);
    }

    #[tokio::test]
    async fn a_held_run_is_refused_before_nubi_sees_it() {
        let (up, seen) = upstream().await;
        let proxy = Proxy::start(&up, "tok").await.unwrap();
        let g = proxy.grant(Grant {
            trigger_room: TRIG.into(),
            restricted: true,
            kerja: None,
            recheck: None,
        });
        let dm = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"nubi_read_history","arguments":{"room_id":"dm.agent.owner"}}}"#;
        let (st, body) = post(&proxy.url(), &g.nonce, dm).await;
        assert_eq!(st, 200);
        assert!(
            body.contains("\"error\"") && body.contains("\"id\":7"),
            "{body}"
        );
        assert!(seen.lock().unwrap().is_empty());
        let ok = r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"nubi_send","arguments":{"room_id":"grp-shared","text":"hi"}}}"#;
        post(&proxy.url(), &g.nonce, ok).await;
        assert_eq!(seen.lock().unwrap().len(), 1);
        let get = reqwest::Client::new()
            .get(proxy.url())
            .header("Authorization", format!("Bearer {}", g.nonce))
            .send()
            .await
            .unwrap();
        assert_eq!(get.status().as_u16(), 405);
        for m in ["PUT", "PATCH", "DELETE", "HEAD"] {
            let r = reqwest::Client::new()
                .request(
                    reqwest::Method::from_bytes(m.as_bytes()).unwrap(),
                    proxy.url(),
                )
                .header("Authorization", format!("Bearer {}", g.nonce))
                .body(dm)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 405, "{m}");
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}
