//! A stand-in nubi engine for tests, bound to `127.0.0.1:0`.
//!
//! Serves only the handful of routes nubi-agent calls, in the shapes the real
//! engine returns them, and records what it was sent so tests can assert on
//! request headers and posted bodies.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct MockState {
    /// Body of `GET /rooms?kind=skill`: the engine returns a bare array.
    pub skill_rooms: Vec<Value>,
    /// `GET /skills/{room}/prompt` per room: (content, version_index).
    pub prompts: HashMap<String, (String, u64)>,
    /// Resolve body for `GET /agents/{agent}/mandate`. None answers 404, the
    /// way an engine without skill sets does.
    pub mandate: Option<Value>,
    /// Answer every mandate request with this status instead (e.g. 500).
    pub mandate_fail: Option<u16>,
    /// Hold every mandate response this long, to let a test interleave
    /// something with an in-flight fetch.
    pub mandate_delay_ms: u64,
    /// The `If-None-Match` header of every mandate request, in order.
    pub mandate_requests: Vec<Option<String>>,
    /// Query strings of every room list request.
    pub room_queries: Vec<HashMap<String, String>>,
    /// Rooms whose prompt was fetched, in order.
    pub prompt_requests: Vec<String>,
    /// Every posted message: (room, body).
    pub posts: Vec<(String, Value)>,
    /// Every typing update: (room, typing), in order.
    pub typing: Vec<(String, bool)>,
    /// Every status post: (agent, body), in order.
    pub statuses: Vec<(String, Value)>,
    /// Statuses to answer the next posts with, in order, before accepting
    /// one. A 429 comes with `Retry-After: 0`.
    pub post_failures: Vec<u16>,
    /// Every thread opened: (room, message index).
    pub threads_opened: Vec<(String, u64)>,
    /// Statuses to answer the next thread opens with, before opening one.
    pub thread_failures: Vec<u16>,
    /// The id the next thread opens answer with, in place of
    /// `thread.{room}.{index}`.
    pub thread_ids: Vec<String>,
    /// Every post attempt: (room, message_id), refused ones included.
    pub post_attempts: Vec<(String, String)>,
    /// Statuses to answer the next `GET /v1/me` with, before answering it.
    pub me_failures: Vec<u16>,
    /// Committed offsets per room, kept monotonic as the engine does.
    pub offsets: HashMap<String, u64>,
    /// `agent_type` per agent id for `GET /agents/{agent}`; unknown ids 404.
    pub agent_types: HashMap<String, String>,
    /// Whole cards for `GET /agents/{agent}`, served ahead of `agent_types`.
    pub cards: HashMap<String, Value>,
    /// Ids of every card request, in order.
    pub card_requests: Vec<String>,
    /// Answer every card request with this status instead (e.g. 500).
    pub card_fail: Option<u16>,
    /// Attachment bytes by upload id. `/content` redirects to a storage
    /// route on a different host name, as the engine redirects to S3.
    pub uploads: HashMap<String, Vec<u8>>,
    /// The Authorization header each storage request arrived with.
    pub storage_auth: Vec<Option<String>>,
    /// Where `/content` redirects to; set by `start`.
    pub storage_base: String,
    /// Body of `GET /agents/{agent}/local-settings`; None answers 404.
    pub local_settings: Option<Value>,
    /// `GET .../local-settings` answers 500 (settings unreadable).
    pub local_settings_fail: bool,
    /// How many times `GET .../local-settings` was asked.
    pub local_settings_requests: usize,
    /// `GET /rooms/{room}` bodies by room id; unknown rooms 404.
    pub room_details: HashMap<String, Value>,
    /// Every `POST /rooms` body, in order.
    pub created_works: Vec<Value>,
    /// What the next `POST /rooms` answers instead of `201 {"id":
    /// "work-N"}`: status and body.
    pub create_failures: Vec<(u16, Value)>,
    /// `intake` each created Work shows on `GET /rooms/{id}` (None: a
    /// plain Work, as an engine with intake off makes it).
    pub created_intake: Option<Value>,
    /// Rooms deleted with `DELETE /rooms/{room}`, in order.
    pub deleted_rooms: Vec<String>,
    /// `POST /rooms` answers with a dropped connection this many times.
    pub create_drops: usize,
    /// Every `GET /rooms/{room}`, by room id, in order.
    pub room_detail_reads: Vec<String>,
    /// Rooms whose `GET /rooms/{room}` answers 500 (a transient failure).
    pub room_detail_fail: HashSet<String>,
    /// Every step completion: (room, step, body). A step of a room in
    /// `room_details` turns `verified`, as one with no verifier does.
    pub completed_steps: Vec<(String, String, Value)>,
    /// `GET /rooms/{room}/messages` entries by room; unknown rooms are empty.
    pub history: HashMap<String, Vec<Value>>,
}

pub struct MockEngine {
    pub url: String,
    pub state: Arc<Mutex<MockState>>,
}

/// The ETag the engine sends for a resolve body: its hash, quoted.
pub fn etag_for(mandate: &Value) -> String {
    format!("\"{}\"", mandate["hash"].as_str().unwrap_or_default())
}

impl MockEngine {
    pub async fn start(state: MockState) -> Self {
        let state = Arc::new(Mutex::new(state));
        let app = Router::new()
            .route(
                "/v1/spaces/{space}/rooms",
                get(list_rooms).post(create_room),
            )
            .route(
                "/v1/spaces/{space}/rooms/{room}",
                get(room_detail).delete(delete_room),
            )
            .route(
                "/v1/spaces/{space}/agents/{agent}/local-settings",
                get(local_settings),
            )
            .route("/v1/spaces/{space}/skills/{room}/prompt", get(skill_prompt))
            .route("/v1/spaces/{space}/agents/{agent}/mandate", get(mandate))
            .route("/v1/spaces/{space}/agents/{agent}", get(agent_card))
            .route("/v1/spaces/{space}/agents/{agent}/status", post(status))
            .route(
                "/v1/spaces/{space}/rooms/{room}/messages",
                post(post_message).get(history),
            )
            .route(
                "/v1/spaces/{space}/rooms/{room}/messages/{index}/thread",
                post(open_thread),
            )
            .route(
                "/v1/spaces/{space}/rooms/{room}/steps/{step}/complete",
                post(complete_step),
            )
            .route("/v1/spaces/{space}/rooms/{room}/typing", post(typing))
            .route("/v1/spaces/{space}/rooms/{room}/offset", post(offset))
            .route("/v1/me", get(me))
            .route(
                "/v1/spaces/{space}/rooms/{room}/uploads/{upload}/content",
                get(upload_content),
            )
            .route("/storage/{upload}", get(storage))
            .with_state(Arc::clone(&state));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        state.lock().unwrap().storage_base = format!("http://localhost:{}", addr.port());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        Self {
            url: format!("http://{addr}"),
            state,
        }
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.state.lock().unwrap()
    }
}

type Shared = State<Arc<Mutex<MockState>>>;

async fn list_rooms(State(s): Shared, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let mut s = s.lock().unwrap();
    s.room_queries.push(q);
    Json(Value::Array(s.skill_rooms.clone()))
}

/// `POST /rooms`: like the engine with intake (nubi#279), one Work per
/// `intake_from` message: a repeat answers with the same Work.
async fn create_room(State(s): Shared, Json(body): Json<Value>) -> Response {
    let mut s = s.lock().unwrap();
    if s.create_drops > 0 {
        s.create_drops -= 1;
        s.created_works.push(body);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "connection dropped mid-create",
        )
            .into_response();
    }
    let from = body.get("intake_from").cloned();
    let earlier = from.as_ref().and_then(|f| {
        s.created_works
            .iter()
            .position(|b| b.get("intake_from") == Some(f))
    });
    s.created_works.push(body);
    if !s.create_failures.is_empty() {
        let (code, body) = s.create_failures.remove(0);
        return (StatusCode::from_u16(code).unwrap(), Json(body)).into_response();
    }
    let id = format!("work-{}", earlier.unwrap_or(s.created_works.len() - 1) + 1);
    if !s.room_details.contains_key(&id) {
        let mut detail = json!({"team_id": "default", "members": [], "meta": {"id": id, "kind": {"type": "steps"}}});
        if let Some(intake) = s.created_intake.clone() {
            detail["intake"] = intake;
        }
        s.room_details.insert(id.clone(), detail);
    }
    (StatusCode::CREATED, Json(json!({"id": id}))).into_response()
}

async fn delete_room(State(s): Shared, Path((_space, room)): Path<(String, String)>) -> Response {
    let mut s = s.lock().unwrap();
    s.room_details.remove(&room);
    s.deleted_rooms.push(room);
    StatusCode::NO_CONTENT.into_response()
}

async fn room_detail(State(s): Shared, Path((_space, room)): Path<(String, String)>) -> Response {
    let mut s = s.lock().unwrap();
    s.room_detail_reads.push(room.clone());
    if s.room_detail_fail.contains(&room) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    match s.room_details.get(&room) {
        Some(v) => Json(v.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

async fn local_settings(State(s): Shared) -> Response {
    let mut s = s.lock().unwrap();
    s.local_settings_requests += 1;
    if s.local_settings_fail {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    match s.local_settings.clone() {
        Some(v) => Json(v).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

async fn skill_prompt(State(s): Shared, Path((_space, room)): Path<(String, String)>) -> Response {
    let mut s = s.lock().unwrap();
    s.prompt_requests.push(room.clone());
    match s.prompts.get(&room) {
        Some((content, idx)) => Json(json!({
            "content": content,
            "version_index": idx,
            "total_versions": 1,
            "is_pinned": false,
        }))
        .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "no prompt versions found"})),
        )
            .into_response(),
    }
}

async fn mandate(State(s): Shared, headers: HeaderMap) -> Response {
    // Decide the answer under the lock, then release it before any delay so
    // the test can change the state while this response is in flight.
    let (response, delay_ms) = {
        let mut s = s.lock().unwrap();
        let inm = headers
            .get("if-none-match")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        s.mandate_requests.push(inm.clone());
        (mandate_response(&s, inm.as_deref()), s.mandate_delay_ms)
    };
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    response
}

fn mandate_response(s: &MockState, inm: Option<&str>) -> Response {
    if let Some(code) = s.mandate_fail {
        return StatusCode::from_u16(code)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            .into_response();
    }

    let Some(body) = s.mandate.clone() else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
    };
    let etag = etag_for(&body);
    if inm == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, [("etag", etag)]).into_response();
    }
    ([("etag", etag)], Json(body)).into_response()
}

async fn post_message(
    State(s): Shared,
    Path((_space, room)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let mut s = s.lock().unwrap();
    let id = body["message_id"].as_str().unwrap_or_default().to_string();
    s.post_attempts.push((room.clone(), id));
    if !s.post_failures.is_empty() {
        let status = StatusCode::from_u16(s.post_failures.remove(0)).unwrap();
        return (status, [("retry-after", "0")], "nope").into_response();
    }
    s.posts.push((room, body));
    (StatusCode::CREATED, Json(json!({"global_index": 1}))).into_response()
}

async fn open_thread(
    State(s): Shared,
    Path((_space, room, index)): Path<(String, String, u64)>,
) -> Response {
    let mut s = s.lock().unwrap();
    if !s.thread_failures.is_empty() {
        let status = StatusCode::from_u16(s.thread_failures.remove(0)).unwrap();
        return (status, "nope").into_response();
    }
    s.threads_opened.push((room.clone(), index));
    let id = if s.thread_ids.is_empty() {
        format!("thread.{room}.{index}")
    } else {
        s.thread_ids.remove(0)
    };
    // The engine's CreateThreadResp: the room meta flattened, plus `created`.
    Json(json!({"id": id, "is_public": false, "created": true})).into_response()
}

async fn me(State(s): Shared) -> Response {
    let mut s = s.lock().unwrap();
    if !s.me_failures.is_empty() {
        let status = StatusCode::from_u16(s.me_failures.remove(0)).unwrap();
        return (status, [("retry-after", "0")], "busy").into_response();
    }
    Json(json!({"space_id": "s1", "agent_id": "support-bot"})).into_response()
}

async fn typing(
    State(s): Shared,
    Path((_space, room)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> StatusCode {
    let on = body["typing"].as_bool().unwrap_or(false);
    s.lock().unwrap().typing.push((room, on));
    StatusCode::OK
}

async fn status(
    State(s): Shared,
    Path((_space, agent)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> StatusCode {
    s.lock().unwrap().statuses.push((agent, body));
    StatusCode::NO_CONTENT
}

async fn upload_content(
    State(s): Shared,
    Path((_space, _room, upload)): Path<(String, String, String)>,
) -> Response {
    let s = s.lock().unwrap();
    if !s.uploads.contains_key(&upload) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "upload not found"})),
        )
            .into_response();
    }
    (
        StatusCode::TEMPORARY_REDIRECT,
        [("location", format!("{}/storage/{upload}", s.storage_base))],
    )
        .into_response()
}

async fn storage(State(s): Shared, Path(upload): Path<String>, headers: HeaderMap) -> Response {
    let mut s = s.lock().unwrap();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    s.storage_auth.push(auth);
    match s.uploads.get(&upload) {
        Some(bytes) => ([("content-type", "image/png")], bytes.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn agent_card(
    State(s): Shared,
    Path((_space, agent)): Path<(String, String)>,
) -> axum::response::Response {
    let mut s = s.lock().unwrap();
    s.card_requests.push(agent.clone());
    if let Some(code) = s.card_fail {
        return StatusCode::from_u16(code).unwrap().into_response();
    }
    if let Some(card) = s.cards.get(&agent) {
        return Json(card.clone()).into_response();
    }
    match s.agent_types.get(&agent) {
        Some(t) => Json(json!({"agent_id": agent, "agent_type": t})).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn history(State(s): Shared, Path((_space, room)): Path<(String, String)>) -> Json<Value> {
    let entries = s
        .lock()
        .unwrap()
        .history
        .get(&room)
        .cloned()
        .unwrap_or_default();
    Json(json!({"entries": entries}))
}

async fn complete_step(
    State(s): Shared,
    Path((_space, room, step)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let mut s = s.lock().unwrap();
    if let Some(steps) = s
        .room_details
        .get_mut(&room)
        .and_then(|d| d.pointer_mut("/meta/kind/steps"))
        .and_then(Value::as_array_mut)
    {
        for st in steps.iter_mut() {
            if st["id"] == step.as_str() {
                st["status"] = "verified".into();
            }
        }
    }
    s.completed_steps.push((room, step, body));
    Json(json!({"step": {}})).into_response()
}

async fn offset(
    State(s): Shared,
    Path((_space, room)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let index = body["index"].as_u64().unwrap_or(0);
    let mut s = s.lock().unwrap();
    let committed = s.offsets.entry(room).or_insert(0);
    *committed = (*committed).max(index);
    Json(json!({"committed": *committed}))
}
