//! `service.json`: what `nubi-agent service run` needs that is not secret.
//! The fields that decide what the agent may do are covered by a hash kept
//! in the keychain item (X4), so editing the file by hand drops the agent
//! to the Chat floor instead of widening it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::keychain::Backend;
use super::tier::Tier;
use super::workdir::Workdir;

pub const CONFIG_VERSION: u32 = 1;

/// Agent names become file names, launchd labels and unit names.
pub fn is_valid_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && !name.starts_with('-')
}

/// Root for nubi's local state (service.json, last-alive, fallback secret).
/// `NUBI_AGENT_SERVICE_DIR` overrides it in debug builds (tests only).
pub fn state_root() -> PathBuf {
    if let Some(d) = test_dir() {
        return d;
    }
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("nubi")
}

fn test_dir() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os("NUBI_AGENT_SERVICE_DIR").map(PathBuf::from)
    } else {
        None
    }
}

/// Per-run files (the nonce config) and the harness's TMPDIR in service
/// mode: under the 0700 state root, never shared `/tmp` (durian M3).
pub fn runtime_dir(name: &str) -> PathBuf {
    agent_dir(name).join("run")
}

/// Held for as long as `service run` lives (durian M5).
pub fn lock_path(name: &str) -> PathBuf {
    agent_dir(name).join("run.lock")
}

pub fn agent_dir(name: &str) -> PathBuf {
    state_root().join("agents").join(name)
}

pub fn config_path(name: &str) -> PathBuf {
    agent_dir(name).join("service.json")
}

pub fn last_alive_path(name: &str) -> PathBuf {
    agent_dir(name).join("last-alive")
}

/// Log folder (rotated by `service run`).
pub fn log_dir() -> PathBuf {
    if test_dir().is_some() {
        return state_root().join("logs");
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = dirs::home_dir() {
            return h.join("Library/Logs/Nubi");
        }
    }
    #[cfg(windows)]
    {
        if let Some(d) = dirs::data_local_dir() {
            return d.join("Nubi").join("logs");
        }
    }
    state_root().join("logs")
}

pub fn log_path(name: &str) -> PathBuf {
    log_dir().join(format!("agent-{name}.log"))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ServiceConfig {
    pub version: u32,
    pub name: String,
    /// Shown only; the agent connects with what the keychain item says.
    pub agent_id: String,
    pub owner: String,
    pub url: String,
    /// Which harness (v1: claude) and its absolute path, resolved through
    /// the login shell at install (H3).
    pub harness: String,
    pub harness_path: PathBuf,
    /// The login shell's PATH, given to the harness (an `npm` wrapper needs
    /// `node` on it). launchd/systemd start with almost none.
    pub path_env: String,
    /// The laptop's ceiling (X4). Default T0.
    pub max_tier: Tier,
    /// First = default (`~/nubi-agent/<name>`).
    pub workdirs: Vec<Workdir>,
    /// T2's exact shell commands (default: read-only git).
    pub t2_allow: Vec<String>,
    /// T2 commands that run code from the work folder (`npm test:*`): only
    /// what the owner opted into on this laptop, labelled as running code.
    #[serde(default)]
    pub t2_run_code: Vec<String>,
    pub secret_backend: Backend,
    /// K-MULTIHARNESS D5/N1: the files the harness actually runs, with
    /// their sha256, pinned at setup and checked before every turn. None on
    /// installs from before it (Claude only, which keeps its old hash);
    /// every other CLI must have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_pin: Option<Vec<super::pin::PinnedBin>>,
    /// K-MULTILOCAL A: turns that may run at once across rooms (1..=4,
    /// absent = 1). Not signed: it changes how many turns run together,
    /// not what any of them may do (D2). Clamped on every read, so a hand
    /// edit to 50 still runs 4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel_turns: Option<u8>,
    /// K-MULTILOCAL B3: labels only, set by `service install` so the
    /// desktop can list agents of every space on this Mac, and the OS
    /// prompt names the agent. Not signed: nothing decides a permission
    /// from them, and a process of the same user can change them (N5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_name: Option<String>,
}

/// Most turns a local agent runs at once (D2).
pub const MAX_PARALLEL_TURNS: u8 = 4;

/// K-MULTIHARNESS rollout flag: a CLI other than Claude Code is offered by
/// `detect` and started by `service run` only with `LOCAL_MULTI_HARNESS=1`
/// (or `true`) in nubi-agent's environment. Default off.
pub fn multi_harness_enabled() -> bool {
    std::env::var("LOCAL_MULTI_HARNESS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// `service.json` `harness` (`claude`, `codex`, ...) as a [`HarnessKind`].
pub fn harness_kind(name: &str) -> Option<crate::harness::HarnessKind> {
    <crate::harness::HarnessKind as clap::ValueEnum>::from_str(name, false).ok()
}

impl ServiceConfig {
    /// `max_parallel_turns`, absent = 1, clamped to 1..=4.
    pub fn parallel_turns(&self) -> usize {
        usize::from(
            self.max_parallel_turns
                .unwrap_or(1)
                .clamp(1, MAX_PARALLEL_TURNS),
        )
    }

    /// sha256 over the fields that decide what the agent may do.
    pub fn security_hash(&self) -> String {
        let v = serde_json::json!({
            "v": self.version,
            "name": self.name,
            "harness": self.harness,
            "harness_path": self.harness_path,
            "path_env": self.path_env,
            "max_tier": self.max_tier,
            "workdirs": self.workdirs,
            "t2_allow": self.t2_allow,
            "t2_run_code": self.t2_run_code,
            // Where the secret lives is signed too (round 3 M1): a file
            // that names another backend no longer matches.
            "secret_backend": self.secret_backend,
        });
        // Signed only when set, so an install from before the pin keeps
        // the very hash its keychain holds.
        let mut v = v;
        if let Some(pin) = &self.harness_pin {
            v["harness_pin"] = serde_json::json!(pin);
        }
        hex::encode(Sha256::digest(v.to_string().as_bytes()))
    }

    pub fn load(name: &str) -> anyhow::Result<Self> {
        Self::load_from(&config_path(name))
    }

    pub fn load_from(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        crate::harness::write_private(
            &config_path(&self.name),
            &serde_json::to_string_pretty(self)?,
        )
    }
}

/// When the agent was last up (Unix ms), written every minute by `service
/// run`; the next start answers cold rooms from there (M1).
pub fn read_last_alive(name: &str) -> Option<u64> {
    std::fs::read_to_string(last_alive_path(name))
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn write_last_alive(name: &str, ms: u64) {
    let path = last_alive_path(name);
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    let _ = std::fs::write(path, ms.to_string());
}

/// Cold-room catch-up start: from when the agent was last up, at most 24 h
/// back. Never older mentions everywhere (`answer_since_all_rooms` off).
pub fn catch_up_since(last_alive_ms: Option<u64>, now_ms: u64) -> u64 {
    let floor = now_ms.saturating_sub(24 * 3600 * 1000);
    last_alive_ms.map_or(floor, |l| l.max(floor)).min(now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// K-MULTILOCAL B3: the labels are not signed; an old service.json
    /// reads without them and writes none back.
    #[test]
    fn labels_do_not_change_the_hash() {
        let c = cfg();
        let base = c.security_hash();
        let mut l = c.clone();
        l.display_name = Some("Alice".into());
        l.space_id = Some("acme".into());
        l.space_name = Some("Acme".into());
        assert_eq!(l.security_hash(), base);
        let json = serde_json::to_value(&c).unwrap();
        for k in ["display_name", "space_id", "space_name"] {
            assert!(json.get(k).is_none(), "{k}");
        }
        let back: ServiceConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back, c);
    }

    fn cfg() -> ServiceConfig {
        ServiceConfig {
            version: CONFIG_VERSION,
            name: "laptop".into(),
            agent_id: "a".into(),
            owner: "user-o".into(),
            url: "https://api.nubi.chat".into(),
            harness: "claude".into(),
            harness_path: "/opt/homebrew/bin/claude".into(),
            path_env: "/usr/bin".into(),
            max_tier: Tier::T0,
            workdirs: vec![],
            t2_allow: vec![],
            t2_run_code: vec![],
            secret_backend: Backend::File,
            harness_pin: None,
            max_parallel_turns: None,
            display_name: None,
            space_id: None,
            space_name: None,
        }
    }

    /// The hash an install from before K-MULTIHARNESS stored: the same
    /// fields, the same JSON, no pin.
    fn legacy_hash(c: &ServiceConfig) -> String {
        let v = serde_json::json!({
            "v": c.version,
            "name": c.name,
            "harness": c.harness,
            "harness_path": c.harness_path,
            "path_env": c.path_env,
            "max_tier": c.max_tier,
            "workdirs": c.workdirs,
            "t2_allow": c.t2_allow,
            "t2_run_code": c.t2_run_code,
            "secret_backend": c.secret_backend,
        });
        hex::encode(Sha256::digest(v.to_string().as_bytes()))
    }

    #[test]
    fn no_pin_keeps_the_old_hash_and_a_pin_is_signed() {
        let c = cfg();
        assert_eq!(c.security_hash(), legacy_hash(&c));
        // An old service.json (no harness_pin key) reads and hashes the same
        let raw = serde_json::to_string(&c).unwrap();
        assert!(!raw.contains("harness_pin"));
        let back: ServiceConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.security_hash(), legacy_hash(&c));
        let mut p = cfg();
        p.harness_pin = Some(vec![crate::local::pin::PinnedBin {
            realpath: "/opt/claude/2.1.322".into(),
            sha256: "aa".into(),
        }]);
        let pinned = p.security_hash();
        assert_ne!(pinned, legacy_hash(&c));
        p.harness_pin.as_mut().unwrap()[0].sha256 = "bb".into();
        assert_ne!(p.security_hash(), pinned);
    }

    #[test]
    fn parallel_turns_is_optional_unsigned_and_clamped() {
        let c = cfg();
        // An old service.json: no key, reads as 1, writes no key back.
        let raw = serde_json::to_string(&c).unwrap();
        assert!(!raw.contains("max_parallel_turns"));
        let back: ServiceConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.max_parallel_turns, None);
        assert_eq!(back.parallel_turns(), 1);
        // Set, it round-trips and leaves the signed hash alone (D2).
        let mut p = cfg();
        p.max_parallel_turns = Some(3);
        assert_eq!(p.security_hash(), legacy_hash(&c));
        let back: ServiceConfig =
            serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.max_parallel_turns, Some(3));
        assert_eq!(back.parallel_turns(), 3);
        // A hand edit outside 1..=4 is clamped on read.
        for (raw, want) in [(0u8, 1usize), (1, 1), (4, 4), (9, 4), (255, 4)] {
            p.max_parallel_turns = Some(raw);
            assert_eq!(p.parallel_turns(), want, "{raw}");
        }
    }

    #[test]
    fn hash_changes_with_every_security_field() {
        let base = cfg().security_hash();
        let mut c = cfg();
        c.max_tier = Tier::T3;
        assert_ne!(c.security_hash(), base);
        let mut c = cfg();
        c.t2_allow.push("curl:*".into());
        assert_ne!(c.security_hash(), base);
        let mut c = cfg();
        c.t2_run_code.push("npm test:*".into());
        assert_ne!(c.security_hash(), base);
        let mut c = cfg();
        c.harness_path = "/tmp/evil".into();
        assert_ne!(c.security_hash(), base);
        let mut c = cfg();
        c.path_env = "/tmp/evil".into();
        assert_ne!(c.security_hash(), base);
        let mut c = cfg();
        c.secret_backend = Backend::Keychain;
        assert_ne!(c.security_hash(), base);
        let mut c = cfg();
        c.workdirs.push(Workdir {
            id: "x".into(),
            label: "x".into(),
            path: "/".into(),
        });
        assert_ne!(c.security_hash(), base);
    }

    #[test]
    fn catch_up_is_capped_at_a_day() {
        let now = 10 * 24 * 3600 * 1000;
        assert_eq!(catch_up_since(None, now), now - 24 * 3600 * 1000);
        assert_eq!(catch_up_since(Some(now - 1000), now), now - 1000);
        assert_eq!(catch_up_since(Some(1), now), now - 24 * 3600 * 1000);
        assert_eq!(catch_up_since(Some(now + 5), now), now);
    }

    #[test]
    fn names_are_file_safe() {
        assert!(is_valid_name("my-laptop_2"));
        assert!(!is_valid_name("../x"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("A"));
    }
}
