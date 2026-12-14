//! The PA's memory of what it nudged its person about (plan K-PA §7.5).
//!
//! One JSON file in the workspace, written whole and atomically. It is a
//! cache of what the DM already says: when it is lost, [`Ledger::rebuild`]
//! reads it back from the nudges' `metadata.nudge` and the person's control
//! replies.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::control::Control;

/// Items closed (done, stopped, parked) longer ago than this are dropped,
/// as are asks still waiting to be judged after this long, and a rebuild
/// reads this far back.
pub const KEEP_MS: u64 = 14 * 24 * 3600 * 1000;
/// At most this many items; the oldest closed ones go first.
pub const MAX_ITEMS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Urgent,
    Normal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Seen (an ask in the DM) but not judged by a tick yet.
    Pending,
    Active,
    Snoozed,
    Done,
    Stopped,
    /// Nudged as often as it may be: said once more in a Monday digest,
    /// then left alone.
    Parked,
}

impl Status {
    /// Closed for good: its number answers "not active".
    pub fn is_closed(self) -> bool {
        matches!(self, Status::Done | Status::Stopped | Status::Parked)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    /// Stable short number, given when the item is first sent and kept for
    /// good (§7.5 [F6]). None until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u64>,
    /// Built by code from where the item came from, never by the model.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Level>,
    /// Times it was nudged (alone or in a digest).
    #[serde(default)]
    pub count: u32,
    /// When it was first seen.
    pub first_at: u64,
    /// When it was last nudged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_at: Option<u64>,
    /// When a tick should look at it again.
    #[serde(default)]
    pub next_at: u64,
    pub status: Status,
    /// Snoozed until.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// When it was closed (done, stopped, parked), for pruning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<u64>,
    /// What the person said, cut short: what the tick shows the model.
    #[serde(default)]
    pub source: String,
    /// The model's one line about it, for nudges and digests.
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub reason: String,
    /// Judged normal and waiting for the next daily digest.
    #[serde(default)]
    pub in_digest: bool,
    /// A parked item was said once in a Monday digest.
    #[serde(default)]
    pub parked_said: bool,
}

impl Item {
    pub fn new(key: String, source: String, at: u64) -> Self {
        Item {
            n: None,
            key,
            level: None,
            count: 0,
            first_at: at,
            last_at: None,
            next_at: at,
            status: Status::Pending,
            until: None,
            closed_at: None,
            source,
            text: String::new(),
            reason: String::new(),
            in_digest: false,
            parked_said: false,
        }
    }

    pub fn close(&mut self, status: Status, now: u64) {
        self.status = status;
        self.closed_at = Some(now);
        self.in_digest = false;
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Ledger {
    /// Whose ledger this is. Another person (unassign, reassign) starts a
    /// new one.
    pub principal: String,
    #[serde(default = "one")]
    pub next_n: u64,
    #[serde(default)]
    pub stop_all: bool,
    /// Urgent nudges sent on `urgent_on` (the person's local date).
    #[serde(default)]
    pub urgent_today: u32,
    #[serde(default)]
    pub urgent_on: String,
    /// Tick turns (LLM calls) run on `turns_on`.
    #[serde(default)]
    pub turns_today: u32,
    #[serde(default)]
    pub turns_on: String,
    #[serde(default)]
    pub last_digest_on: String,
    /// The night (its evening's date) the one quiet-hours nudge went out.
    #[serde(default)]
    pub quiet_used_on: String,
    /// Read positions per room, for catch-up after a restart (F2-5).
    #[serde(default)]
    pub cursors: BTreeMap<String, u64>,
    #[serde(default)]
    pub items: Vec<Item>,
}

fn one() -> u64 {
    1
}

/// `metadata.nudge` on every nudge and digest: enough to rebuild the
/// ledger from the DM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NudgeMeta {
    pub v: u32,
    pub items: Vec<NudgeMetaItem>,
    /// Keys of parked items said in this (Monday) digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NudgeMetaItem {
    pub n: u64,
    pub key: String,
    pub level: Level,
    pub count: u32,
}

/// One DM message, as a rebuild reads it.
pub struct DmMessage<'a> {
    pub sender: &'a str,
    pub at: u64,
    pub text: &'a str,
    pub metadata: Option<&'a serde_json::Value>,
}

impl Ledger {
    pub fn new(principal: &str) -> Self {
        Ledger {
            principal: principal.to_string(),
            next_n: 1,
            ..Default::default()
        }
    }

    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        match serde_json::from_str(&raw) {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!(
                    "[nubi-agent] PA ledger {:?} unreadable ({e}); rebuilding",
                    path
                );
                None
            }
        }
    }

    /// Written whole: a temp file renamed over the old one.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::harness::write_private(path, &serde_json::to_string(self)?)
    }

    pub fn by_key(&self, key: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.key == key)
    }

    pub fn by_key_mut(&mut self, key: &str) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.key == key)
    }

    pub fn by_n_mut(&mut self, n: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|i| i.n == Some(n))
    }

    /// The item's number, given now if it has none yet. Never reused.
    pub fn number(&mut self, key: &str) -> Option<u64> {
        let next = self.next_n;
        let item = self.by_key_mut(key)?;
        if item.n.is_none() {
            item.n = Some(next);
            self.next_n = next + 1;
        }
        self.by_key(key)?.n
    }

    /// Remember an ask, once.
    pub fn add_pending(&mut self, key: String, source: String, at: u64) -> bool {
        if self.by_key(&key).is_some() {
            return false;
        }
        self.items.push(Item::new(key, source, at));
        true
    }

    /// Apply a person's control reply. Returns the line to answer with.
    pub fn apply(&mut self, control: &Control, now: u64) -> String {
        match *control {
            Control::StopAll => {
                self.stop_all = true;
                "Stopped: no more nudges until you say `resume`.".into()
            }
            Control::Resume => {
                self.stop_all = false;
                "Resumed nudges.".into()
            }
            Control::Done(n) | Control::Stop(n) | Control::Snooze(n, _) => {
                let Some(item) = self.by_n_mut(n).filter(|i| !i.status.is_closed()) else {
                    return format!("#{n} is not active.");
                };
                match *control {
                    Control::Done(_) => {
                        item.close(Status::Done, now);
                        format!("#{n} done.")
                    }
                    Control::Stop(_) => {
                        item.close(Status::Stopped, now);
                        format!("#{n} stopped: no more nudges about it.")
                    }
                    Control::Snooze(_, ms) => {
                        item.status = Status::Snoozed;
                        item.until = Some(now + ms);
                        item.next_at = now + ms;
                        item.in_digest = false;
                        format!("#{n} snoozed.")
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Drop what is not worth keeping: closed items and unjudged asks older
    /// than [`KEEP_MS`], then past [`MAX_ITEMS`] the oldest closed ones,
    /// then the oldest other non-active ones.
    pub fn prune(&mut self, now: u64) {
        self.items.retain(|i| {
            let old = |t: u64| now.saturating_sub(t) > KEEP_MS;
            !(i.status.is_closed() && i.closed_at.is_some_and(old)
                || i.status == Status::Pending && old(i.first_at))
        });
        if self.items.len() <= MAX_ITEMS {
            return;
        }
        let mut idle: Vec<(bool, u64, String)> = self
            .items
            .iter()
            .filter(|i| i.status != Status::Active)
            .map(|i| {
                (
                    !i.status.is_closed(),
                    i.closed_at.unwrap_or(i.first_at),
                    i.key.clone(),
                )
            })
            .collect();
        idle.sort();
        let excess = self.items.len() - MAX_ITEMS;
        let drop: std::collections::HashSet<String> =
            idle.into_iter().take(excess).map(|(_, _, k)| k).collect();
        self.items.retain(|i| !drop.contains(&i.key));
    }

    /// Build the ledger again from the DM, oldest message first (§7.5
    /// [F1]): the nudges' `metadata.nudge` give the items, numbers and
    /// counts; the person's control replies after them set their status, so
    /// an item stopped before the file was lost stays stopped. The day's
    /// limits (urgent nudges, the quiet-hours nudge, the digest, parked
    /// mentions) come back from when the nudges went out, in `clock`'s
    /// time zone.
    pub fn rebuild(
        principal: &str,
        me: &str,
        messages: &[DmMessage<'_>],
        clock: &super::gate::Clock,
    ) -> Self {
        let now = clock.now;
        let today = clock.today();
        let mut ledger = Ledger::new(principal);
        for m in messages {
            if now.saturating_sub(m.at) > KEEP_MS {
                continue;
            }
            if m.sender == me {
                let Some(meta) = m
                    .metadata
                    .and_then(|v| v.get("nudge"))
                    .and_then(|v| serde_json::from_value::<NudgeMeta>(v.clone()).ok())
                else {
                    continue;
                };
                for it in &meta.items {
                    ledger.next_n = ledger.next_n.max(it.n + 1);
                    let item = match ledger.by_key_mut(&it.key) {
                        Some(item) => item,
                        None => {
                            ledger
                                .items
                                .push(Item::new(it.key.clone(), String::new(), m.at));
                            ledger.items.last_mut().unwrap()
                        }
                    };
                    item.n = Some(it.n);
                    item.level = Some(it.level);
                    item.count = item.count.max(it.count);
                    item.last_at = Some(m.at);
                    if !item.status.is_closed() && item.status != Status::Snoozed {
                        item.status = Status::Active;
                    }
                    item.next_at = m.at + super::gate::gap_ms(it.level);
                }
                for key in &meta.parked {
                    if let Some(item) = ledger.by_key_mut(key) {
                        item.close(Status::Parked, m.at);
                        item.parked_said = true;
                    }
                }
                let then = super::gate::Clock {
                    now: m.at,
                    tz: clock.tz,
                };
                let urgent = meta
                    .items
                    .iter()
                    .filter(|i| i.level == Level::Urgent)
                    .count() as u32;
                if urgent > 0 {
                    if then.today() == today {
                        ledger.urgent_on = today.clone();
                        ledger.urgent_today += urgent;
                    }
                    if then.is_quiet() {
                        ledger.quiet_used_on = then.night();
                    }
                }
                if meta.items.iter().any(|i| i.level == Level::Normal) || !meta.parked.is_empty() {
                    ledger.last_digest_on = then.today();
                }
            } else if m.sender == principal {
                if let Some(c) = super::control::parse(m.text) {
                    ledger.apply(&c, m.at);
                }
            }
        }
        ledger
    }
}
