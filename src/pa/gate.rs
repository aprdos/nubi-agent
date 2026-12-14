//! What may be sent, and when (plan K-PA §7.3). The model judges how urgent
//! an item is; this code alone decides whether a nudge goes out, so the
//! limits hold whatever the model says and whichever harness runs it.

use chrono::{Datelike, Duration as ChronoDuration, NaiveTime, TimeZone, Timelike, Weekday};
use chrono_tz::Tz;

use super::ledger::{Item, Ledger, Level, NudgeMeta, NudgeMetaItem, Status};

/// Nudges per item, alone or in a digest.
pub const MAX_PER_ITEM: u32 = 2;
/// Urgent nudges per person per local day.
pub const MAX_URGENT_PER_DAY: u32 = 5;
/// Tick turns (LLM calls) per PA per local day.
pub const MAX_TURNS_PER_DAY: u32 = 8;
/// Quiet hours, local: from 21:00 to 08:00.
const QUIET_FROM: u32 = 21;
const QUIET_UNTIL: u32 = 8;
/// The digest goes out on the first tick from this hour, local.
const DIGEST_HOUR: u32 = 9;

const HOUR_MS: u64 = 3_600_000;

/// Least time between two nudges about one item.
pub fn gap_ms(level: Level) -> u64 {
    match level {
        Level::Urgent => 4 * HOUR_MS,
        Level::Normal => 48 * HOUR_MS,
    }
}

/// Now, in the person's time zone.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    pub now: u64,
    pub tz: Tz,
}

impl Clock {
    fn local(&self) -> chrono::DateTime<Tz> {
        self.tz
            .timestamp_millis_opt(self.now as i64)
            .single()
            .unwrap_or_else(|| self.tz.timestamp_millis_opt(0).unwrap())
    }

    pub fn today(&self) -> String {
        self.local().date_naive().to_string()
    }

    pub fn is_quiet(&self) -> bool {
        let h = self.local().hour();
        !(QUIET_UNTIL..QUIET_FROM).contains(&h)
    }

    /// The night now falls in, named by its evening's date.
    pub fn night(&self) -> String {
        let local = self.local();
        let date = if local.hour() < QUIET_UNTIL {
            local.date_naive() - ChronoDuration::days(1)
        } else {
            local.date_naive()
        };
        date.to_string()
    }

    /// When quiet hours end next (08:00 local), or the next morning when
    /// it is daytime now.
    pub fn next_morning(&self) -> u64 {
        let local = self.local();
        let mut date = local.date_naive();
        if local.hour() >= QUIET_UNTIL {
            date += ChronoDuration::days(1);
        }
        let at = date.and_time(NaiveTime::from_hms_opt(QUIET_UNTIL, 0, 0).unwrap());
        self.tz
            .from_local_datetime(&at)
            .earliest()
            .map(|t| t.timestamp_millis() as u64)
            .unwrap_or(self.now + 12 * HOUR_MS)
    }

    /// The next local `hour`:00 from now (now itself if it is that minute),
    /// on a Monday when `monday`, never today when `skip_today`.
    fn next_at_hour(&self, hour: u32, monday: bool, skip_today: bool) -> u64 {
        let local = self.local().naive_local();
        let time = NaiveTime::from_hms_opt(hour, 0, 0).unwrap();
        let mut date = local.date();
        if skip_today || local > date.and_time(time) {
            date += ChronoDuration::days(1);
        }
        while monday && date.weekday() != Weekday::Mon {
            date += ChronoDuration::days(1);
        }
        self.tz
            .from_local_datetime(&date.and_time(time))
            .earliest()
            .map(|t| t.timestamp_millis() as u64)
            .unwrap_or(self.now + 24 * HOUR_MS)
    }

    pub fn digest_time(&self) -> bool {
        !self.is_quiet() && self.local().hour() >= DIGEST_HOUR
    }

    fn is_monday(&self) -> bool {
        self.local().weekday() == Weekday::Mon
    }
}

/// Whether a tick may call the model about this item now. In quiet hours
/// only what may be urgent: new asks and items already judged urgent.
pub fn needs_judging(item: &Item, clock: &Clock) -> bool {
    let due = match item.status {
        Status::Pending => true,
        Status::Active => !item.in_digest && item.next_at <= clock.now,
        Status::Snoozed => item.until.is_none_or(|u| u <= clock.now),
        _ => false,
    };
    due && (!clock.is_quiet() || item.level != Some(Level::Normal))
}

/// When the next tick has something to do (§7.5a): the earliest of a new
/// ask, an item whose gap ran out, a snooze that ends, the next digest and
/// the Monday mention of parked items. None when nothing waits, or the
/// person said `stop all`. The launcher only starts a tick from then on.
pub fn due_at(ledger: &Ledger, clock: &Clock) -> Option<u64> {
    if ledger.stop_all {
        return None;
    }
    let today = clock.today();
    let digest_done_today = ledger.last_digest_on == today;
    let digest_due_now = !digest_done_today && clock.digest_time();
    let mut due: Option<u64> = None;
    let mut at = |t: u64| due = Some(due.map_or(t, |d| d.min(t)));
    for item in &ledger.items {
        let when = match item.status {
            Status::Pending => Some(clock.now),
            // Today's digest not sent yet and its hour has come: now
            Status::Active if item.in_digest && digest_due_now => Some(clock.now),
            Status::Active if item.in_digest => {
                Some(clock.next_at_hour(DIGEST_HOUR, false, digest_done_today))
            }
            Status::Active => Some(item.next_at),
            Status::Snoozed => Some(item.until.unwrap_or(clock.now)),
            Status::Parked if !item.parked_said && item.n.is_some() => {
                if digest_due_now && clock.is_monday() {
                    Some(clock.now)
                } else {
                    Some(clock.next_at_hour(
                        DIGEST_HOUR,
                        true,
                        digest_done_today && clock.is_monday(),
                    ))
                }
            }
            _ => None,
        };
        let Some(when) = when else { continue };
        // A normal item waits out quiet hours: no tick for it before morning
        let when = when.max(clock.now);
        let then = Clock {
            now: when,
            tz: clock.tz,
        };
        if item.level == Some(Level::Normal) && then.is_quiet() {
            at(then.next_morning());
        } else {
            at(when);
        }
    }
    due
}

/// Whether a tick may call the model at all today.
pub fn may_judge(ledger: &Ledger, clock: &Clock) -> bool {
    ledger.turns_on != clock.today() || ledger.turns_today < MAX_TURNS_PER_DAY
}

pub fn count_turn(ledger: &mut Ledger, clock: &Clock) {
    let today = clock.today();
    if ledger.turns_on != today {
        ledger.turns_on = today;
        ledger.turns_today = 0;
    }
    ledger.turns_today += 1;
}

/// The model's verdict on one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Urgent,
    Normal,
    /// Already handled.
    Done,
    /// Not something to follow up on at all.
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgment {
    pub key: String,
    pub verdict: Verdict,
    pub reason: String,
    pub text: String,
}

/// Apply the model's verdicts to the items it was shown (`shown`, by key).
/// Verdicts on keys it was not shown are dropped: keys come from code.
/// Returns the keys judged urgent and allowed another nudge, to send now.
pub fn apply_judgments(
    ledger: &mut Ledger,
    shown: &[String],
    judgments: &[Judgment],
    clock: &Clock,
) -> Vec<String> {
    let now = clock.now;
    let mut urgent = Vec::new();
    for key in shown {
        let judgment = judgments.iter().find(|j| &j.key == key);
        let Some(item) = ledger.by_key_mut(key) else {
            continue;
        };
        let Some(j) = judgment else {
            // Not answered: a new ask is let go, a known item is looked at
            // again after its usual gap.
            if item.status == Status::Pending {
                item.close(Status::Done, now);
            } else {
                item.next_at = now + gap_ms(item.level.unwrap_or(Level::Normal));
                if item.status == Status::Snoozed {
                    item.status = Status::Active;
                }
            }
            continue;
        };
        let level = match j.verdict {
            Verdict::Done | Verdict::None => {
                item.close(Status::Done, now);
                continue;
            }
            Verdict::Urgent => Level::Urgent,
            Verdict::Normal => Level::Normal,
        };
        item.level = Some(level);
        item.status = Status::Active;
        item.until = None;
        if !j.text.trim().is_empty() {
            item.text = one_line(&j.text, 200);
        }
        item.reason = one_line(&j.reason, 120);
        if item.text.is_empty() {
            item.text = one_line(&item.source, 200);
        }
        if item.count >= MAX_PER_ITEM {
            item.close(Status::Parked, now);
            item.parked_said = false;
            continue;
        }
        if let Some(last) = item.last_at {
            if now < last + gap_ms(level) {
                item.next_at = last + gap_ms(level);
                continue;
            }
        }
        match level {
            Level::Urgent => urgent.push(key.clone()),
            Level::Normal => item.in_digest = true,
        }
    }
    urgent
}

/// One message to the person: urgent items now, and the digest when it is
/// due. Empty when there is nothing to send.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub urgent: Vec<String>,
    pub digest: Vec<String>,
    /// Parked items said once in a Monday digest.
    pub parked: Vec<String>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.urgent.is_empty() && self.digest.is_empty() && self.parked.is_empty()
    }
}

/// Hold urgent nudges to the daily and quiet-hours limits, and add the
/// digest when it is due. Items held back get looked at again later.
pub fn plan(ledger: &mut Ledger, urgent: Vec<String>, clock: &Clock) -> Plan {
    let mut out = Plan::default();
    let today = clock.today();
    let mut sent_today = if ledger.urgent_on == today {
        ledger.urgent_today
    } else {
        0
    };
    let mut quiet_left = u32::from(!clock.is_quiet() || ledger.quiet_used_on != clock.night());
    for key in urgent {
        let allowed = sent_today < MAX_URGENT_PER_DAY && (!clock.is_quiet() || quiet_left > 0);
        if allowed {
            sent_today += 1;
            if clock.is_quiet() {
                quiet_left -= 1;
            }
            out.urgent.push(key);
        } else if let Some(item) = ledger.by_key_mut(&key) {
            item.next_at = clock.next_morning();
        }
    }
    if clock.digest_time() && ledger.last_digest_on != today {
        out.digest = ledger
            .items
            .iter()
            .filter(|i| i.status == Status::Active && i.in_digest)
            .map(|i| i.key.clone())
            .collect();
        if clock.is_monday() {
            out.parked = ledger
                .items
                .iter()
                .filter(|i| i.status == Status::Parked && !i.parked_said && i.n.is_some())
                .map(|i| i.key.clone())
                .collect();
        }
    }
    out
}

/// After the message went out: numbers, counts and limits. Only called on
/// success, so a failed send leaves the ledger as it was.
pub fn record_sent(ledger: &mut Ledger, plan: &Plan, clock: &Clock) -> NudgeMeta {
    let now = clock.now;
    let mut meta = NudgeMeta {
        v: 1,
        items: Vec::new(),
        parked: Vec::new(),
    };
    for key in plan.urgent.iter().chain(&plan.digest) {
        let n = ledger.number(key);
        let Some(item) = ledger.by_key_mut(key) else {
            continue;
        };
        item.count += 1;
        item.last_at = Some(now);
        item.in_digest = false;
        let level = item.level.unwrap_or(Level::Normal);
        item.next_at = now + gap_ms(level);
        if let Some(n) = n {
            meta.items.push(NudgeMetaItem {
                n,
                key: key.clone(),
                level,
                count: item.count,
            });
        }
    }
    for key in &plan.parked {
        if let Some(item) = ledger.by_key_mut(key) {
            item.parked_said = true;
            meta.parked.push(key.clone());
        }
    }
    if !plan.urgent.is_empty() {
        let today = clock.today();
        if ledger.urgent_on != today {
            ledger.urgent_on = today;
            ledger.urgent_today = 0;
        }
        ledger.urgent_today += plan.urgent.len() as u32;
        if clock.is_quiet() {
            ledger.quiet_used_on = clock.night();
        }
    }
    if !plan.digest.is_empty() || !plan.parked.is_empty() {
        ledger.last_digest_on = clock.today();
    }
    meta
}

/// The text of the message for a plan, numbers already given (call after
/// [`record_sent`] on a copy, or with numbers assigned).
pub fn compose(ledger: &Ledger, plan: &Plan) -> String {
    let line = |key: &String| -> Option<(u64, &Item)> {
        let item = ledger.by_key(key)?;
        Some((item.n?, item))
    };
    let mut out = String::new();
    for (n, item) in plan.urgent.iter().filter_map(line) {
        out.push_str(&format!("**#{n}** (urgent) {}", item.text));
        if !item.reason.is_empty() {
            out.push_str(&format!(" — {}", item.reason));
        }
        out.push('\n');
    }
    if !plan.digest.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("Follow-ups:\n");
        for (n, item) in plan.digest.iter().filter_map(line) {
            out.push_str(&format!("- **#{n}** {}\n", item.text));
        }
    }
    if !plan.parked.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("No more reminders about:\n");
        for (n, item) in plan.parked.iter().filter_map(line) {
            out.push_str(&format!("- #{n} {}\n", item.text));
        }
    }
    if !plan.urgent.is_empty() || !plan.digest.is_empty() {
        out.push_str("\nReply `done N`, `snooze N 2d`, `stop N` or `stop all`.");
    }
    out.trim_end().to_string()
}

/// One line, at most `max` characters.
pub fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

/// The `message_id` of a nudge: the same for the same items at the same
/// counts, so a nudge sent again after its save was lost (or the run was
/// killed before it) is dropped by the engine as a duplicate.
pub fn message_id(principal: &str, meta: &NudgeMeta) -> String {
    use sha2::{Digest, Sha256};
    let mut parts: Vec<String> = meta
        .items
        .iter()
        .map(|i| format!("{}@{}", i.key, i.count))
        .chain(meta.parked.iter().map(|k| format!("{k}@parked")))
        .collect();
    parts.sort();
    let digest = Sha256::digest(format!("{principal}\n{}", parts.join("\n")));
    format!("pa-{}", &hex::encode(digest)[..32])
}
