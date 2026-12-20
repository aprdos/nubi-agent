//! Nudges from a personal assistant to its person (plan K-PA §7).
//!
//! The model judges how urgent an open item is; code decides whether and
//! when a nudge goes out, and code sends it. The model never calls a tool
//! for a nudge, so the limits hold in every harness.
//!
//! - [`ledger`]: what was nudged, in a local file, rebuilt from the DM.
//! - [`control`]: the person's `done 3` / `snooze 3 2d` / `stop 3` /
//!   `stop all` / `resume`.
//! - [`gate`]: the limits (per item, per day, quiet hours, digest).
//! - [`tick`]: one tick end to end.
//!
//! What starts a tick (§7.1 [G1]): on a managed agent the clock lives in
//! nubi-managed, which starts a short run with `NUBI_PA_TICK_ONCE=1` only when
//! something is due; that run ticks once and exits. A self-hosted agent that
//! runs all day can tick on its own timer with `NUBI_PA_LOCAL_TICK=1`. Either
//! way the agent reports when the next item falls due (`/_run/pa-due`, §7.5a)
//! after every change to the ledger.

pub mod control;
pub mod gate;
pub mod ledger;
pub mod tick;

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono_tz::Tz;

/// Time zone for a person whose card has none, or an invalid one.
pub const DEFAULT_TZ_ENV: &str = "NUBI_PA_DEFAULT_TZ";
const DEFAULT_TZ: Tz = chrono_tz::Asia::Jakarta;
/// Run one tick and exit, without listening on the stream (§7.1 [G2]).
pub const TICK_ONCE_ENV: &str = "NUBI_PA_TICK_ONCE";
/// Tick on a local timer, for agents that run all day (off by default).
pub const LOCAL_TICK_ENV: &str = "NUBI_PA_LOCAL_TICK";
/// How often the local timer ticks.
pub const TICK_ENV: &str = "NUBI_PA_TICK";
const DEFAULT_TICK: Duration = Duration::from_secs(60 * 60);
const MIN_TICK: Duration = Duration::from_secs(15 * 60);
/// Added to each tick at random, so PAs started together don't tick together.
pub const MAX_JITTER: Duration = Duration::from_secs(5 * 60);

/// The pair's settings on the bot's card (`assistant_of`), read with the
/// principal but kept apart from it: changing them never re-prepares the
/// harness (§3b [F5]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaSettings {
    pub nudge: bool,
    /// The person's IANA time zone, from their card.
    pub timezone: Option<String>,
}

impl Default for PaSettings {
    fn default() -> Self {
        PaSettings {
            nudge: true,
            timezone: None,
        }
    }
}

/// The person's time zone: their card's, else `NUBI_PA_DEFAULT_TZ`, else
/// Asia/Jakarta.
pub fn time_zone(card: Option<&str>) -> Tz {
    card.and_then(|s| s.parse::<Tz>().ok())
        .or_else(|| {
            std::env::var(DEFAULT_TZ_ENV)
                .ok()
                .and_then(|s| s.parse::<Tz>().ok())
        })
        .unwrap_or(DEFAULT_TZ)
}

/// `NUBI_PA_TICK`: `90m`, `2h` or seconds; never under 15 minutes.
pub fn tick_every() -> Duration {
    parse_tick(std::env::var(TICK_ENV).ok().as_deref())
}

fn parse_tick(raw: Option<&str>) -> Duration {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_TICK;
    };
    let (num, unit) = match raw.char_indices().last() {
        Some((i, 'm')) => (&raw[..i], 60),
        Some((i, 'h')) => (&raw[..i], 3600),
        Some((i, 's')) => (&raw[..i], 1),
        _ => (raw, 1),
    };
    match num.parse::<u64>() {
        Ok(n) => Duration::from_secs(n.saturating_mul(unit)).max(MIN_TICK),
        Err(_) => {
            eprintln!("[nubi-agent] Ignoring {TICK_ENV}={raw:?}: not a duration");
            DEFAULT_TICK
        }
    }
}

/// Whether a yes/no environment variable is on (`1`, `true`, `yes`).
pub fn env_flag(name: &str) -> bool {
    flag(std::env::var(name).ok().as_deref())
}

fn flag(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Where the launcher takes the next due time: beside its heartbeat
/// (`…/_run/heartbeat` → `…/_run/pa-due`). None without a heartbeat URL,
/// or one of another shape.
pub fn due_url(heartbeat_url: &str) -> Option<String> {
    heartbeat_url
        .strip_suffix("/_run/heartbeat")
        .map(|base| format!("{base}/_run/pa-due"))
}

/// The DM between this agent and its person.
pub fn dm_room(a: &str, b: &str) -> String {
    let (min, max) = if a <= b { (a, b) } else { (b, a) };
    format!("dm.{min}.{max}")
}

/// Key of an ask the person left in the DM (§7.2).
pub fn ask_key(room: &str, index: u64) -> String {
    format!("ask:{room}:{index}")
}

/// Where the ledger lives in the workspace.
pub fn ledger_path(workspace: &Path) -> PathBuf {
    workspace.join(".nubi").join("pa-ledger.json")
}

#[cfg(test)]
mod tests;
