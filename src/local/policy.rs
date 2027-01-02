//! Per turn of a local agent: which tier it runs at, in which folder, and
//! the nonce-only MCP config the harness gets.

use std::path::{Path, PathBuf};

use crate::agent::{family_of, is_room_id};
use crate::nubi::{NubiClient, RoomMembers};

use super::config::ServiceConfig;
use super::proxy::{Grant, GrantGuard, Proxy};
use super::tier::{self, ClaudeTierArgs, Tier};
use crate::harness::HarnessKind;

/// What a harness run of a local agent gets (see
/// [`crate::harness::Settings::local_run`]).
#[derive(Clone, Debug)]
pub struct RunPolicy {
    pub tier: Tier,
    /// Claude Code's flags for the tier; default (unused) for other CLIs.
    pub claude: ClaudeTierArgs,
    /// K-MULTIHARNESS: the tier in any other CLI's own shape
    /// ([`crate::harness::Harness::tier_args`]); None for Claude, which
    /// keeps [`Self::claude`].
    pub harness_args: Option<tier::TierArgs>,
    /// The run's own MCP config: proxy URL + nonce, never the token.
    pub mcp_config: PathBuf,
    /// cwd: a folder from the laptop's allowlist at T0..T3; at Chat an empty
    /// folder of nubi's own, so no `CLAUDE.md` or auto-memory of the owner's
    /// folder reaches a turn someone else steers (round 3 M2).
    pub workdir: PathBuf,
    /// Also readable (and at T1+ writable): the attachments folder.
    pub add_dirs: Vec<PathBuf>,
    /// The agent's skills as a Claude Code plugin, outside the work folder.
    pub plugin_dir: Option<PathBuf>,
    /// G1/A3: a member's Work turn. The run is killed unless the CLI itself
    /// shows it started on an API key (Claude: `apiKeySource` in the
    /// stream-json init event); a CLI that cannot show it is not started.
    /// Not in argv or env (L4 `d10_gate_does_not_change_argv_env`).
    pub require_api_key: bool,
    /// The CLI to spawn: the signed `harness_path`, so the binary that runs
    /// is the one the pin checked (durian rv-ws1 L3). None (the service
    /// file failed its hash check): by name from PATH, as before.
    pub program: Option<PathBuf>,
}

/// One turn's policy and the things that must die with the turn.
pub struct TurnGrant {
    pub policy: RunPolicy,
    pub owner_private: bool,
    /// A kerja run's fresh check (durian #85 L3): the runner stops the run
    /// as soon as it fails.
    pub recheck: Option<super::intake::Recheck>,
    /// rv-ws2 round 2 L5: the folder capped the turn below its tier; one
    /// line for the room (once an hour), so the owner knows why.
    pub capped_note: Option<String>,
    /// The laptop's settings (service.json or its keychain item) could not
    /// be read or did not match, so the turn fell to Chat. Set only in the
    /// owner's private DM, said once an hour (durian #91 L3): otherwise the
    /// fall is silent, and `service status` in a fresh process looks fine.
    pub settings_note: Option<&'static str>,
    /// A kerja run's steps (its own, in progress when it started).
    pub kerja: Option<super::intake::KerjaScope>,
    _scratch: Option<super::codex::ScratchDir>,
    _grant: GrantGuard,
    dir: PathBuf,
}

/// What the owner hears when a turn falls to Chat because the laptop's
/// settings can't be read (durian #91 L3).
pub const SETTINGS_UNREADABLE_NOTE: &str =
    "I can't read or verify my settings on this laptop, so I'm \
running chat-only (no file tools). Open Nubi on this laptop, or restart the agent, to fix it.";

/// A turn refused before any run, with what the room hears (once an hour):
/// the CLI changed since it was pinned, or cannot guarantee the tier.
#[derive(Debug)]
pub struct TurnRefused(pub String);

impl std::fmt::Display for TurnRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TurnRefused {}

/// What the room hears when the pinned CLI changed (D5).
pub const PIN_CHANGED_NOTE: &str = "My owner's coding CLI changed since it was set up (an \
update or another install), so I won't run it until my owner confirms it again in the nubi \
desktop app.";

impl Drop for TurnGrant {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// X1 (tightened by durian #50): a room is owner-private only when it is the
/// owner's DM with the agent: kind DM, not public, members exactly the owner
/// and the agent. A group that happens to hold just those two does not count
/// (someone can plant an instruction there and leave). A thread counts when
/// its root is that DM and its own members are among those two.
///
/// Checked once per turn, before the run (durian L1): the grant and tier
/// then hold for the whole run. A DM's members are fixed by the engine, so
/// nobody can join an owner-private room mid-run; a shared room is Chat and
/// held by the proxy from the first call.
pub fn owner_private(
    root: &RoomMembers,
    thread: Option<&RoomMembers>,
    owner: &str,
    agent: &str,
) -> bool {
    let only_us =
        |m: &RoomMembers| !m.is_public && m.members.iter().all(|a| a == owner || a == agent);
    root.is_dm
        && only_us(root)
        && root.members.iter().any(|a| a == owner)
        && root.members.iter().any(|a| a == agent)
        && thread.is_none_or(only_us)
}

pub struct LocalAgent {
    /// service.json as it was when the service started. Each turn reads the
    /// file again (durian H1): a `service set` that narrows the limits
    /// applies to the next turn, no restart needed.
    pub cfg: ServiceConfig,
    pub agent_id: String,
    pub owner: String,
    /// The settings hash in the keychain matched service.json at start.
    /// Informational: every turn checks it again (round 3 M3), so a keyring
    /// still locked at boot does not pin the service to Chat.
    pub integrity_ok: bool,
    pub proxy: Proxy,
    nubi: NubiClient,
    runs_dir: PathBuf,
    plugin_dir: Option<PathBuf>,
    attachments_dir: Option<PathBuf>,
    /// Re-read service.json and the keychain hash each turn. Off in unit
    /// tests that build a LocalAgent by hand.
    reload: bool,
    /// The cwd each room's last run had: Claude Code keys sessions by cwd,
    /// so a room whose folder changed starts a new session (round 3 L12).
    last_cwd: std::sync::Mutex<std::collections::HashMap<String, PathBuf>>,
    /// Root rooms already seen to be intake Works: a read of one that fails
    /// later refuses the turn (silent) instead of failing it with an
    /// apology in the Work room (durian #85 round 2 L4).
    intake_rooms: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The CLI this agent runs (`service.json` `harness`).
    harness: HarnessKind,
    /// K-MULTIHARNESS: the tiers the CLI proved at start; a turn is clamped
    /// to the highest one at or below what it would get. None: no clamp
    /// (Claude Code, whose version gate is checked at setup, unchanged
    /// until WS-1b).
    supported: Option<Vec<Tier>>,
    pin_cache: std::sync::Arc<super::pin::PinCache>,
}

/// The laptop's limits for one turn.
#[derive(Clone, Debug)]
pub struct Limits {
    pub cfg: ServiceConfig,
    /// The keychain hash matched; false = Chat, and no folder from the file.
    pub integrity_ok: bool,
}

impl Limits {
    pub fn max_tier(&self) -> Tier {
        if self.integrity_ok {
            self.cfg.max_tier
        } else {
            Tier::Chat
        }
    }
}

impl std::fmt::Debug for LocalAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalAgent")
            .field("name", &self.cfg.name)
            .field("max_tier", &self.max_tier())
            .field("integrity_ok", &self.integrity_ok)
            .finish()
    }
}

impl LocalAgent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: ServiceConfig,
        agent_id: String,
        owner: String,
        integrity_ok: bool,
        proxy: Proxy,
        nubi: NubiClient,
        runs_dir: PathBuf,
        plugin_dir: Option<PathBuf>,
        attachments_dir: Option<PathBuf>,
    ) -> Self {
        sweep_runs(&runs_dir);
        let harness = super::config::harness_kind(&cfg.harness).unwrap_or(HarnessKind::Claude);
        // Until `service run` sets what the install proved
        // ([`Self::with_supported`]), another CLI gets the Chat floor only.
        let supported = (harness != HarnessKind::Claude).then(Vec::new);
        Self {
            harness,
            supported,
            pin_cache: Default::default(),
            cfg,
            agent_id,
            owner,
            integrity_ok,
            proxy,
            nubi,
            runs_dir,
            plugin_dir,
            attachments_dir,
            reload: true,
            last_cwd: Default::default(),
            intake_rooms: Default::default(),
        }
    }

    /// Turns that may run at once, from service.json as it is now (K-MULTILOCAL
    /// A: changed without a restart). Unsigned and clamped to 1..=4 (D2),
    /// so no keychain read. `None` when the file can't be read or parsed:
    /// the caller keeps the limit it has (rv-a1 L2), never the one from start.
    pub fn parallel_turns(&self) -> Option<usize> {
        if !self.reload {
            return Some(self.cfg.parallel_turns());
        }
        ServiceConfig::load(&self.cfg.name)
            .ok()
            .map(|c| c.parallel_turns())
    }

    /// Keep the limits read at start (tests with no service.json on disk).
    pub fn without_reload(mut self) -> Self {
        self.reload = false;
        self
    }

    /// Set the tiers the CLI proved (`service run`, tests).
    pub fn with_supported(mut self, supported: Option<Vec<Tier>>) -> Self {
        self.supported = supported;
        self
    }

    /// D5/N1: the files the CLI runs now are the pinned ones. No pin:
    /// fine for Claude Code (installs from before the pin), refused for
    /// any other CLI. A rehash (size, mtime or ctime moved) also runs the
    /// CLI's self-test, and the new stamps are kept only once it passed
    /// (durian rv-ws2 M1). Runs on a blocking thread: a self-test can take
    /// tens of seconds (rv-ws2 L12).
    async fn check_pin(&self, limits: &Limits) -> Result<(), String> {
        let cfg = limits.cfg.clone();
        let integrity_ok = limits.integrity_ok;
        let kind = self.harness;
        let cache = self.pin_cache.clone();
        tokio::task::spawn_blocking(move || check_pin(kind, &cfg, integrity_ok, &cache))
            .await
            .map_err(|e| format!("pin check: {e}"))?
    }

    pub fn max_tier(&self) -> Tier {
        if self.integrity_ok {
            self.cfg.max_tier
        } else {
            Tier::Chat
        }
    }

    /// service.json and its keychain hash, read now. Anything unreadable or
    /// not matching: Chat (fail closed). The identity fields must not move.
    pub async fn limits(&self) -> Limits {
        if !self.reload {
            return Limits {
                cfg: self.cfg.clone(),
                integrity_ok: self.integrity_ok,
            };
        }
        let name = self.cfg.name.clone();
        let fail = |why: String| {
            eprintln!("[nubi-agent] {why}: running at Chat");
            // What `service status` (another process, which may read the
            // Keychain fine) reports for this one (palm #283).
            super::service::write_degraded(&name, &why);
            Limits {
                cfg: self.cfg.clone(),
                integrity_ok: false,
            }
        };
        let cfg = match ServiceConfig::load(&self.cfg.name) {
            Ok(c) => c,
            Err(e) => return fail(format!("service.json unreadable ({e})")),
        };
        if cfg.name != self.cfg.name
            || cfg.agent_id != self.cfg.agent_id
            || cfg.owner != self.cfg.owner
            || cfg.harness != self.cfg.harness
            || cfg.harness_path != self.cfg.harness_path
            || cfg.path_env != self.cfg.path_env
        {
            return fail("service.json changed its identity or harness since start".into());
        }
        // The backend the file names now (round 3 L7: a `set` that moved
        // the secret applies on the next turn). It is covered by the hash,
        // and macOS reads nothing but the Keychain (round 3 M1). Computed
        // again every turn, not pinned to the start (round 3 M3).
        match super::keychain::load_async(&cfg.name, cfg.secret_backend).await {
            Ok(s) if s.settings_hash == cfg.security_hash() => {
                super::service::clear_degraded(&cfg.name);
                Limits {
                    cfg,
                    integrity_ok: true,
                }
            }
            Ok(_) => fail("service.json does not match its keychain hash".into()),
            Err(e) => fail(format!("keychain unreadable ({e})")),
        }
    }

    /// Owner-private, asked of the engine now (no cache): a member who just
    /// joined drops the very next turn to Chat. Any failure: false.
    async fn is_owner_private(&self, room: &str) -> bool {
        let root = family_of(room);
        if !is_room_id(&root) {
            return false;
        }
        let root_m = match self.nubi.room_members(&root).await {
            Ok(m) => m,
            Err(e) => {
                eprintln!("[nubi-agent] members of {root}: {e}; running at Chat");
                return false;
            }
        };
        let thread_m = if root != room {
            match self.nubi.room_members(room).await {
                Ok(m) => Some(m),
                Err(e) => {
                    eprintln!("[nubi-agent] members of {room}: {e}; running at Chat");
                    return false;
                }
            }
        } else {
            None
        };
        owner_private(&root_m, thread_m.as_ref(), &self.owner, &self.agent_id)
    }

    /// K-LOCALCOLLAB: whether this turn works on an approved intake Work.
    /// `Ok(None)`: the room (and its root) is no intake Work: the normal
    /// rules apply. `Err` with [`Refused`](super::intake::Refused): the
    /// room is an intake Work, or a thread of one, this turn must not run
    /// in, whatever the settings say (durian #85 M2): closed, changed since
    /// the owner approved it, approved under another mandate, someone
    /// else's, intake off or its settings unreadable (L5). A plain `Err`:
    /// nubi could not say (no run, tried again like any failed run). Read
    /// fresh every turn, never cached. DMs are never Works (L7).
    pub async fn kerja_scope(
        &self,
        room: &str,
        remote: Option<&crate::nubi::RemoteLocalSettings>,
        mandate: Option<&str>,
    ) -> anyhow::Result<Option<super::intake::KerjaScope>> {
        use super::intake::{self, Refused};
        let root = intake::root_of(room);
        let out = kerja_scope_at(
            &self.nubi,
            &self.agent_id,
            &self.owner,
            room,
            remote,
            mandate,
        )
        .await;
        let mut known = self.intake_rooms.lock().unwrap();
        match &out {
            // Both mean the root is an intake Work
            Ok(Some(_)) => {
                known.insert(root);
            }
            Err(e) if intake::is_refused(e) => {
                known.insert(root);
            }
            // nubi could not say, but this room is known to be an intake
            // Work: never the generic apology in it (durian #85 round 2 L4)
            Err(e) if known.contains(&root) => {
                return Err(Refused(format!("{room}: {e}")).into());
            }
            _ => {}
        }
        drop(known);
        out
    }

    /// The [`Recheck`](super::intake::Recheck) of a kerja run in `room`:
    /// settings and the Work read fresh, the same rules as at its start.
    fn recheck(&self, room: &str, mandate: Option<&str>) -> super::intake::Recheck {
        use futures::FutureExt;
        let (nubi, agent, owner) = (self.nubi.clone(), self.agent_id.clone(), self.owner.clone());
        let (room, mandate) = (room.to_string(), mandate.map(str::to_string));
        super::intake::Recheck(std::sync::Arc::new(move || {
            let (nubi, agent, owner) = (nubi.clone(), agent.clone(), owner.clone());
            let (room, mandate) = (room.clone(), mandate.clone());
            async move {
                let remote = nubi
                    .local_settings()
                    .await
                    .map_err(|e| format!("settings unreadable: {e}"))?;
                match kerja_scope_at(
                    &nubi,
                    &agent,
                    &owner,
                    &room,
                    remote.as_ref(),
                    mandate.as_deref(),
                )
                .await
                {
                    Ok(Some(_)) => Ok(()),
                    Ok(None) => Err("no longer an approved Work".into()),
                    Err(e) => Err(e.to_string()),
                }
            }
            .boxed()
        }))
    }
}

/// [`LocalAgent::kerja_scope`] for `agent` of `owner`.
async fn kerja_scope_at(
    nubi: &NubiClient,
    agent: &str,
    owner: &str,
    room: &str,
    remote: Option<&crate::nubi::RemoteLocalSettings>,
    mandate: Option<&str>,
) -> anyhow::Result<Option<super::intake::KerjaScope>> {
    {
        use super::intake::{self, Refused};
        if family_of(room).starts_with("dm.") {
            return Ok(None);
        }
        let root = intake::root_of(room);
        let detail = nubi
            .room_detail(&root)
            .await
            .map_err(|e| anyhow::anyhow!("cannot tell whether {root} is an approved Work: {e}"))?;
        if !intake::is_intake_work(&detail) {
            return Ok(None);
        }
        if root != room {
            // A thread of an intake Work is never a place to work from
            return Err(
                Refused(format!("{room} is a thread of a Work taken from a member")).into(),
            );
        }
        let on = remote.is_some_and(|r| {
            r.intake_effective == Some(true) && r.owner_user_id.as_deref() == Some(owner)
        });
        if !on {
            return Err(Refused(format!(
                "{room} is a Work taken from a member and intake is off (or unreadable)"
            ))
            .into());
        }
        let scope = match intake::check_work(&detail, agent, owner) {
            Ok(Some(scope)) => scope,
            Ok(None) => return Ok(None),
            Err(why) => return Err(Refused(format!("{room}: {why}")).into()),
        };
        intake::check_mandate(&detail, mandate).map_err(|why| -> anyhow::Error {
            if why == intake::MANDATE_CHANGED {
                intake::MandateChanged(format!("{room}: {why}")).into()
            } else {
                Refused(format!("{room}: {why}")).into()
            }
        })?;
        Ok(Some(scope))
    }
}

/// [`LocalAgent::check_pin`]'s work, off the async runtime.
fn check_pin(
    kind: HarnessKind,
    cfg: &ServiceConfig,
    integrity_ok: bool,
    cache: &super::pin::PinCache,
) -> Result<(), String> {
    if super::config::harness_kind(&cfg.harness) != Some(kind) {
        return Err(format!("unknown or changed harness {:?}", cfg.harness));
    }
    let h = kind.harness();
    // A pin from a file that failed its hash check proves nothing
    // (durian rv-ws1 L3): another CLI does not run at all; Claude Code
    // runs as before a pin existed (at Chat, by name).
    if !integrity_ok {
        if kind == HarnessKind::Claude {
            return Ok(());
        }
        return Err(format!(
            "{}: service.json failed its hash check, the pin cannot be trusted",
            h.binary()
        ));
    }
    let Some(pins) = &cfg.harness_pin else {
        if kind == HarnessKind::Claude {
            return Ok(());
        }
        return Err(format!("{} has no pinned binary", h.binary()));
    };
    let now = h.executed_binaries(&cfg.harness_path)?;
    cache.check(pins, &now, || {
        h.self_test(&cfg.harness_path, &tier::TierCtx::default())
    })
}

impl LocalAgent {
    /// Work out the turn's tier and write its nonce config.
    /// `base_config` is the harness's shared MCP config (proxy URL, no token).
    /// `mandate` is the hash of the mandate in the turn's prompt: a Work
    /// runs only under the one its owner approved (palm #93).
    pub async fn begin_turn(
        &self,
        room: &str,
        base_config: &Path,
        mandate: Option<&str>,
    ) -> anyhow::Result<TurnGrant> {
        let limits = self.limits().await;
        if let Err(why) = self.check_pin(&limits).await {
            eprintln!("[nubi-agent] {room}: not run, {why}");
            return Err(TurnRefused(PIN_CHANGED_NOTE.into()).into());
        }
        // Unreadable settings in nubi: Chat, not T0 (durian L2).
        let (remote, remote_ok) = match self.nubi.local_settings().await {
            Ok(r) => (r, true),
            Err(e) => {
                eprintln!("[nubi-agent] local settings unreadable ({e}); running at Chat");
                (None, false)
            }
        };
        let remote_tier = match remote.as_ref().and_then(|r| r.tier.as_deref()) {
            None => None,
            Some(t) => match Tier::parse(t) {
                Some(t) => Some(t),
                None => {
                    eprintln!("[nubi-agent] unknown tier {t:?} from nubi; using T0");
                    Some(Tier::T0)
                }
            },
        };
        let mut max = if remote_ok {
            limits.max_tier()
        } else {
            Tier::Chat
        };
        // Settings that exist must name this laptop's owner (durian L2).
        if let Some(r) = remote.as_ref() {
            if r.owner_user_id.as_deref() != Some(self.owner.as_str()) {
                eprintln!(
                    "[nubi-agent] nubi names another owner than this laptop: running at Chat"
                );
                max = Tier::Chat;
            }
        }
        // K-LOCALCOLLAB: a turn in an approved intake Work runs at its Work
        // tier, held to the Work room (doc ypky Alur 5-7, M2, M3). In an
        // intake Work nothing else ever runs, whatever the settings say
        // (durian #85 M2); other rooms are what they were.
        let kerja = self
            .kerja_scope(room, remote.as_ref().filter(|_| remote_ok), mandate)
            .await?;
        // G1: a Work comes from a member. Whether it may run on this CLI is
        // the agent's call at turn start (`AgentConfig::harness_auth`, the
        // one place auth lives); the run itself must then show its API key
        // (`RunPolicy::require_api_key`).
        let recheck = kerja.as_ref().map(|_| self.recheck(room, mandate));
        let owner_private =
            kerja.is_none() && max > Tier::Chat && self.is_owner_private(room).await;
        // Fell to Chat on the laptop's own settings: tell the owner, in
        // their DM only (durian #91 L3). Asked only on that failure.
        let settings_note =
            (!limits.integrity_ok && kerja.is_none() && self.is_owner_private(room).await)
                .then_some(SETTINGS_UNREADABLE_NOTE);
        let mut tier = match &kerja {
            Some(_) => {
                super::intake::work_tier(remote.as_ref().and_then(|r| r.work_tier.as_deref()), max)
            }
            None => tier::effective(remote_tier, max, owner_private),
        };
        if let Some(rt) = remote_tier {
            if rt > tier && owner_private {
                eprintln!(
                    "[nubi-agent] nubi asked for {rt}, the laptop allows {max}: running at {tier}"
                );
            }
        }
        // K-MULTIHARNESS: only a tier the CLI proved (they need not be
        // contiguous), checked at every turn, not only at setup.
        if let Some(supported) = &self.supported {
            let clamped = tier::clamp_supported(tier, supported);
            if clamped != tier {
                eprintln!("[nubi-agent] {room}: the CLI proved no {tier}: running at {clamped}");
                tier = clamped;
            }
        }

        let dir = self
            .runs_dir
            .join(format!("run-{}", &super::proxy::new_nonce()[..16]));
        create_private_dir(&dir)?;

        let home = dirs::home_dir().unwrap_or_default();
        // A file that failed its hash check gives no folder (durian M8).
        let workdirs: &[super::workdir::Workdir] = if limits.integrity_ok {
            &limits.cfg.workdirs
        } else {
            &[]
        };
        let wd = super::workdir::pick(
            workdirs,
            remote.as_ref().and_then(|r| r.workdir_id.as_deref()),
        );
        let mut workdir = match wd.map(|w| {
            super::workdir::validate(
                &w.path,
                &home,
                &[self.runs_dir.clone(), super::config::state_root()],
            )
        }) {
            Some(Ok(p)) => Some(p),
            other => {
                if let Some(Err(e)) = other {
                    eprintln!("[nubi-agent] work folder refused ({e}); running at Chat");
                }
                tier = Tier::Chat;
                None
            }
        };
        if tier == Tier::Chat {
            workdir = None;
        }
        let workdir = match workdir {
            Some(p) => p,
            None => self.chat_dir(&dir)?,
        };
        // What only this folder, now, can tell (rv-ws2 M5/M6: Codex on
        // Linux, a protected name below the glob scan depth or a
        // case-insensitive volume).
        // A folder walk of up to 200k entries and a probe file: off the
        // async runtime (rv-ws2 round 2 L5). A failed task runs at T0 at most.
        let kind = self.harness;
        let (want, wd) = (tier, workdir.clone());
        let capped = tokio::task::spawn_blocking(move || kind.harness().cap_tier(want, &wd))
            .await
            .unwrap_or(want.min(Tier::T0));
        let mut capped_note = None;
        if capped < tier {
            eprintln!("[nubi-agent] {room}: the CLI can't hold {tier} in this folder: running at {capped}");
            capped_note = Some(format!(
                "Running at {capped}, not {tier}: {} can't keep this folder's protected files \
(.git and agent configs) read-only here, e.g. one sits deeper than it checks or the volume \
ignores case.",
                self.harness.harness().binary()
            ));
            tier = capped;
        }
        let repo = tier::git_repo_root(&workdir).map(Path::to_path_buf);

        let grant = self.proxy.grant(Grant {
            trigger_room: room.to_string(),
            restricted: !owner_private,
            kerja: kerja.clone(),
            recheck: recheck.clone(),
        });
        // Built from scratch (durian M3): only the mandate hash is taken
        // from the shared config, and only if it is a plain hex string. No
        // other server, command or header from a file can reach the run.
        let mandate = std::fs::read_to_string(base_config)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| {
                v["mcpServers"]["nubi"]["headers"]["X-Nubi-Mandate-Hash"]
                    .as_str()
                    .map(str::to_string)
            })
            .filter(|h| {
                h.len() <= 128 && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':')
            });
        let harness = self.harness.harness();
        let proxy_url = self.proxy.url();
        let mcp_config = harness.local_mcp(
            &crate::harness::LocalMcp {
                url: &proxy_url,
                nonce: &grant.nonce,
                mandate_hash: mandate.as_deref(),
            },
            &dir,
        )?;

        eprintln!(
            "[nubi-agent] {room}: tier {tier} (owner-private: {owner_private}, ceiling {max}{})",
            if kerja.is_some() {
                ", approved Work"
            } else {
                ""
            }
        );
        // A Work never runs code from the folder, whatever the laptop
        // allows for its owner (doc ypky M2)
        let run_code: &[String] = if kerja.is_some() {
            &[]
        } else {
            &limits.cfg.t2_run_code
        };
        // The run's PATH: the signed one whenever the hash checks out now,
        // even if the keychain was locked at boot and the service took the
        // login shell's (round 4 L5).
        let base_path = if limits.integrity_ok {
            super::service::signed_path(&limits.cfg)
        } else {
            std::env::var("PATH").unwrap_or_default()
        };
        // T2 in a repo: git by absolute path from the signed PATH, never
        // from a folder the run can write (round 5 L5).
        let t2_git = match (tier, repo.as_deref()) {
            (Tier::T2, Some(repo)) => {
                let mut writable: Vec<PathBuf> = self.attachments_dir.iter().cloned().collect();
                writable.push(repo.to_path_buf());
                writable.push(self.runs_dir.clone());
                super::gitwrap::find_git(&base_path, &writable)
            }
            _ => None,
        };
        let exec_read = match &t2_git {
            Some(git) => {
                let mut v = vec![git.clone()];
                v.extend(super::gitwrap::self_exe().ok());
                v
            }
            None => Vec::new(),
        };
        // rv-ws2 round 2 L10 (palm #134): a Codex T1/T2 turn gets its own
        // scratch folder as TMPDIR, removed with the grant.
        let scratch = match (self.harness, tier) {
            (HarnessKind::Codex, Tier::T1 | Tier::T2) => {
                let turn = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                Some(super::codex::ScratchDir::create(&self.runs_dir, &turn)?)
            }
            _ => None,
        };
        let ctx = tier::TierCtx {
            workdir: workdir.clone(),
            attachments: self.attachments_dir.iter().cloned().collect(),
            repo: repo.clone(),
            t2_allow: limits.cfg.t2_allow.clone(),
            t2_run_code: run_code.to_vec(),
            kerja: kerja.is_some(),
            proxy_mcp: proxy_url.clone(),
            run_dir: dir.clone(),
            exec_read,
            scratch: scratch.as_ref().map(|s| s.path().to_path_buf()),
        };
        let (mut claude, mut harness_args) = match harness.tier_args(tier, &ctx) {
            Some(tier::TierArgs::Claude(c)) => (c, None),
            Some(other) => (ClaudeTierArgs::default(), Some(other)),
            None => {
                eprintln!(
                    "[nubi-agent] {room}: not run, {} cannot guarantee {tier}",
                    harness.binary()
                );
                return Err(TurnRefused(format!(
                    "My owner's coding CLI ({}) can't guarantee the {tier} tier, so I didn't run it.",
                    harness.binary()
                ))
                .into());
            }
        };
        if let Some(scope) = &kerja {
            let note = super::intake::kerja_note(scope);
            claude.note = Some(match claude.note.take() {
                Some(n) => format!("{n}\n\n{note}"),
                None => note,
            });
        }
        // T2 in a repo: `nubi-git` first on PATH, from the run's own folder
        // (round 4 M1/M2).
        let path = match (tier, repo.as_deref()) {
            (Tier::T2, Some(repo)) => match &t2_git {
                Some(git) => {
                    let attachments: Vec<PathBuf> = self.attachments_dir.iter().cloned().collect();
                    let bin = dir.join("bin");
                    create_private_dir(&bin)?;
                    super::gitwrap::install(
                        &bin,
                        &super::gitwrap::self_exe()?,
                        git,
                        repo,
                        &attachments,
                    )?;
                    super::gitwrap::path_with(&bin, &base_path)
                }
                None => {
                    eprintln!(
                        "[nubi-agent] no git on the signed PATH outside the work folder; \
                         T2 runs without git"
                    );
                    base_path
                }
            },
            _ => base_path,
        };
        match harness_args.as_mut() {
            Some(tier::TierArgs::Codex(a)) => a.env.push(("PATH".into(), path)),
            Some(tier::TierArgs::OpenCode(a)) => a.env.push(("PATH".into(), path)),
            Some(tier::TierArgs::Agy(a)) => a.env.push(("PATH".into(), path)),
            Some(tier::TierArgs::Claude(_)) | None => claude.env.push(("PATH".into(), path)),
        }
        Ok(TurnGrant {
            policy: RunPolicy {
                tier,
                claude,
                harness_args,
                mcp_config,
                workdir,
                add_dirs: self.attachments_dir.iter().cloned().collect(),
                plugin_dir: self.plugin_dir.clone(),
                require_api_key: kerja.is_some(),
                program: limits
                    .integrity_ok
                    .then(|| harness.local_program(&limits.cfg.harness_path)),
            },
            owner_private,
            recheck,
            capped_note,
            settings_note,
            kerja,
            _scratch: scratch,
            _grant: grant,
            dir,
        })
    }
}

impl LocalAgent {
    /// The cwd of a Chat turn: one empty folder of nubi's own, the same for
    /// every Chat turn so a shared room's session resumes. Chat has no file
    /// tools, so nothing writes there; if something did, the turn gets a
    /// fresh empty folder of its own instead.
    fn chat_dir(&self, run_dir: &Path) -> std::io::Result<PathBuf> {
        let chat = self.runs_dir.join("chat");
        create_private_dir(&chat)?;
        let empty = std::fs::read_dir(&chat)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
        if empty {
            return Ok(chat);
        }
        eprintln!(
            "[nubi-agent] {} is not empty: this Chat turn gets its own folder",
            chat.display()
        );
        let own = run_dir.join("empty");
        create_private_dir(&own)?;
        Ok(own)
    }

    /// Whether a run in `room` may resume its session in `cwd`: not when
    /// the room's last run here had another folder (Claude Code keys
    /// sessions by cwd, round 3 L12). Records `cwd` for the next turn.
    pub fn same_cwd(&self, room: &str, cwd: &Path) -> bool {
        let mut m = self.last_cwd.lock().unwrap_or_else(|e| e.into_inner());
        match m.insert(room.to_string(), cwd.to_path_buf()) {
            Some(prev) => prev == cwd,
            None => true,
        }
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Remove the `run-*` and scratch folders a killed process left behind.
pub fn sweep_runs(runs_dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(runs_dir) {
        for e in entries.flatten() {
            let n = e.file_name();
            let n = n.to_string_lossy();
            if n.starts_with("run-") || n == super::codex::SCRATCH_PARENT {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

/// What a denied tool call was trying to do, in words that name no command
/// or path (v5 low (c)).
pub fn denial_category(tool: &str) -> &'static str {
    match tool {
        "Bash" | "PowerShell" => "run a shell command",
        "Edit" | "Write" | "NotebookEdit" | "MultiEdit" => "change files",
        "Read" | "Grep" | "Glob" | "LS" => "read files outside the work folder",
        "WebFetch" | "WebSearch" => "use the web",
        t if t.starts_with("mcp__") => "use a nubi tool outside this room",
        _ => "use a tool",
    }
}

/// The one line posted after a turn that was refused something.
pub fn denial_notice(denied: &[String], tier: Tier) -> Option<String> {
    let mut cats: Vec<&str> = denied.iter().map(|t| denial_category(t)).collect();
    cats.sort();
    cats.dedup();
    if cats.is_empty() {
        return None;
    }
    let tier_txt = match tier {
        Tier::Chat => "chat only (this room is not a private room with my owner)".to_string(),
        t => t.to_string(),
    };
    Some(format!(
        "Needed permission to {}; this agent runs at tier {tier_txt} here. Details are in the local log on the owner's computer.",
        cats.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(members: &[&str], public: bool) -> RoomMembers {
        RoomMembers {
            members: members.iter().map(|s| s.to_string()).collect(),
            is_public: public,
            is_dm: true,
        }
    }

    /// durian H1: a `service set` that narrows the limits reaches the
    /// running service on its next turn; a hand edit drops it to Chat.
    #[tokio::test]
    async fn limits_are_read_again_every_turn() {
        use super::super::config::{self, CONFIG_VERSION};
        use super::super::keychain::{self, Backend, Secret};
        let dir = std::env::temp_dir().join(format!("nubi-limits-{}", uuid::Uuid::new_v4()));
        // Only this test sets these (debug builds honour them).
        std::env::set_var("NUBI_AGENT_SERVICE_DIR", dir.join("state"));
        std::env::set_var("NUBI_AGENT_SECRET_DIR", dir.join("secret"));
        let mut cfg = ServiceConfig {
            version: CONFIG_VERSION,
            name: "limits-test".into(),
            agent_id: "a".into(),
            owner: "o".into(),
            url: "http://127.0.0.1:9".into(),
            harness: "claude".into(),
            harness_path: "/usr/bin/claude".into(),
            path_env: "/usr/bin".into(),
            max_tier: Tier::T2,
            workdirs: vec![],
            t2_allow: vec![],
            t2_run_code: vec![],
            secret_backend: Backend::File,
            harness_pin: None,
            max_parallel_turns: None,
            display_name: None,
            space_id: None,
            space_name: None,
        };
        let mut secret = Secret {
            token: "t".into(),
            url: cfg.url.clone(),
            mcp_url: "http://127.0.0.1:9/mcp".into(),
            agent_id: "a".into(),
            space: "s".into(),
            owner: "o".into(),
            settings_hash: cfg.security_hash(),
        };
        keychain::store(&cfg.name, &secret).unwrap();
        cfg.save().unwrap();
        let proxy = super::super::proxy::Proxy::start("http://127.0.0.1:9/mcp", "t")
            .await
            .unwrap();
        let local = LocalAgent::new(
            cfg.clone(),
            "a".into(),
            "o".into(),
            true,
            proxy,
            NubiClient::new("http://127.0.0.1:9", "t", "s", "a"),
            dir.join("runs"),
            None,
            None,
        );
        assert_eq!(local.limits().await.max_tier(), Tier::T2);
        // round 3 M3: a keychain miss at start (integrity false then) does
        // not pin the service to Chat once the hash reads fine.
        let late = LocalAgent::new(
            cfg.clone(),
            "a".into(),
            "o".into(),
            false,
            local.proxy.clone(),
            NubiClient::new("http://127.0.0.1:9", "t", "s", "a"),
            dir.join("runs2"),
            None,
            None,
        );
        assert_eq!(late.limits().await.max_tier(), Tier::T2);
        // round 3 L12: a room whose cwd changed does not resume
        assert!(late.same_cwd("r", Path::new("/w/a")));
        assert!(late.same_cwd("r", Path::new("/w/a")));
        assert!(!late.same_cwd("r", Path::new("/w/b")));
        assert!(late.same_cwd("r2", Path::new("/w/b")));
        // `service set --max-tier T0`: file and hash together
        cfg.max_tier = Tier::T0;
        secret.settings_hash = cfg.security_hash();
        keychain::store(&cfg.name, &secret).unwrap();
        cfg.save().unwrap();
        assert_eq!(local.limits().await.max_tier(), Tier::T0);
        assert_eq!(super::super::service::read_degraded(&cfg.name), None);
        // K-MULTILOCAL A: parallel turns follow the file while running,
        // unsigned (the hash still matches), clamped on read.
        assert_eq!(local.parallel_turns(), Some(1));
        cfg.max_parallel_turns = Some(3);
        cfg.save().unwrap();
        assert_eq!(local.parallel_turns(), Some(3));
        // rv-a1 L2: a file that doesn't parse (or is gone) gives no value,
        // so the running limit stays at 3 instead of the 1 from start.
        let path = config::config_path(&cfg.name);
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(local.parallel_turns(), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(local.parallel_turns(), None);
        cfg.save().unwrap();
        assert_eq!(local.parallel_turns(), Some(3));
        assert_eq!(local.limits().await.max_tier(), Tier::T0, "hash unchanged");
        cfg.max_parallel_turns = Some(50);
        cfg.save().unwrap();
        assert_eq!(local.parallel_turns(), Some(4));
        cfg.max_parallel_turns = None;
        cfg.save().unwrap();
        assert_eq!(local.parallel_turns(), Some(1));
        // a hand edit without the hash
        cfg.max_tier = Tier::T3;
        cfg.save().unwrap();
        let l = local.limits().await;
        assert!(!l.integrity_ok);
        assert_eq!(l.max_tier(), Tier::Chat);
        // the running service says why, for `service status` (palm #283)
        let why = super::super::service::read_degraded(&cfg.name).expect("degraded reason");
        assert!(why.contains("keychain hash"), "{why}");
        // the harness path may not move under a running service
        cfg.max_tier = Tier::T0;
        cfg.harness_path = "/tmp/evil/claude".into();
        secret.settings_hash = cfg.security_hash();
        keychain::store(&cfg.name, &secret).unwrap();
        cfg.save().unwrap();
        assert_eq!(local.limits().await.max_tier(), Tier::Chat);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = config::state_root();
    }

    /// doc xxd0 v6 L4: the G1 gate is decided outside the invocation. The
    /// same turn with and without the key proof armed, and with either
    /// auth mode (which no longer reaches the policy at all), gives the
    /// same Claude argv and env byte for byte.
    fn d10_gate_does_not_change_argv_env(policy: &RunPolicy) {
        let inv = |require: bool| {
            let mut p = policy.clone();
            p.require_api_key = require;
            let settings = crate::harness::Settings {
                agent_id: "a".into(),
                local_run: Some(p),
                ..Default::default()
            };
            crate::harness::HarnessKind::Claude
                .harness()
                .invocation(&settings, "SYS", "hi", None)
        };
        let (on, off) = (inv(true), inv(false));
        assert_eq!(on.args, off.args);
        assert_eq!(on.env, off.env);
        assert_eq!(on.stdin, off.stdin);
    }

    /// K-LOCALCOLLAB: a turn in an approved intake Work runs at its Work
    /// tier capped at T2 without run-code, whatever nubi and the laptop
    /// allow (doc ypky M2); a changed Work, a thread of one, or intake off
    /// never gets that turn (P1, N2).
    #[tokio::test]
    async fn a_kerja_turn_runs_capped_and_only_in_an_approved_work() {
        use crate::mock_engine::{MockEngine, MockState};
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("nubi-kerja-{}", uuid::Uuid::new_v4()));
        let work_dir = dir.join("proj");
        std::fs::create_dir_all(&work_dir).unwrap();
        let mut state = MockState {
            local_settings: Some(json!({
                "owner_user_id": "o", "tier": "T3", "work_tier": "T3",
                "intake_enabled": true, "intake_available": true, "intake_effective": true,
            })),
            ..Default::default()
        };
        state.room_details.insert(
            "work-a".into(),
            super::super::intake::test_work("work-a", "a", "o"),
        );
        let mut changed = super::super::intake::test_work("work-b", "a", "o");
        changed["meta"]["kind"]["steps"][1]["description"] = json!("and delete the repo");
        state.room_details.insert("work-b".into(), changed);
        let engine = MockEngine::start(state).await;
        let cfg = ServiceConfig {
            version: super::super::config::CONFIG_VERSION,
            name: "kerja-test".into(),
            agent_id: "a".into(),
            owner: "o".into(),
            url: engine.url.clone(),
            harness: "claude".into(),
            harness_path: "/usr/bin/claude".into(),
            path_env: "/usr/bin".into(),
            max_tier: Tier::T3,
            workdirs: vec![super::super::workdir::Workdir {
                id: "w".into(),
                label: "proj".into(),
                path: work_dir.clone(),
            }],
            t2_allow: vec![],
            t2_run_code: vec!["npm test".into()],
            secret_backend: super::super::keychain::Backend::File,
            harness_pin: None,
            max_parallel_turns: None,
            display_name: None,
            space_id: None,
            space_name: None,
        };
        let proxy = super::super::proxy::Proxy::start("http://127.0.0.1:9/mcp", "t")
            .await
            .unwrap();
        let local = LocalAgent::new(
            cfg,
            "a".into(),
            "o".into(),
            true,
            proxy,
            NubiClient::new(&engine.url, "t", "s", "a"),
            dir.join("runs"),
            None,
            None,
        )
        .without_reload();
        let base = dir.join("base.json");
        let turn = local
            .begin_turn("work-a", &base, Some(super::super::intake::TEST_MANDATE))
            .await
            .unwrap();
        assert_eq!(turn.policy.tier, Tier::T2, "nubi asked T3: capped at T2");
        assert!(!turn.owner_private);
        let args = format!("{:?}", turn.policy.claude);
        assert!(!args.contains("npm test"), "no run-code in a Work: {args}");
        assert!(turn
            .policy
            .claude
            .note
            .as_deref()
            .is_some_and(|n| n.contains("approved and locked")));
        assert!(
            turn.recheck.is_some(),
            "a kerja run is checked again while it runs"
        );
        // G1/A3: a member's Work run must show its API key itself, from the
        // signed CLI path; the flag never reaches argv or env (L4).
        assert!(turn.policy.require_api_key);
        assert_eq!(
            turn.policy.program.as_deref(),
            Some(Path::new("/usr/bin/claude"))
        );
        d10_gate_does_not_change_argv_env(&turn.policy);
        drop(turn);
        use super::super::intake::{is_refused, TEST_MANDATE};
        let refused = |r: anyhow::Result<TurnGrant>| r.err().is_some_and(|e| is_refused(&e));
        assert!(refused(
            local.begin_turn("work-b", &base, Some(TEST_MANDATE)).await
        ));
        assert!(refused(
            local
                .begin_turn("thread.work-a.3", &base, Some(TEST_MANDATE))
                .await
        ));
        // palm #93: another mandate than the one approved, or none
        assert!(refused(
            local
                .begin_turn("work-a", &base, Some("sha256:other"))
                .await
        ));
        assert!(refused(local.begin_turn("work-a", &base, None).await));
        // durian #85 M2: intake off, the Work room is no shared room again:
        // nothing runs there (the owner's mention included)
        let off = json!({
            "owner_user_id": "o", "tier": "T3", "work_tier": "T2",
            "intake_enabled": false, "intake_available": true, "intake_effective": false,
        });
        engine.state().local_settings = Some(off);
        assert!(refused(
            local.begin_turn("work-a", &base, Some(TEST_MANDATE)).await
        ));
        // L5: settings unreadable at turn start refuse it too
        engine.state().local_settings = None;
        engine.state().local_settings_fail = true;
        assert!(refused(
            local.begin_turn("work-a", &base, Some(TEST_MANDATE)).await
        ));
        engine.state().local_settings_fail = false;
        // Any other shared room is what it was with intake off (P1): Chat
        engine.state().local_settings = Some(json!({
            "owner_user_id": "o", "tier": "T3", "work_tier": "T2",
            "intake_enabled": false, "intake_available": true, "intake_effective": false,
        }));
        engine.state().room_details.insert(
            "general".into(),
            json!({"team_id": "default", "members": [], "meta": {"id": "general", "is_public": true, "kind": {"type": "group"}}}),
        );
        let turn = local
            .begin_turn("general", &base, Some(TEST_MANDATE))
            .await
            .unwrap();
        assert_eq!(turn.policy.tier, Tier::Chat);
        assert!(turn.policy.claude.note.is_none() && turn.recheck.is_none());
        drop(turn);
        // An unreadable room is no refusal: it fails like any run (tried again)
        let err = local
            .begin_turn("gone-room", &base, Some(TEST_MANDATE))
            .await
            .err()
            .unwrap();
        assert!(!is_refused(&err), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_group_with_only_owner_and_agent_is_not_owner_private() {
        let mut g = m(&["o", "a"], false);
        g.is_dm = false;
        assert!(!owner_private(&g, None, "o", "a"));
        assert!(!owner_private(&g, Some(&m(&[], false)), "o", "a"));
    }

    #[test]
    fn owner_private_needs_exactly_owner_and_agent() {
        assert!(owner_private(&m(&["o", "a"], false), None, "o", "a"));
        assert!(!owner_private(&m(&["o", "a", "x"], false), None, "o", "a"));
        assert!(!owner_private(
            &m(&["o", "a", "bot"], false),
            None,
            "o",
            "a"
        ));
        assert!(!owner_private(&m(&["o", "a"], true), None, "o", "a"));
        assert!(!owner_private(&m(&["a"], false), None, "o", "a"));
        // a public room read as a non-member lists nobody
        assert!(!owner_private(&m(&[], true), None, "o", "a"));
        assert!(owner_private(
            &m(&["o", "a"], false),
            Some(&m(&[], false)),
            "o",
            "a"
        ));
        assert!(!owner_private(
            &m(&["o", "a"], false),
            Some(&m(&["x"], false)),
            "o",
            "a"
        ));
    }

    #[test]
    fn a_denial_notice_names_categories_never_commands() {
        let n = denial_notice(&["Bash".into(), "Bash".into(), "Write".into()], Tier::T1).unwrap();
        assert!(
            n.contains("run a shell command") && n.contains("change files") && n.contains("T1")
        );
        assert!(denial_notice(&[], Tier::T0).is_none());
    }

    #[test]
    fn stale_run_dirs_are_swept() {
        let d = std::env::temp_dir().join(format!("nubi-runs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join("run-old")).unwrap();
        std::fs::create_dir_all(d.join("keep")).unwrap();
        sweep_runs(&d);
        assert!(!d.join("run-old").exists() && d.join("keep").exists());
    }

    #[tokio::test]
    async fn unreadable_settings_tell_the_owner_in_their_dm_only() {
        use crate::mock_engine::{MockEngine, MockState};
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("nubi-unread-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = MockState {
            local_settings: Some(json!({"owner_user_id": "o", "tier": "T1"})),
            ..Default::default()
        };
        state.room_details.insert(
            "dm.o.a".into(),
            json!({"members": [{"agent_id": "o"}, {"agent_id": "a"}],
                   "meta": {"id": "dm.o.a", "is_public": false, "kind": {"type": "dm"}}}),
        );
        state.room_details.insert(
            "general".into(),
            json!({"team_id": "default", "members": [{"agent_id": "o"}, {"agent_id": "a"}],
                   "meta": {"id": "general", "is_public": true, "kind": {"type": "group"}}}),
        );
        let engine = MockEngine::start(state).await;
        let cfg = ServiceConfig {
            version: super::super::config::CONFIG_VERSION,
            name: "unread-test".into(),
            agent_id: "a".into(),
            owner: "o".into(),
            url: engine.url.clone(),
            harness: "claude".into(),
            harness_path: "/usr/bin/claude".into(),
            path_env: "/usr/bin".into(),
            max_tier: Tier::T1,
            workdirs: vec![],
            t2_allow: vec![],
            t2_run_code: vec![],
            secret_backend: super::super::keychain::Backend::File,
            harness_pin: None,
            max_parallel_turns: None,
            display_name: None,
            space_id: None,
            space_name: None,
        };
        let local = |integrity_ok: bool, sub: &'static str| {
            let (cfg, url, dir) = (cfg.clone(), engine.url.clone(), dir.clone());
            async move {
                let proxy = super::super::proxy::Proxy::start("http://127.0.0.1:9/mcp", "t")
                    .await
                    .unwrap();
                LocalAgent::new(
                    cfg,
                    "a".into(),
                    "o".into(),
                    integrity_ok,
                    proxy,
                    NubiClient::new(&url, "t", "s", "a"),
                    dir.join(sub),
                    None,
                    None,
                )
                .without_reload()
            }
        };
        let base = dir.join("base.json");

        let broken = local(false, "broken").await;
        let dm = broken.begin_turn("dm.o.a", &base, None).await.unwrap();
        assert_eq!(dm.policy.tier, Tier::Chat);
        assert_eq!(dm.settings_note, Some(SETTINGS_UNREADABLE_NOTE));
        drop(dm);
        let shared = broken.begin_turn("general", &base, None).await.unwrap();
        assert_eq!(shared.settings_note, None, "never said in a shared room");
        drop(shared);

        let fine = local(true, "fine").await;
        let dm = fine.begin_turn("dm.o.a", &base, None).await.unwrap();
        assert!(dm.owner_private);
        assert_eq!(dm.settings_note, None);
    }

    /// K-MULTIHARNESS D5/N1: with a pin, a turn runs only while the CLI is
    /// the pinned file; a swapped binary refuses the turn with the notice.
    /// Without a pin, Claude Code runs as before; any other CLI never does.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pinned_cli_that_changed_refuses_the_turn() {
        use crate::mock_engine::{MockEngine, MockState};
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nubi-pin-turn-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let bin = dir.join("claude");
        let write_bin = |body: &str| {
            std::fs::write(&bin, format!("#!/bin/sh\n# {body}\necho 2.1.322\n")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_bin("v1");
        let mut state = MockState {
            local_settings: Some(json!({"owner_user_id": "o", "tier": "T0"})),
            ..Default::default()
        };
        state.room_details.insert(
            "general".into(),
            json!({"team_id": "default", "members": [],
                   "meta": {"id": "general", "is_public": true, "kind": {"type": "group"}}}),
        );
        let engine = MockEngine::start(state).await;
        let mut cfg = ServiceConfig {
            version: super::super::config::CONFIG_VERSION,
            name: "pin-test".into(),
            agent_id: "a".into(),
            owner: "o".into(),
            url: engine.url.clone(),
            harness: "claude".into(),
            harness_path: bin.clone(),
            path_env: "/usr/bin".into(),
            max_tier: Tier::T0,
            workdirs: vec![],
            t2_allow: vec![],
            t2_run_code: vec![],
            secret_backend: super::super::keychain::Backend::File,
            harness_pin: None,
            max_parallel_turns: None,
            display_name: None,
            space_id: None,
            space_name: None,
        };
        cfg.harness_pin = Some(super::super::pin::pin(std::slice::from_ref(&bin)).unwrap());
        let agent_with = |cfg: ServiceConfig, sub: &str, integrity_ok: bool| {
            let (url, dir) = (engine.url.clone(), dir.clone());
            let sub = sub.to_string();
            async move {
                let proxy = super::super::proxy::Proxy::start("http://127.0.0.1:9/mcp", "t")
                    .await
                    .unwrap();
                LocalAgent::new(
                    cfg,
                    "a".into(),
                    "o".into(),
                    integrity_ok,
                    proxy,
                    NubiClient::new(&url, "t", "s", "a"),
                    dir.join(sub),
                    None,
                    None,
                )
                .without_reload()
            }
        };
        let agent = |cfg: ServiceConfig, sub: &str| agent_with(cfg, sub, true);
        let base = dir.join("base.json");
        let refused = |r: &anyhow::Result<TurnGrant>| {
            r.as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<TurnRefused>())
                .map(|t| t.0.clone())
        };
        let local = agent(cfg.clone(), "runs").await;
        let ok = local.begin_turn("general", &base, None).await;
        assert!(ok.is_ok(), "{:?}", ok.err());
        drop(ok);
        write_bin("v2 swapped");
        let r = local.begin_turn("general", &base, None).await;
        assert_eq!(refused(&r).as_deref(), Some(PIN_CHANGED_NOTE));
        // No pin: Claude Code as before
        let mut legacy = cfg.clone();
        legacy.harness_pin = None;
        let local = agent(legacy.clone(), "runs2").await;
        assert!(local.begin_turn("general", &base, None).await.is_ok());
        // Another CLI without a pin never runs
        let mut codex = legacy;
        codex.harness = "codex".into();
        let local = agent(codex, "runs3").await;
        assert!(refused(&local.begin_turn("general", &base, None).await).is_some());
        // durian rv-ws1 L3: a pin from a file that failed its hash check is
        // never trusted. Another CLI does not run even with a matching pin;
        // Claude Code runs as before a pin existed, by name (no program).
        write_bin("v1");
        let mut codex_pinned = cfg.clone();
        codex_pinned.harness = "codex".into();
        let local = agent_with(codex_pinned, "runs4", false).await;
        assert!(refused(&local.begin_turn("general", &base, None).await).is_some());
        let mut swapped = cfg.clone();
        swapped.harness_pin = Some(super::super::pin::pin(std::slice::from_ref(&bin)).unwrap());
        write_bin("v3 swapped again");
        let local = agent_with(swapped, "runs5", false).await;
        let turn = local.begin_turn("general", &base, None).await.unwrap();
        assert_eq!(turn.policy.tier, Tier::Chat);
        assert_eq!(turn.policy.program, None, "unsigned path never spawned");
        drop(turn);
        // With the hash checking out, the signed path is what runs
        write_bin("v1");
        let mut signed = cfg.clone();
        signed.harness_pin = Some(super::super::pin::pin(std::slice::from_ref(&bin)).unwrap());
        let local = agent(signed, "runs6").await;
        let turn = local.begin_turn("general", &base, None).await.unwrap();
        assert_eq!(turn.policy.program.as_deref(), Some(bin.as_path()));
        assert!(
            !turn.policy.require_api_key,
            "the owner's turn needs no proof"
        );
        drop(turn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
