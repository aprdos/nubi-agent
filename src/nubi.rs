use std::collections::BTreeMap;

use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

use crate::runtime::{Principal, TokenUsage};
use crate::types::{LogEntry, SendMessage, SendPart};

#[derive(Deserialize)]
struct CommitResp {
    committed: u64,
}

#[derive(Deserialize)]
struct PollResp {
    entries: Vec<LogEntry>,
}

#[derive(Deserialize)]
struct Me {
    space_id: String,
    agent_id: String,
}

const POST_ATTEMPTS: u32 = 3;

/// The longest a `Retry-After` from the engine is honoured for in one wait.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(30);

/// A post the engine refused for good (a 4xx other than 429): sending the
/// same message again would be refused again.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Worth trying again: the engine is down, overloaded or rate-limiting.
fn retryable(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// How long the engine asked us to wait, when it did (seconds form only).
fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    let secs: u64 = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs).min(RETRY_AFTER_MAX))
}

/// Without these a single unroutable DNS answer hangs a request forever: the
/// OS retries the SYN for ~75s, reqwest starts over, and the agent never gets
/// an error it can act on.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const CONNECT_BACKOFF_START: Duration = Duration::from_secs(1);
const CONNECT_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// A display name fit for the identity line, which sits above the mandate:
/// control characters and line breaks become spaces and runs of whitespace
/// collapse, so a name cannot add headings or paragraphs to the prompt.
fn one_line_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The start of an error body, for a message: the engine's own error JSON is
/// short, and anything longer is not worth echoing into a log.
fn short(body: &str) -> String {
    const MAX: usize = 300;
    let mut chars = body.chars();
    let out: String = chars.by_ref().take(MAX).collect();
    if chars.next().is_some() {
        format!("{out}...")
    } else {
        out
    }
}

/// Every request here is short — the SSE stream runs on its own
/// eventsource-client, so a whole-request timeout is safe.
/// An upload id that is safe as one URL path segment: ASCII letters,
/// digits, `_` and `-` only.
fn is_upload_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn http_client() -> Client {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("reqwest client builds with rustls")
}

/// Metadata on every reply nubi-agent posts: `cc` when the reply copies
/// someone, the mandate stamp and the usage. Who must act is `mentions`
/// alone; nothing narrows it any more.
fn post_metadata(
    cc: &[String],
    mandate_hash: Option<&str>,
    usage: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut meta = serde_json::json!({});
    if !cc.is_empty() {
        meta["cc"] = serde_json::json!(cc);
    }
    if let Some(hash) = mandate_hash {
        meta["mandate_hash"] = hash.into();
    }
    if let Some(usage) = usage {
        meta["usage"] = usage;
    }
    meta
}

/// `metadata.usage`: the tokens the run behind the reply used, per model,
/// and the provider that served them, for the engine to add up per agent.
/// Prices are not ours to know; nubi-app applies them. None when the CLI
/// reported no tokens.
pub fn usage_metadata(
    provider: &str,
    model_usage: &BTreeMap<String, TokenUsage>,
) -> Option<serde_json::Value> {
    let mut models: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    for (model, u) in model_usage {
        let n = [u.input, u.output, u.cache_read, u.cache_write].map(Option::unwrap_or_default);
        if n.iter().all(|&t| t == 0) {
            continue;
        }
        let sum = models.entry(normalize_model(model)).or_default();
        for (s, t) in sum.iter_mut().zip(n) {
            *s += t;
        }
    }
    if models.is_empty() {
        return None;
    }
    let models: serde_json::Map<String, serde_json::Value> = models
        .into_iter()
        .map(|(model, [input, output, cache_read, cache_write])| {
            let tokens = serde_json::json!({
                "input_tokens": input,
                "output_tokens": output,
                "cache_read_tokens": cache_read,
                "cache_write_tokens": cache_write,
            });
            (model, tokens)
        })
        .collect();
    Some(serde_json::json!({"provider": provider, "models": models}))
}

/// One id per model whatever the provider calls it: lowercase, dots as
/// dashes, no provider prefix (`us.anthropic.`), no date or version suffix
/// (`-20251101`, `@20251101`, `-v1:0`).
pub fn normalize_model(model: &str) -> String {
    let mut m = model.trim().to_lowercase();
    if let Some(i) = m.find("anthropic.") {
        m = m[i + "anthropic.".len()..].to_string();
    }
    if let Some(i) = m.find('@') {
        m.truncate(i);
    }
    if let Some(i) = m.find(":") {
        m.truncate(i);
        if let Some(v) = m.rfind("-v") {
            if m[v + 2..].chars().all(|c| c.is_ascii_digit()) {
                m.truncate(v);
            }
        }
    }
    if let Some(d) = m.rfind('-') {
        let tail = &m[d + 1..];
        if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) {
            m.truncate(d);
        }
    }
    m.replace('.', "-")
}

/// What to post: the text plus who it is for.
#[derive(Debug, Clone, Default)]
pub struct Outgoing<'a> {
    pub text: &'a str,
    pub mentions: &'a [String],
    /// `metadata.cc`: who should see it without acting.
    pub cc: &'a [String],
    /// Hash of the mandate that was in the prompt for this reply, stamped as
    /// `metadata.mandate_hash` so an engine in strict mode can tell the reply
    /// was written under the current mandate.
    pub mandate_hash: Option<&'a str>,
    /// `metadata.usage`, from [`usage_metadata`].
    pub usage: Option<serde_json::Value>,
}

/// A room's members as the engine lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomMembers {
    pub members: Vec<String>,
    pub is_public: bool,
    /// The room is a DM (engine `meta.kind.type == "dm"`).
    pub is_dm: bool,
}

/// What the owner picked for a local agent in nubi. Every field is only a
/// request: the laptop clamps it (K-LOCALAGENT X1/X4/X5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RemoteLocalSettings {
    /// Who owns the agent as the engine records it.
    #[serde(default)]
    pub owner_user_id: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub workdir_id: Option<String>,
    /// K-LOCALCOLLAB: the tier a Work taken from a member runs at (T0..T2;
    /// the laptop caps it at T2 whatever this says).
    #[serde(default)]
    pub work_tier: Option<String>,
    /// K-LOCALCOLLAB: whether the engine takes work from members for this
    /// agent now (flag && the owner's setting). Missing (an older engine)
    /// reads as off.
    #[serde(default)]
    pub intake_effective: Option<bool>,
}

/// What the engine answered to a Work this agent created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreatedWork {
    Created { room_id: String },
    Refused { status: u16, code: Option<String> },
}

/// Nubi API client for posting messages
#[derive(Clone)]
pub struct NubiClient {
    client: Client,
    base_url: String,
    token: String,
    space: String,
    agent_id: String,
}

impl NubiClient {
    pub fn new(base_url: &str, token: &str, space: &str, agent_id: &str) -> Self {
        Self {
            client: http_client(),
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            space: space.to_string(),
            agent_id: agent_id.to_string(),
        }
    }

    /// Build a client whose space and agent_id come from the token itself.
    ///
    /// The space id sits in every request path, so one that disagrees with the
    /// key 403s every call while the key itself is perfectly fine — a failure
    /// that reads like a permissions problem and isn't. The server already
    /// knows which space a key belongs to, so ask it rather than being told.
    ///
    /// The server's own error body is passed through: "key has been revoked"
    /// is worth far more than a generic "invalid token".
    ///
    /// A transport failure here is waited out, not fatal. The SSE loop already
    /// reconnects forever, so an agent that exits because the engine happened
    /// to be unreachable at startup is one that silently stays dead long after
    /// the outage is over. A rejection still aborts — no amount of waiting
    /// fixes a revoked key.
    pub async fn connect(base_url: &str, token: &str) -> anyhow::Result<Self> {
        let base_url = base_url.trim_end_matches('/');
        let client = http_client();
        let mut backoff = CONNECT_BACKOFF_START;
        let mut attempts = 0u32;

        let resp = loop {
            match client
                .get(format!("{}/v1/me", base_url))
                .header("Authorization", format!("Bearer {}", token))
                .send()
                .await
            {
                // A deploy or an overloaded engine answers 502/503/429 for a
                // while; that is a reason to wait, not to exit.
                Ok(resp) if retryable(resp.status()) => {
                    eprintln!(
                        "[nubi-agent] nubi at {} answered {}, retrying in {}s",
                        base_url,
                        resp.status(),
                        backoff.as_secs()
                    );
                    tokio::time::sleep(retry_after(&resp).unwrap_or(backoff)).await;
                    backoff = (backoff * 2).min(CONNECT_BACKOFF_MAX);
                }
                Ok(resp) => break resp,
                Err(e) => {
                    attempts += 1;
                    eprintln!(
                        "[nubi-agent] Cannot reach nubi at {}: {}, retrying in {}s",
                        base_url,
                        e,
                        backoff.as_secs()
                    );
                    // Once: a wrong URL looks exactly like an engine that is
                    // down, and only the person at the keyboard can tell.
                    if attempts == 1 {
                        eprintln!(
                            "[nubi-agent] Is that the right engine? --url / NUBI_URL should be the engine \
                             itself (hosted: https://api.nubi.chat); it answers GET \
                             {}/healthz. Retrying until it does.",
                            base_url
                        );
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(CONNECT_BACKOFF_MAX);
                }
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let body = short(&resp.text().await.unwrap_or_default());
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                anyhow::bail!(
                    "Rejected by nubi at {}: {} {}\n\
                     The token is wrong, revoked, or for another engine. Check --token / \
                     NUBI_TOKEN; a new one comes from the nubi app: Agents > New agent.",
                    base_url,
                    status,
                    body
                );
            }
            anyhow::bail!("Rejected by nubi at {}: {} {}", base_url, status, body);
        }

        let me: Me = resp.json().await?;
        Ok(Self::new(base_url, token, &me.space_id, &me.agent_id))
    }

    pub fn space(&self) -> &str {
        &self.space
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Post a message to a room. See [`NubiClient::send`].
    pub async fn post(&self, room_id: &str, out: Outgoing<'_>) -> anyhow::Result<()> {
        self.send(room_id, &Self::message(out)).await
    }

    /// The message [`NubiClient::post`] sends, with its id fixed up front so
    /// every later send of it is deduplicated server-side instead of
    /// double-posting.
    pub fn message(out: Outgoing<'_>) -> SendMessage {
        SendMessage {
            message_id: Uuid::new_v4().to_string(),
            parts: vec![SendPart {
                kind: "text",
                text: out.text.to_string(),
            }],
            mentions: out.mentions.to_vec(),
            metadata: Some(post_metadata(out.cc, out.mandate_hash, out.usage)),
        }
    }

    /// Send a built message. Retried on transport failures, 5xx and 429
    /// (after `Retry-After` when given); any other refusal is a [`Refused`].
    #[tracing::instrument(name = "agent.nubi.request", skip_all, fields(method = "POST", room = %room_id))]
    pub async fn send(&self, room_id: &str, msg: &SendMessage) -> anyhow::Result<()> {
        self.send_indexed(room_id, msg).await.map(|_| ())
    }

    /// [`NubiClient::send`], with the index the engine gave the message
    /// (None when its answer did not say).
    pub async fn send_indexed(
        &self,
        room_id: &str,
        msg: &SendMessage,
    ) -> anyhow::Result<Option<u64>> {
        let url = format!(
            "{}/v1/spaces/{}/rooms/{}/messages",
            self.base_url, self.space, room_id
        );

        let mut last_err = String::new();
        let mut last_status: Option<u16> = None;
        let mut wait: Option<Duration> = None;
        for attempt in 1..=POST_ATTEMPTS {
            match self
                .client
                .post(&url)
                .header("Authorization", format!("Bearer {}", self.token))
                .json(msg)
                .send()
                .await
            {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        crate::telemetry::record_nubi_request(
                            "POST",
                            &status.as_u16().to_string(),
                            "send",
                        );
                        let index = resp
                            .json::<Value>()
                            .await
                            .ok()
                            .and_then(|v| v["global_index"].as_u64());
                        return Ok(index);
                    }
                    last_status = Some(status.as_u16());
                    wait = retry_after(&resp);
                    let body = short(&resp.text().await.unwrap_or_default());
                    last_err = format!("{} - {}", status, body);
                    if !retryable(status) {
                        crate::telemetry::record_nubi_request(
                            "POST",
                            &status.as_u16().to_string(),
                            "send",
                        );
                        return Err(
                            Refused(format!("Post to {} refused: {}", room_id, last_err)).into(),
                        );
                    }
                }
                Err(e) => {
                    last_status = None;
                    last_err = e.to_string();
                }
            }

            if attempt < POST_ATTEMPTS {
                let backoff = wait
                    .take()
                    .unwrap_or(Duration::from_millis(500 * (1 << (attempt - 1))));
                eprintln!(
                    "[nubi-agent] Post to {} failed ({}), retrying in {}ms",
                    room_id,
                    last_err,
                    backoff.as_millis()
                );
                tokio::time::sleep(backoff).await;
            }
        }

        let status_label = last_status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "transport_error".to_string());
        crate::telemetry::record_nubi_request("POST", &status_label, "send");
        anyhow::bail!("Failed to post message to {}: {}", room_id, last_err)
    }

    /// Build SSE stream URL
    pub fn stream_url(&self, rooms: &str) -> String {
        if rooms == "*" {
            format!("{}/v1/spaces/{}/stream", self.base_url, self.space)
        } else {
            format!(
                "{}/v1/spaces/{}/rooms/{}/stream",
                self.base_url, self.space, rooms
            )
        }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Whether `agent_id` is a bot rather than a person. The engine defaults
    /// `agent_type` to bot, so a card without one is a bot.
    pub async fn is_bot(&self, agent_id: &str) -> anyhow::Result<bool> {
        #[derive(Deserialize)]
        struct Card {
            #[serde(default)]
            agent_type: Option<String>,
        }
        // The sender comes off the stream: same characters as a room id, or
        // it doesn't go into a URL path.
        if !crate::agent::is_room_id(agent_id) {
            anyhow::bail!(
                "Refusing to look up malformed agent id {:?}",
                short(agent_id)
            );
        }
        let resp = self
            .client
            .get(format!(
                "{}/v1/spaces/{}/agents/{}",
                self.base_url, self.space, agent_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to look up agent {}: {}", agent_id, resp.status());
        }
        let card: Card = resp.json().await?;
        Ok(card.agent_type.as_deref() != Some("user"))
    }

    /// Who this agent is the personal assistant of, from its own card's
    /// `assistant_of`, with the person's display name (their id when their
    /// card cannot be read). Ok(None) when it assists nobody.
    pub async fn own_principal(&self) -> anyhow::Result<Option<Principal>> {
        #[derive(Deserialize)]
        struct AssistantOf {
            user: String,
        }
        #[derive(Deserialize)]
        struct Card {
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            assistant_of: Option<AssistantOf>,
        }
        let card = |id: String| {
            let url = format!("{}/v1/spaces/{}/agents/{}", self.base_url, self.space, id);
            async move {
                let resp = self
                    .client
                    .get(url)
                    .header("Authorization", format!("Bearer {}", self.token))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("Failed to read agent {}: {}", id, resp.status());
                }
                Ok::<Card, anyhow::Error>(resp.json().await?)
            }
        };
        let Some(user) = card(self.agent_id.clone())
            .await?
            .assistant_of
            .map(|a| a.user)
        else {
            return Ok(None);
        };
        if !crate::agent::is_room_id(&user) {
            anyhow::bail!("Malformed assistant_of user {:?}", short(&user));
        }
        let name = match card(user.clone()).await {
            Ok(c) => c.name.map(|n| one_line_name(&n)).filter(|n| !n.is_empty()),
            Err(e) => {
                eprintln!("[nubi-agent] Cannot read principal {}'s card: {}", user, e);
                None
            }
        };
        Ok(Some(Principal {
            name: name.unwrap_or_else(|| user.clone()),
            id: user,
        }))
    }

    /// Who is in a room, for the owner-private check of a local agent
    /// (K-LOCALAGENT X1). The engine's own GET room, the same call as
    /// `nubi_get_room`; never cached by the caller.
    pub async fn room_members(&self, room_id: &str) -> anyhow::Result<RoomMembers> {
        #[derive(Deserialize)]
        struct Member {
            agent_id: String,
        }
        #[derive(Deserialize, Default)]
        struct Kind {
            #[serde(default, rename = "type")]
            kind: String,
        }
        #[derive(Deserialize, Default)]
        struct Meta {
            #[serde(default)]
            is_public: bool,
            #[serde(default)]
            kind: Kind,
        }
        #[derive(Deserialize)]
        struct Room {
            #[serde(default)]
            members: Vec<Member>,
            #[serde(default)]
            meta: Meta,
        }
        if !crate::agent::is_room_id(room_id) {
            anyhow::bail!("Refusing to look up malformed room id {:?}", short(room_id));
        }
        let resp = self
            .client
            .get(format!(
                "{}/v1/spaces/{}/rooms/{}",
                self.base_url, self.space, room_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to read room {}: {}", room_id, resp.status());
        }
        let room: Room = resp.json().await?;
        Ok(RoomMembers {
            members: room.members.into_iter().map(|m| m.agent_id).collect(),
            is_public: room.meta.is_public,
            is_dm: room.meta.kind.kind == "dm",
        })
    }

    /// A room as `GET /v1/spaces/{space}/rooms/{room}` returns it, fresh
    /// (K-LOCALCOLLAB reads `meta`, `team_id` and `intake` from it).
    /// Complete `step` of the Work `room_id` with one of this agent's own
    /// messages there as the evidence.
    pub async fn complete_step(&self, room_id: &str, step: &str, index: u64) -> anyhow::Result<()> {
        if !crate::agent::is_room_id(room_id) || !crate::agent::is_room_id(step) {
            anyhow::bail!("Refusing a malformed room or step id");
        }
        let resp = self
            .client
            .post(format!(
                "{}/v1/spaces/{}/rooms/{}/steps/{}/complete",
                self.base_url, self.space, room_id, step
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .json(&serde_json::json!({"evidence": [{"room_id": room_id, "index": index}]}))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("completing {step} refused: {status} - {}", short(&body));
        }
        Ok(())
    }

    pub async fn room_detail(&self, room_id: &str) -> anyhow::Result<Value> {
        if !crate::agent::is_room_id(room_id) {
            anyhow::bail!("Refusing to look up malformed room id {:?}", short(room_id));
        }
        let resp = self
            .client
            .get(format!(
                "{}/v1/spaces/{}/rooms/{}",
                self.base_url, self.space, room_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to read room {}: {}", short(room_id), resp.status());
        }
        Ok(resp.json().await?)
    }

    /// Delete a room this agent owns (`DELETE /v1/spaces/{space}/rooms/{room}`):
    /// a Work it made that turned out not to be what it asked for.
    pub async fn delete_room(&self, room_id: &str) -> anyhow::Result<()> {
        if !crate::agent::is_room_id(room_id) {
            anyhow::bail!("Refusing to delete malformed room id {:?}", short(room_id));
        }
        let resp = self
            .client
            .delete(format!(
                "{}/v1/spaces/{}/rooms/{}",
                self.base_url, self.space, room_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!(
                "Failed to delete room {}: {}",
                short(room_id),
                resp.status()
            );
        }
        Ok(())
    }

    /// Create a Work (`POST /v1/spaces/{space}/rooms`, `room_type` steps)
    /// with `body` as is. A refusal comes back with the engine's error
    /// code, not as an error.
    pub async fn create_work(&self, body: &Value) -> anyhow::Result<CreatedWork> {
        let resp = self
            .client
            .post(format!("{}/v1/spaces/{}/rooms", self.base_url, self.space))
            .header("Authorization", format!("Bearer {}", self.token))
            .timeout(std::time::Duration::from_secs(15))
            .json(body)
            .send()
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            let room_id = v["id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("created Work has no id"))?;
            return Ok(CreatedWork::Created {
                room_id: room_id.to_string(),
            });
        }
        let code = v
            .pointer("/error/code")
            .or_else(|| v.get("code"))
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(CreatedWork::Refused {
            status: status.as_u16(),
            code,
        })
    }

    /// A local agent's settings as its owner set them in nubi (P1b):
    /// `GET /v1/spaces/{space}/agents/{agent}/local-settings`, read-only for
    /// the agent's own token. Ok(None) when there are none (404).
    pub async fn local_settings(&self) -> anyhow::Result<Option<RemoteLocalSettings>> {
        let resp = self
            .client
            .get(format!(
                "{}/v1/spaces/{}/agents/{}/local-settings",
                self.base_url, self.space, self.agent_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            anyhow::bail!("Failed to read local agent settings: {}", resp.status());
        }
        Ok(Some(resp.json().await?))
    }

    /// Commit a read offset for this room and return the server's resulting value.
    ///
    /// The server clamps monotonically, so committing 0 reads back the current
    /// offset without moving it — that is how a cold room is detected.
    pub async fn commit_offset(&self, room_id: &str, index: u64) -> anyhow::Result<u64> {
        let resp = match self
            .client
            .post(format!(
                "{}/v1/spaces/{}/rooms/{}/offset",
                self.base_url, self.space, room_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .json(&serde_json::json!({ "index": index }))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                crate::telemetry::record_nubi_request("POST", "transport_error", "offset");
                return Err(e.into());
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            crate::telemetry::record_nubi_request("POST", &status.as_u16().to_string(), "offset");
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Failed to commit offset: {} - {}", status, body);
        }

        crate::telemetry::record_nubi_request(
            "POST",
            &resp.status().as_u16().to_string(),
            "offset",
        );
        Ok(resp.json::<CommitResp>().await?.committed)
    }

    /// Fetch the newest entries in a room, oldest first.
    ///
    /// Uses `before_index` rather than a forward poll on purpose: a forward
    /// poll starts at the committed offset, so a room the agent has already
    /// read reads back empty. The server clamps `before_index` to the head,
    /// so the sentinel below means "the last `limit` entries". Neither form
    /// moves the read offset — committing is a separate call.
    pub async fn history(&self, room_id: &str, limit: usize) -> anyhow::Result<Vec<LogEntry>> {
        let resp = self
            .client
            .get(format!(
                "{}/v1/spaces/{}/rooms/{}/messages",
                self.base_url, self.space, room_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .query(&[
                ("before_index", u64::MAX.to_string()),
                ("limit", limit.to_string()),
            ])
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!(
                "Failed to fetch history for {}: {} - {}",
                room_id,
                status,
                body
            );
        }

        Ok(resp.json::<PollResp>().await?.entries)
    }

    /// Fetch one message by its global index, if the room has it.
    pub async fn message_at(&self, room_id: &str, index: u64) -> anyhow::Result<Option<LogEntry>> {
        let resp = self
            .client
            .get(format!(
                "{}/v1/spaces/{}/rooms/{}/messages",
                self.base_url, self.space, room_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .query(&[("from_index", index.to_string()), ("limit", "1".into())])
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!(
                "Failed to fetch message {} in {}: {} - {}",
                index,
                room_id,
                status,
                body
            );
        }

        Ok(resp
            .json::<PollResp>()
            .await?
            .entries
            .into_iter()
            .find(|e| e.global_index == index))
    }

    /// Download an attachment to `dest`, refusing anything over `max_bytes`.
    ///
    /// `/content` redirects to a short-lived object storage URL; reqwest
    /// follows it and drops the Authorization header on the way, so the
    /// token never leaves for the storage host. The file is written next to
    /// `dest` under a name of its own and renamed into place, so a partial
    /// download never sits at the path the prompt names and two downloads
    /// of the same file cannot write into each other.
    pub async fn download_upload(
        &self,
        room_id: &str,
        upload_id: &str,
        dest: &std::path::Path,
        max_bytes: u64,
    ) -> anyhow::Result<()> {
        // Ids come from message JSON. The engine only issues `up_` + hex,
        // but a value that could change the request path is never sent.
        if !is_upload_id(upload_id) {
            anyhow::bail!(
                "Refusing to fetch malformed upload id {:?}",
                short(upload_id)
            );
        }
        // Room ids come from the stream; same rule, so neither segment can
        // change the request path
        if !crate::agent::is_room_id(room_id) {
            anyhow::bail!(
                "Refusing to fetch from malformed room id {:?}",
                short(room_id)
            );
        }
        let mut resp = self
            .client
            .get(format!(
                "{}/v1/spaces/{}/rooms/{}/uploads/{}/content",
                self.base_url, self.space, room_id, upload_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = short(&resp.text().await.unwrap_or_default());
            anyhow::bail!("Failed to download {}: {} - {}", upload_id, status, body);
        }
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            anyhow::bail!("{} is larger than {} bytes", upload_id, max_bytes);
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > max_bytes {
                anyhow::bail!("{} is larger than {} bytes", upload_id, max_bytes);
            }
        }

        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dest.with_extension(format!("{}-{n}.part", std::process::id()));
        if let Err(e) = tokio::fs::write(&tmp, &bytes).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        // Rename is atomic; a concurrent download of the same file just
        // replaces it with identical bytes
        if let Err(e) = tokio::fs::rename(&tmp, dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        Ok(())
    }

    /// Open (or find) the thread on message `index` of `room_id` and return
    /// its room id. The engine answers the existing thread when there is one.
    pub async fn open_thread(&self, room_id: &str, index: u64) -> anyhow::Result<String> {
        // The thread's room meta, flattened: its id is `id`.
        #[derive(serde::Deserialize)]
        struct Thread {
            id: Option<String>,
        }
        let resp = self
            .client
            .post(format!(
                "{}/v1/spaces/{}/rooms/{}/messages/{}/thread",
                self.base_url, self.space, room_id, index
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .json(&serde_json::json!({}))
            .send()
            .await?;
        let status = resp.status();
        crate::telemetry::record_nubi_request("POST", &status.as_u16().to_string(), "thread");
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!(
                "Failed to open a thread on {}#{}: {} - {}",
                room_id,
                index,
                status,
                short(&body)
            );
        }
        let t: Thread = resp.json().await?;
        Ok(t.id
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("thread.{}.{}", room_id, index)))
    }

    /// Set typing status in a room
    pub async fn set_typing(&self, room_id: &str, typing: bool) -> anyhow::Result<()> {
        let resp = match self
            .client
            .post(format!(
                "{}/v1/spaces/{}/rooms/{}/typing",
                self.base_url, self.space, room_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .json(&serde_json::json!({ "typing": typing }))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                crate::telemetry::record_nubi_request("POST", "transport_error", "typing");
                return Err(e.into());
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            crate::telemetry::record_nubi_request("POST", &status.as_u16().to_string(), "typing");
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Failed to set typing: {} - {}", status, body);
        }

        crate::telemetry::record_nubi_request(
            "POST",
            &resp.status().as_u16().to_string(),
            "typing",
        );
        Ok(())
    }

    /// Tell the space what this agent is doing right now (`working` or
    /// `idle`, optionally in a room). The engine forgets it 120 s after the
    /// last post, so callers re-post it every minute.
    pub async fn set_status(
        &self,
        state: &str,
        room_id: Option<&str>,
        text: &str,
    ) -> anyhow::Result<()> {
        let resp = match self
            .client
            .post(format!(
                "{}/v1/spaces/{}/agents/{}/status",
                self.base_url, self.space, self.agent_id
            ))
            .header("Authorization", format!("Bearer {}", self.token))
            .timeout(std::time::Duration::from_secs(10))
            .json(&serde_json::json!({ "state": state, "room_id": room_id, "text": text }))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                crate::telemetry::record_nubi_request("POST", "transport_error", "status");
                return Err(e.into());
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            crate::telemetry::record_nubi_request("POST", &status.as_u16().to_string(), "status");
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Failed to set status: {} - {}", status, body);
        }

        crate::telemetry::record_nubi_request(
            "POST",
            &resp.status().as_u16().to_string(),
            "status",
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_carries_the_mandate_hash_only_when_given() {
        assert_eq!(post_metadata(&[], None, None), serde_json::json!({}));
        assert_eq!(
            post_metadata(&[], Some("sha256:ab"), None),
            serde_json::json!({"mandate_hash": "sha256:ab"})
        );
        let who = vec!["pine".to_string()];
        assert_eq!(
            post_metadata(&who, None, None),
            serde_json::json!({"cc": ["pine"]})
        );
    }

    #[test]
    fn usage_metadata_is_tokens_per_model_and_provider() {
        let mut models = BTreeMap::new();
        assert_eq!(usage_metadata("kiro", &models), None);
        let u = |input, output, cache_read| TokenUsage {
            input: Some(input),
            output: Some(output),
            cache_read,
            cache_write: None,
        };
        models.insert("claude-opus-4-5".to_string(), u(100, 20, Some(5)));
        // The same model under another name adds up under one id.
        models.insert("claude-opus-4.5".to_string(), u(1, 1, None));
        models.insert("claude-haiku-4-5-20251001".to_string(), u(7, 3, None));
        // A model that used nothing is left out.
        models.insert("claude-sonnet-4-6".to_string(), TokenUsage::default());
        assert_eq!(
            usage_metadata("kiro", &models),
            Some(serde_json::json!({
                "provider": "kiro",
                "models": {
                    "claude-haiku-4-5": {"input_tokens": 7, "output_tokens": 3,
                                         "cache_read_tokens": 0, "cache_write_tokens": 0},
                    "claude-opus-4-5": {"input_tokens": 101, "output_tokens": 21,
                                        "cache_read_tokens": 5, "cache_write_tokens": 0}
                }
            }))
        );
    }

    #[test]
    fn model_names_normalize_across_providers() {
        for (raw, want) in [
            ("claude-opus-4-5", "claude-opus-4-5"),
            ("claude-opus-4.5", "claude-opus-4-5"),
            ("Claude-Opus-4-5-20251101", "claude-opus-4-5"),
            ("claude-opus-4-5@20251101", "claude-opus-4-5"),
            (
                "us.anthropic.claude-opus-4-5-20251101-v1:0",
                "claude-opus-4-5",
            ),
            ("anthropic.claude-haiku-4-5", "claude-haiku-4-5"),
            ("claude-opus-5-5", "claude-opus-5-5"),
        ] {
            assert_eq!(normalize_model(raw), want, "{raw}");
        }
    }

    #[test]
    fn test_stream_url_all_rooms() {
        let client = NubiClient::new("http://localhost:9099", "token", "space1", "agent1");
        assert_eq!(
            client.stream_url("*"),
            "http://localhost:9099/v1/spaces/space1/stream"
        );
    }

    #[test]
    fn test_stream_url_specific_room() {
        let client = NubiClient::new("http://localhost:9099", "token", "space1", "agent1");
        assert_eq!(
            client.stream_url("general"),
            "http://localhost:9099/v1/spaces/space1/rooms/general/stream"
        );
    }

    #[test]
    fn test_base_url_trailing_slash() {
        let client = NubiClient::new("http://localhost:9099/", "token", "space1", "agent1");
        assert_eq!(
            client.stream_url("*"),
            "http://localhost:9099/v1/spaces/space1/stream"
        );
    }

    fn outgoing(text: &str) -> Outgoing<'_> {
        Outgoing {
            text,
            mentions: &[],
            cc: &[],
            mandate_hash: None,
            usage: None,
        }
    }

    #[tokio::test]
    async fn an_attachment_downloads_through_the_redirect_without_the_token() {
        use crate::mock_engine::{MockEngine, MockState};
        let engine = MockEngine::start(MockState {
            uploads: [("up_1".to_string(), b"\x89PNG data".to_vec())].into(),
            ..Default::default()
        })
        .await;
        let client = NubiClient::new(&engine.url, "secret-token", "s1", "bot");
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("up_1.png");

        client
            .download_upload("general", "up_1", &dest, 1024)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"\x89PNG data");
        // Storage is another host: the bearer token stays behind
        assert_eq!(engine.state().storage_auth, vec![None]);
        // No temporary file is left behind
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_malformed_upload_id_is_never_requested() {
        use crate::mock_engine::{MockEngine, MockState};
        let engine = MockEngine::start(MockState::default()).await;
        let client = NubiClient::new(&engine.url, "tok", "s1", "bot");
        let dir = tempfile::tempdir().unwrap();
        for id in [
            "up1/../../../v1/me",
            "up?x=1",
            "up#frag",
            "up%2F..",
            "",
            "..",
            "up 1",
        ] {
            let err = client
                .download_upload("general", id, &dir.path().join("x.png"), 1024)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("malformed"), "{id}: {err}");
        }
        for room in [
            "../../admin",
            "general/../me",
            "room?x=1",
            "room#x",
            "a%2F",
            "..",
            "",
        ] {
            let err = client
                .download_upload(room, "up_1", &dir.path().join("x.png"), 1024)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("malformed room"), "{room}: {err}");
        }
        // Nothing reached storage
        assert!(engine.state().storage_auth.is_empty());
        assert!(is_upload_id("up_0123abcdef"));
        for room in ["general", "dm.alice.bot", "thread.pr-review.621"] {
            assert!(crate::agent::is_room_id(room), "{room}");
        }
    }

    #[tokio::test]
    async fn concurrent_downloads_of_one_file_do_not_collide() {
        use crate::mock_engine::{MockEngine, MockState};
        let body = vec![7u8; 64 * 1024];
        let engine = MockEngine::start(MockState {
            uploads: [("up_1".to_string(), body.clone())].into(),
            ..Default::default()
        })
        .await;
        let client = NubiClient::new(&engine.url, "tok", "s1", "bot");
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("up_1.png");

        let runs = (0..8).map(|_| client.download_upload("general", "up_1", &dest, 1 << 20));
        for result in futures::future::join_all(runs).await {
            result.unwrap();
        }
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn an_oversized_or_missing_attachment_is_refused() {
        use crate::mock_engine::{MockEngine, MockState};
        let engine = MockEngine::start(MockState {
            uploads: [("big".to_string(), vec![0u8; 2048])].into(),
            ..Default::default()
        })
        .await;
        let client = NubiClient::new(&engine.url, "tok", "s1", "bot");
        let dir = tempfile::tempdir().unwrap();

        let dest = dir.path().join("big.png");
        let err = client
            .download_upload("general", "big", &dest, 1024)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
        assert!(!dest.exists());

        let err = client
            .download_upload("general", "nope", &dir.path().join("nope.png"), 1024)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
    }

    #[tokio::test]
    async fn connect_waits_out_an_engine_that_is_deploying() {
        use crate::mock_engine::{MockEngine, MockState};
        let engine = MockEngine::start(MockState {
            me_failures: vec![502, 503, 429],
            ..Default::default()
        })
        .await;
        let client = NubiClient::connect(&engine.url, "tok").await.unwrap();
        assert_eq!(client.agent_id(), "support-bot");
        assert!(engine.state().me_failures.is_empty());
    }

    #[tokio::test]
    async fn connect_still_stops_on_a_bad_token() {
        use crate::mock_engine::{MockEngine, MockState};
        let engine = MockEngine::start(MockState {
            me_failures: vec![401],
            ..Default::default()
        })
        .await;
        let err = NubiClient::connect(&engine.url, "tok").await.err().unwrap();
        assert!(err.to_string().contains("token"), "{err}");
    }

    #[tokio::test]
    async fn a_rate_limited_post_is_retried_under_one_id() {
        use crate::mock_engine::{MockEngine, MockState};
        let engine = MockEngine::start(MockState {
            post_failures: vec![429, 503],
            ..Default::default()
        })
        .await;
        let client = NubiClient::new(&engine.url, "tok", "s1", "bot");
        client.post("general", outgoing("hi")).await.unwrap();
        let state = engine.state();
        assert_eq!(state.posts.len(), 1);
        let ids: Vec<&String> = state.post_attempts.iter().map(|(_, id)| id).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    }

    #[tokio::test]
    async fn a_refused_post_is_not_retried() {
        use crate::mock_engine::{MockEngine, MockState};
        let engine = MockEngine::start(MockState {
            post_failures: vec![400],
            ..Default::default()
        })
        .await;
        let client = NubiClient::new(&engine.url, "tok", "s1", "bot");
        let err = client.post("general", outgoing("hi")).await.unwrap_err();
        assert!(err.downcast_ref::<Refused>().is_some(), "{err}");
        assert_eq!(engine.state().post_attempts.len(), 1);
    }
}
