//! Per turn of a local agent: which tier it runs at, in which folder, and
//! the nonce-only MCP config the harness gets.

use std::path::{Path, PathBuf};

use crate::agent::{family_of, is_room_id};
use crate::nubi::{NubiClient, RoomMembers};

use super::config::ServiceConfig;
use super::proxy::{Grant, GrantGuard, Proxy};
use super::tier::{self, ClaudeTierArgs, Tier};

/// What a harness run of a local agent gets (see
/// [`crate::harness::Settings::local_run`]).
#[derive(Clone, Debug)]
pub struct RunPolicy {
    pub tier: Tier,
    pub claude: ClaudeTierArgs,
    /// The run's own MCP config: proxy URL + nonce, never the token.
    pub mcp_config: PathBuf,
    /// cwd: a folder from the laptop's allowlist.
    pub workdir: PathBuf,
    /// Also readable (and at T1+ writable): the attachments folder.
    pub add_dirs: Vec<PathBuf>,
    /// The agent's skills as a Claude Code plugin, outside the work folder.
    pub plugin_dir: Option<PathBuf>,
}

/// One turn's policy and the things that must die with the turn.
pub struct TurnGrant {
    pub policy: RunPolicy,
    pub owner_private: bool,
    _grant: GrantGuard,
    dir: PathBuf,
}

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
    pub cfg: ServiceConfig,
    pub agent_id: String,
    pub owner: String,
    /// The settings hash in the keychain matched service.json. When it did
    /// not, the ceiling is Chat.
    pub integrity_ok: bool,
    pub proxy: Proxy,
    nubi: NubiClient,
    runs_dir: PathBuf,
    plugin_dir: Option<PathBuf>,
    attachments_dir: Option<PathBuf>,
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
        Self {
            cfg,
            agent_id,
            owner,
            integrity_ok,
            proxy,
            nubi,
            runs_dir,
            plugin_dir,
            attachments_dir,
        }
    }

    pub fn max_tier(&self) -> Tier {
        if self.integrity_ok {
            self.cfg.max_tier
        } else {
            Tier::Chat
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

    /// Work out the turn's tier and write its nonce config.
    /// `base_config` is the harness's shared MCP config (proxy URL, no token).
    pub async fn begin_turn(&self, room: &str, base_config: &Path) -> anyhow::Result<TurnGrant> {
        let remote = match self.nubi.local_settings().await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[nubi-agent] local settings unreadable ({e}); using T0");
                None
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
        let mut max = self.max_tier();
        if let Some(o) = remote.as_ref().and_then(|r| r.owner_user_id.as_deref()) {
            if o != self.owner {
                eprintln!(
                    "[nubi-agent] nubi names another owner than this laptop: running at Chat"
                );
                max = Tier::Chat;
            }
        }
        let owner_private = max > Tier::Chat && self.is_owner_private(room).await;
        let mut tier = tier::effective(remote_tier, max, owner_private);
        if let Some(rt) = remote_tier {
            if rt > tier && owner_private {
                eprintln!(
                    "[nubi-agent] nubi asked for {rt}, the laptop allows {max}: running at {tier}"
                );
            }
        }

        let dir = self
            .runs_dir
            .join(format!("run-{}", &super::proxy::new_nonce()[..16]));
        create_private_dir(&dir)?;

        let home = dirs::home_dir().unwrap_or_default();
        let wd = super::workdir::pick(
            &self.cfg.workdirs,
            remote.as_ref().and_then(|r| r.workdir_id.as_deref()),
        );
        let workdir = match wd.map(|w| {
            super::workdir::validate(
                &w.path,
                &home,
                &[self.runs_dir.clone(), super::config::state_root()],
            )
        }) {
            Some(Ok(p)) => p,
            other => {
                if let Some(Err(e)) = other {
                    eprintln!("[nubi-agent] work folder refused ({e}); running at Chat");
                }
                tier = Tier::Chat;
                let empty = dir.join("empty");
                std::fs::create_dir_all(&empty)?;
                empty
            }
        };

        let grant = self.proxy.grant(Grant {
            trigger_room: room.to_string(),
            restricted: !owner_private,
        });
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(base_config)?)?;
        let servers = config["mcpServers"]
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("no MCP servers in the base config"))?;
        // Only nubi, through the proxy: no other server in a local run.
        servers.retain(|k, _| k == "nubi");
        let nubi = servers
            .get_mut("nubi")
            .ok_or_else(|| anyhow::anyhow!("no nubi MCP server in the base config"))?;
        nubi["url"] = self.proxy.url().into();
        nubi["headers"]["Authorization"] = format!("Bearer {}", grant.nonce).into();
        let mcp_config = dir.join("mcp.json");
        crate::harness::write_private(&mcp_config, &serde_json::to_string_pretty(&config)?)?;

        eprintln!(
            "[nubi-agent] {room}: tier {tier} (owner-private: {owner_private}, ceiling {max})"
        );
        Ok(TurnGrant {
            policy: RunPolicy {
                tier,
                claude: tier::claude_args(tier, &self.cfg.t2_allow),
                mcp_config,
                workdir,
                add_dirs: self.attachments_dir.iter().cloned().collect(),
                plugin_dir: self.plugin_dir.clone(),
            },
            owner_private,
            _grant: grant,
            dir,
        })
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

/// Remove the `run-*` folders a killed process left behind.
pub fn sweep_runs(runs_dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(runs_dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("run-") {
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
}
