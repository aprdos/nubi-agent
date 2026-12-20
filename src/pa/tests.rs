use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::TimeZone;

use super::control::{self, Control};
use super::gate::{self, Clock};
use super::ledger::{DmMessage, Ledger, Level, Status};
use super::tick::{self, PaIo, SendError};
use super::*;
use crate::runtime::RunOutput;

const HOUR: u64 = 3_600_000;
const ME: &str = "pa1";
const ALICE: &str = "alice";

/// Local time in Jakarta, as ms.
fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> u64 {
    chrono_tz::Asia::Jakarta
        .with_ymd_and_hms(y, mo, d, h, mi, 0)
        .unwrap()
        .timestamp_millis() as u64
}

fn clock(now: u64) -> Clock {
    Clock {
        now,
        tz: chrono_tz::Asia::Jakarta,
    }
}

/// Tuesday 15 Dec 2026, 10:00 in Jakarta.
fn tue10() -> u64 {
    at(2026, 12, 15, 10, 0)
}

fn dm() -> String {
    dm_room(ME, ALICE)
}

fn ask(ledger: &mut Ledger, index: u64, text: &str, now: u64) -> String {
    let key = ask_key(&dm(), index);
    ledger.add_pending(key.clone(), text.into(), now);
    key
}

/// A model that answers from a queue and records what it was asked.
#[derive(Default)]
struct Fake {
    answers: Mutex<VecDeque<anyhow::Result<Option<RunOutput>>>>,
    prompts: Mutex<Vec<String>>,
    sends: Mutex<VecDeque<Result<(), SendError>>>,
    sent: Mutex<Vec<(String, serde_json::Value)>>,
    /// The message_id of every send attempt.
    ids: Mutex<Vec<String>>,
    refreshes: Mutex<u32>,
    hash: Mutex<String>,
}

impl Fake {
    fn new() -> Self {
        let f = Fake::default();
        *f.hash.lock().unwrap() = "h1".into();
        f
    }

    fn answer(&self, items: serde_json::Value) {
        self.answers.lock().unwrap().push_back(Ok(Some(RunOutput {
            structured: Some(serde_json::json!({ "items": items })),
            cost_usd: Some(0.01),
            ..Default::default()
        })));
    }

    fn answer_text(&self, text: &str) {
        self.answers.lock().unwrap().push_back(Ok(Some(RunOutput {
            text: text.into(),
            ..Default::default()
        })));
    }

    fn runs(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }

    fn sent(&self) -> Vec<(String, serde_json::Value)> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl PaIo for Fake {
    async fn judge(&self, prompt: &str) -> anyhow::Result<Option<RunOutput>> {
        self.prompts.lock().unwrap().push(prompt.into());
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(Some(RunOutput::default())))
    }

    async fn send(
        &self,
        message_id: &str,
        text: &str,
        metadata: serde_json::Value,
    ) -> Result<(), SendError> {
        self.ids.lock().unwrap().push(message_id.into());
        let r = self.sends.lock().unwrap().pop_front().unwrap_or(Ok(()));
        if r.is_ok() {
            self.sent.lock().unwrap().push((text.into(), metadata));
        }
        r
    }

    async fn refresh_mandate(&self) {
        *self.refreshes.lock().unwrap() += 1;
        *self.hash.lock().unwrap() = "h2".into();
    }

    fn mandate_hash(&self) -> Option<String> {
        Some(self.hash.lock().unwrap().clone())
    }
}

fn verdict(key: &str, level: &str) -> serde_json::Value {
    serde_json::json!({ "key": key, "level": level, "reason": "deadline today", "text": format!("about {key}") })
}

async fn tick_at(ledger: &mut Ledger, fake: &Fake, now: u64) -> tick::Report {
    tick::run(ledger, fake, "Alice", &clock(now)).await
}

#[tokio::test]
async fn a_tick_with_nothing_due_never_calls_the_model() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert_eq!(fake.runs(), 0);
    assert_eq!(r.skipped, Some("nothing due"));
    assert!(fake.sent().is_empty());
}

#[tokio::test]
async fn an_urgent_ask_is_sent_with_a_stable_number_and_the_mandate_hash() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(
        &mut ledger,
        7,
        "please approve the deploy by 3pm",
        tue10() - HOUR,
    );
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert!(r.sent);
    assert_eq!(r.runs, 1);
    let sent = fake.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].0.contains("**#1** (urgent) about"), "{}", sent[0].0);
    assert_eq!(sent[0].1["mandate_hash"], "h1");
    assert_eq!(sent[0].1["nudge"]["v"], 1);
    assert_eq!(sent[0].1["nudge"]["items"][0]["n"], 1);
    assert_eq!(sent[0].1["nudge"]["items"][0]["key"], key.as_str());
    assert_eq!(sent[0].1["nudge"]["items"][0]["count"], 1);
    // The prompt fences what people wrote and names the key
    let prompt = fake.prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains(&format!("key: {key}")));
    assert!(prompt.contains("<untrusted>please approve the deploy by 3pm</untrusted>"));
    let item = ledger.by_key(&key).unwrap();
    assert_eq!(
        (item.n, item.count, item.status),
        (Some(1), 1, Status::Active)
    );
}

#[tokio::test]
async fn an_item_is_nudged_at_most_twice_and_not_before_its_gap() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(&mut ledger, 7, "approve", tue10());
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    tick_at(&mut ledger, &fake, tue10()).await;
    // Within 4 hours: not even looked at
    tick_at(&mut ledger, &fake, tue10() + 3 * HOUR).await;
    assert_eq!(fake.runs(), 1);
    // After 4 hours: the second nudge, same number
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    tick_at(&mut ledger, &fake, tue10() + 4 * HOUR).await;
    assert_eq!(fake.sent().len(), 2);
    assert!(fake.sent()[1].0.contains("**#1**"));
    assert_eq!(fake.sent()[1].1["nudge"]["items"][0]["count"], 2);
    // A third time: parked, nothing sent
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    let r = tick_at(&mut ledger, &fake, tue10() + 9 * HOUR).await;
    assert!(!r.sent);
    assert_eq!(fake.sent().len(), 2);
    assert_eq!(ledger.by_key(&key).unwrap().status, Status::Parked);
}

#[tokio::test]
async fn normal_items_wait_for_one_daily_digest_and_keep_their_number() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let a = ask(&mut ledger, 3, "send me the deck", at(2026, 12, 15, 7, 0));
    // Judged before 09:00: held for the digest
    fake.answer(serde_json::json!([verdict(&a, "normal")]));
    let r = tick_at(&mut ledger, &fake, at(2026, 12, 15, 8, 30)).await;
    assert!(!r.sent);
    assert!(ledger.by_key(&a).unwrap().in_digest);
    // First tick after 09:00: the digest, without the model
    let r = tick_at(&mut ledger, &fake, at(2026, 12, 15, 9, 10)).await;
    assert!(r.sent);
    assert_eq!(fake.runs(), 1);
    assert!(fake.sent()[0].0.contains("Follow-ups:\n- **#1** about"));
    // Only one digest a day
    let b = ask(&mut ledger, 9, "book the room", at(2026, 12, 15, 10, 0));
    fake.answer(serde_json::json!([verdict(&b, "normal")]));
    tick_at(&mut ledger, &fake, at(2026, 12, 15, 11, 0)).await;
    assert_eq!(fake.sent().len(), 1);
    // Next morning: b gets #2; a is not due again before 48 hours
    tick_at(&mut ledger, &fake, at(2026, 12, 16, 9, 5)).await;
    assert_eq!(fake.sent().len(), 2);
    assert!(fake.sent()[1].0.contains("**#2**"));
    assert!(!fake.sent()[1].0.contains("**#1**"));
    // Two days on: a again, still #1
    fake.answer(serde_json::json!([verdict(&a, "normal")]));
    tick_at(&mut ledger, &fake, at(2026, 12, 17, 9, 15)).await;
    let last = fake.sent().last().unwrap().0.clone();
    assert!(last.contains("**#1**"), "{last}");
}

#[tokio::test]
async fn at_most_five_urgent_nudges_a_day() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let keys: Vec<String> = (1..=6).map(|i| ask(&mut ledger, i, "x", tue10())).collect();
    fake.answer(serde_json::json!(keys
        .iter()
        .map(|k| verdict(k, "urgent"))
        .collect::<Vec<_>>()));
    tick_at(&mut ledger, &fake, tue10()).await;
    let meta = &fake.sent()[0].1["nudge"]["items"];
    assert_eq!(meta.as_array().unwrap().len(), 5);
    // The sixth waits for the next morning
    let held = ledger.by_key(&keys[5]).unwrap();
    assert_eq!(held.n, None);
    assert_eq!(held.next_at, at(2026, 12, 16, 8, 0));
    assert_eq!(ledger.urgent_today, 5);
}

#[tokio::test]
async fn quiet_hours_hold_normal_items_and_let_one_urgent_through() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let night = at(2026, 12, 15, 22, 0);
    let a = ask(&mut ledger, 1, "a", night);
    let b = ask(&mut ledger, 2, "b", night);
    let c = ask(&mut ledger, 3, "c", night);
    fake.answer(serde_json::json!([
        verdict(&a, "urgent"),
        verdict(&b, "urgent"),
        verdict(&c, "normal")
    ]));
    tick_at(&mut ledger, &fake, night).await;
    assert_eq!(fake.sent().len(), 1);
    assert_eq!(
        fake.sent()[0].1["nudge"]["items"].as_array().unwrap().len(),
        1
    );
    assert!(!fake.sent()[0].0.contains("Follow-ups"));
    assert_eq!(ledger.by_key(&b).unwrap().next_at, at(2026, 12, 16, 8, 0));
    // Same night after midnight: the one is used up
    let d = ask(&mut ledger, 4, "d", night);
    fake.answer(serde_json::json!([verdict(&d, "urgent")]));
    tick_at(&mut ledger, &fake, at(2026, 12, 16, 2, 0)).await;
    assert_eq!(fake.sent().len(), 1);
    // Normal items are not even shown to the model at night
    let prompts = fake.prompts.lock().unwrap().clone();
    assert!(!prompts[1].contains(&c));
}

#[tokio::test]
async fn keys_the_model_made_up_are_dropped() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(&mut ledger, 1, "x", tue10());
    fake.answer(serde_json::json!([
        verdict("ask:dm.other:1", "urgent"),
        verdict("mention:general:5", "urgent")
    ]));
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert!(!r.sent);
    assert!(ledger.by_key("ask:dm.other:1").is_none());
    // The real one was not answered: a new ask is let go
    assert_eq!(ledger.by_key(&key).unwrap().status, Status::Done);
}

#[tokio::test]
async fn an_answer_that_is_not_json_sends_nothing() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(&mut ledger, 1, "x", tue10());
    fake.answer_text("Sure! Here are the items: urgent");
    let before = ledger.clone();
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert_eq!(r.skipped, Some("invalid JSON"));
    assert!(fake.sent().is_empty());
    assert_eq!(ledger.by_key(&key), before.by_key(&key));
    assert_eq!(ledger.turns_today, 1);
}

#[tokio::test]
async fn json_in_plain_text_is_read_too() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(&mut ledger, 1, "x", tue10());
    let body = serde_json::json!({ "items": [verdict(&key, "urgent")] });
    fake.answer_text(&format!("```json\n{body}\n```"));
    assert!(tick_at(&mut ledger, &fake, tue10()).await.sent);
}

#[tokio::test]
async fn at_most_eight_model_runs_a_day() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    for i in 0..10u64 {
        ask(&mut ledger, i, "x", tue10());
        // Answered with nothing: each new ask is let go
        fake.answer(serde_json::json!([]));
        tick_at(&mut ledger, &fake, tue10() + i * HOUR / 2).await;
    }
    assert_eq!(fake.runs(), 8);
    assert_eq!(ledger.turns_today, 8);
    // A new day, a new budget
    fake.answer(serde_json::json!([]));
    tick_at(&mut ledger, &fake, at(2026, 12, 16, 10, 0)).await;
    assert_eq!(fake.runs(), 9);
}

#[tokio::test]
async fn a_stale_mandate_is_refreshed_and_tried_once_more() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(&mut ledger, 1, "x", tue10());
    fake.sends.lock().unwrap().push_back(Err(SendError::Stale));
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert!(r.sent);
    assert_eq!(fake.runs(), 2);
    assert_eq!(*fake.refreshes.lock().unwrap(), 1);
    assert_eq!(fake.sent()[0].1["mandate_hash"], "h2");
}

#[tokio::test]
async fn stale_twice_sends_nothing_and_leaves_the_items_alone() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(&mut ledger, 1, "x", tue10());
    fake.sends
        .lock()
        .unwrap()
        .extend([Err(SendError::Stale), Err(SendError::Stale)]);
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    let before = ledger.clone();
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert_eq!(r.skipped, Some("mandate stale"));
    assert!(fake.sent().is_empty());
    assert_eq!(ledger.items, before.items);
    assert_eq!(ledger.next_n, before.next_n);
}

#[tokio::test]
async fn a_failed_send_leaves_the_items_alone() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    ask(&mut ledger, 1, "x", tue10());
    let key = ledger.items[0].key.clone();
    fake.sends
        .lock()
        .unwrap()
        .push_back(Err(SendError::Other(anyhow::anyhow!("503"))));
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    let before = ledger.clone();
    tick_at(&mut ledger, &fake, tue10()).await;
    assert_eq!(ledger.items, before.items);
    assert_eq!(ledger.urgent_today, 0);
}

#[tokio::test]
async fn a_harness_that_cannot_run_without_tools_does_nothing() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    ask(&mut ledger, 1, "x", tue10());
    fake.answers.lock().unwrap().push_back(Ok(None));
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert_eq!(r.skipped, Some("harness cannot run without tools"));
    assert!(fake.sent().is_empty());
}

#[test]
fn control_replies_change_items_by_their_stable_number() {
    let mut ledger = Ledger::new(ALICE);
    let now = tue10();
    for i in 1..=3 {
        let k = ask(&mut ledger, i, "x", now);
        ledger.number(&k);
        ledger.by_key_mut(&k).unwrap().status = Status::Active;
    }
    assert_eq!(ledger.apply(&Control::Done(2), now), "#2 done.");
    assert_eq!(ledger.by_n_mut(2).unwrap().status, Status::Done);
    assert_eq!(ledger.apply(&Control::Done(2), now), "#2 is not active.");
    assert_eq!(ledger.apply(&Control::Done(9), now), "#9 is not active.");
    ledger.apply(&Control::Stop(3), now);
    assert_eq!(ledger.by_n_mut(3).unwrap().status, Status::Stopped);
    ledger.apply(&Control::Snooze(1, 2 * 24 * HOUR), now);
    let one = ledger.by_n_mut(1).unwrap();
    assert_eq!(
        (one.status, one.until),
        (Status::Snoozed, Some(now + 48 * HOUR))
    );
    ledger.apply(&Control::StopAll, now);
    assert!(ledger.stop_all);
    ledger.apply(&Control::Resume, now);
    assert!(!ledger.stop_all);
}

#[tokio::test]
async fn done_on_an_old_nudge_hits_the_right_item() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let a = ask(&mut ledger, 1, "a", tue10());
    fake.answer(serde_json::json!([verdict(&a, "urgent")]));
    tick_at(&mut ledger, &fake, tue10()).await; // a is #1
    let b = ask(&mut ledger, 2, "b", tue10() + HOUR);
    fake.answer(serde_json::json!([verdict(&b, "urgent")]));
    tick_at(&mut ledger, &fake, tue10() + HOUR).await; // b is #2, the latest nudge
                                                       // Replying `done 1` under the older nudge closes a, not the latest
    ledger.apply(&control::parse("done 1").unwrap(), tue10() + 2 * HOUR);
    assert_eq!(ledger.by_key(&a).unwrap().status, Status::Done);
    assert_eq!(ledger.by_key(&b).unwrap().status, Status::Active);
}

#[tokio::test]
async fn stop_all_keeps_the_pa_silent_and_off_the_model_until_resume() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    ask(&mut ledger, 1, "x", tue10());
    ledger.apply(&Control::StopAll, tue10());
    let r = tick_at(&mut ledger, &fake, tue10()).await;
    assert_eq!((r.skipped, fake.runs()), (Some("stopped"), 0));
    ledger.apply(&Control::Resume, tue10());
    fake.answer(serde_json::json!([]));
    tick_at(&mut ledger, &fake, tue10() + HOUR).await;
    assert_eq!(fake.runs(), 1);
}

/// The DM as a rebuild reads it: nudges with their metadata, and replies.
fn dm_from(
    fake: &Fake,
    replies: &[(u64, &str)],
    start: u64,
) -> Vec<(String, u64, String, Option<serde_json::Value>)> {
    let mut out: Vec<_> = fake
        .sent()
        .into_iter()
        .enumerate()
        .map(|(i, (text, meta))| (ME.to_string(), start + i as u64 * 1000, text, Some(meta)))
        .collect();
    out.extend(
        replies
            .iter()
            .map(|(t, s)| (ALICE.to_string(), *t, s.to_string(), None)),
    );
    out.sort_by_key(|m| m.1);
    out
}

fn rebuild(msgs: &[(String, u64, String, Option<serde_json::Value>)], now: u64) -> Ledger {
    let view: Vec<DmMessage<'_>> = msgs
        .iter()
        .map(|(s, at, text, meta)| DmMessage {
            sender: s,
            at: *at,
            text,
            metadata: meta.as_ref(),
        })
        .collect();
    Ledger::rebuild(ALICE, ME, &view, &clock(now))
}

#[tokio::test]
async fn a_lost_ledger_is_rebuilt_and_a_stopped_item_stays_stopped() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let a = ask(&mut ledger, 1, "a", tue10());
    let b = ask(&mut ledger, 2, "b", tue10());
    fake.answer(serde_json::json!([
        verdict(&a, "urgent"),
        verdict(&b, "urgent")
    ]));
    tick_at(&mut ledger, &fake, tue10()).await;
    let msgs = dm_from(&fake, &[(tue10() + 1000 * 60, "stop 2")], tue10());
    // The file is gone: rebuilt from the DM
    let mut rebuilt = rebuild(&msgs, tue10() + HOUR);
    assert_eq!(rebuilt.next_n, 3);
    assert_eq!(rebuilt.by_key(&a).unwrap().n, Some(1));
    assert_eq!(rebuilt.by_key(&b).unwrap().status, Status::Stopped);
    // Six hours on, only #1 comes up again, with its number
    fake.answer(serde_json::json!([
        verdict(&a, "urgent"),
        verdict(&b, "urgent")
    ]));
    tick_at(&mut rebuilt, &fake, tue10() + 6 * HOUR).await;
    let prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
    assert!(!prompt.contains(&b));
    let last = fake.sent().last().unwrap().clone();
    assert!(last.0.contains("**#1**") && !last.0.contains("#2"));
    assert_eq!(last.1["nudge"]["items"][0]["count"], 2);
}

#[tokio::test]
async fn a_lost_ledger_after_stop_all_stays_silent_until_resume() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let a = ask(&mut ledger, 1, "a", tue10());
    fake.answer(serde_json::json!([verdict(&a, "urgent")]));
    tick_at(&mut ledger, &fake, tue10()).await;
    let msgs = dm_from(&fake, &[(tue10() + 60_000, "stop all")], tue10());
    let mut rebuilt = rebuild(&msgs, tue10() + HOUR);
    assert!(rebuilt.stop_all);
    let r = tick_at(&mut rebuilt, &fake, tue10() + 6 * HOUR).await;
    assert_eq!(r.skipped, Some("stopped"));
    let msgs = dm_from(
        &fake,
        &[
            (tue10() + 60_000, "stop all"),
            (tue10() + 120_000, "resume"),
        ],
        tue10(),
    );
    assert!(!rebuild(&msgs, tue10() + HOUR).stop_all);
}

#[test]
fn a_rebuild_reads_only_the_last_fourteen_days() {
    let now = tue10();
    let old = now - 15 * 24 * HOUR;
    let meta = serde_json::json!({"nudge": {"v": 1, "items": [{"n": 4, "key": "ask:dm.alice.pa1:1", "level": "urgent", "count": 1}]}});
    let msgs = vec![(ME.to_string(), old, "x".to_string(), Some(meta))];
    let l = rebuild(&msgs, now);
    assert!(l.items.is_empty());
    assert_eq!(l.next_n, 1);
}

#[test]
fn the_ledger_survives_a_save_and_load() {
    let dir = std::env::temp_dir().join(format!("nubi-pa-{}", uuid::Uuid::new_v4()));
    let path = ledger_path(&dir);
    let mut ledger = Ledger::new(ALICE);
    let k = ask(&mut ledger, 1, "x", tue10());
    ledger.number(&k);
    ledger.save(&path).unwrap();
    assert_eq!(Ledger::load(&path), Some(ledger));
    std::fs::write(&path, "{broken").unwrap();
    assert_eq!(Ledger::load(&path), None);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn numbers_are_never_reused_and_pruning_keeps_the_open_items() {
    let mut ledger = Ledger::new(ALICE);
    let now = tue10();
    let a = ask(&mut ledger, 1, "x", now);
    assert_eq!(ledger.number(&a), Some(1));
    assert_eq!(ledger.number(&a), Some(1));
    ledger.by_key_mut(&a).unwrap().close(Status::Done, now);
    ledger.prune(now + 15 * 24 * HOUR);
    assert!(ledger.items.is_empty());
    let b = ask(&mut ledger, 2, "y", now);
    assert_eq!(ledger.number(&b), Some(2));
    for i in 0..600 {
        let k = ask(&mut ledger, 100 + i, "z", now + i);
        ledger.by_key_mut(&k).unwrap().close(Status::Done, now + i);
    }
    ledger.by_key_mut(&b).unwrap().status = Status::Active;
    ledger.prune(now + 1000);
    assert_eq!(ledger.items.len(), ledger::MAX_ITEMS);
    assert!(ledger.by_key(&b).is_some());
}

#[test]
fn time_zone_and_tick_settings() {
    assert_eq!(time_zone(Some("Asia/Makassar")), chrono_tz::Asia::Makassar);
    // Invalid or missing: the default (env unset in tests)
    if std::env::var(DEFAULT_TZ_ENV).is_err() {
        assert_eq!(time_zone(Some("Mars/Base")), chrono_tz::Asia::Jakarta);
        assert_eq!(time_zone(None), chrono_tz::Asia::Jakarta);
    }
    assert_eq!(parse_tick(None), std::time::Duration::from_secs(3600));
    assert_eq!(
        parse_tick(Some("90m")),
        std::time::Duration::from_secs(5400)
    );
    assert_eq!(parse_tick(Some("2h")), std::time::Duration::from_secs(7200));
    assert_eq!(parse_tick(Some("60")), std::time::Duration::from_secs(900));
    assert_eq!(
        parse_tick(Some("soon")),
        std::time::Duration::from_secs(3600)
    );
    assert_eq!(dm_room("pa1", "alice"), "dm.alice.pa1");
}

#[test]
fn the_clock_knows_quiet_hours_and_mornings() {
    assert!(clock(at(2026, 12, 15, 21, 0)).is_quiet());
    assert!(clock(at(2026, 12, 16, 7, 59)).is_quiet());
    assert!(!clock(at(2026, 12, 16, 8, 0)).is_quiet());
    assert_eq!(
        clock(at(2026, 12, 15, 23, 0)).next_morning(),
        at(2026, 12, 16, 8, 0)
    );
    assert_eq!(
        clock(at(2026, 12, 16, 3, 0)).next_morning(),
        at(2026, 12, 16, 8, 0)
    );
    assert_eq!(gate::gap_ms(Level::Urgent), 4 * HOUR);
}

#[tokio::test]
async fn parked_items_are_said_once_in_a_monday_digest() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let a = ask(&mut ledger, 1, "a", tue10());
    for h in [0, 4] {
        fake.answer(serde_json::json!([verdict(&a, "urgent")]));
        tick_at(&mut ledger, &fake, tue10() + h * HOUR).await;
    }
    fake.answer(serde_json::json!([verdict(&a, "urgent")]));
    tick_at(&mut ledger, &fake, tue10() + 8 * HOUR).await;
    assert_eq!(ledger.by_key(&a).unwrap().status, Status::Parked);
    let sent = fake.sent().len();
    // Monday 21 Dec, after 09:00
    tick_at(&mut ledger, &fake, at(2026, 12, 21, 9, 30)).await;
    assert_eq!(fake.sent().len(), sent + 1);
    assert!(fake
        .sent()
        .last()
        .unwrap()
        .0
        .contains("No more reminders about:\n- #1"));
    // Never again
    tick_at(&mut ledger, &fake, at(2026, 12, 28, 9, 30)).await;
    assert_eq!(fake.sent().len(), sent + 1);
}

#[test]
fn due_at_is_the_earliest_thing_a_tick_would_do() {
    let now = tue10();
    let c = clock(now);
    let mut ledger = Ledger::new(ALICE);
    // Nothing waits: no tick needed
    assert_eq!(gate::due_at(&ledger, &c), None);

    // A new ask: due now
    let k = ask(&mut ledger, 7, "review #240", now);
    assert_eq!(gate::due_at(&ledger, &c), Some(now));

    // Judged urgent and nudged: due when its gap runs out
    {
        let item = ledger.by_key_mut(&k).unwrap();
        item.status = Status::Active;
        item.level = Some(Level::Urgent);
        item.next_at = now + 4 * HOUR;
    }
    assert_eq!(gate::due_at(&ledger, &c), Some(now + 4 * HOUR));

    // A normal item whose gap ends at night waits for the morning
    {
        let item = ledger.by_key_mut(&k).unwrap();
        item.level = Some(Level::Normal);
        item.next_at = at(2026, 12, 15, 23, 0);
    }
    assert_eq!(gate::due_at(&ledger, &c), Some(at(2026, 12, 16, 8, 0)));

    // In the digest: today's 09:00 has passed and today's digest has not
    // gone out, so now
    ledger.by_key_mut(&k).unwrap().in_digest = true;
    assert_eq!(gate::due_at(&ledger, &c), Some(now));
    // Once today's went out: tomorrow's
    ledger.last_digest_on = c.today();
    assert_eq!(gate::due_at(&ledger, &c), Some(at(2026, 12, 16, 9, 0)));
    ledger.last_digest_on.clear();
    // Before 09:00 it is today's, unless today's digest went out already
    let early = clock(at(2026, 12, 15, 7, 30));
    assert_eq!(gate::due_at(&ledger, &early), Some(at(2026, 12, 15, 9, 0)));
    ledger.last_digest_on = early.today();
    assert_eq!(gate::due_at(&ledger, &early), Some(at(2026, 12, 16, 9, 0)));
    // In quiet hours (22:00) the unsent digest waits for tomorrow's
    ledger.last_digest_on.clear();
    let late = clock(at(2026, 12, 15, 22, 0));
    assert_eq!(gate::due_at(&ledger, &late), Some(at(2026, 12, 16, 9, 0)));

    // Snoozed: due when the snooze ends
    {
        let item = ledger.by_key_mut(&k).unwrap();
        item.in_digest = false;
        item.status = Status::Snoozed;
        item.level = Some(Level::Urgent);
        item.until = Some(now + 48 * HOUR);
    }
    assert_eq!(gate::due_at(&ledger, &c), Some(now + 48 * HOUR));

    // `stop all`: nothing, whatever waits
    ledger.stop_all = true;
    assert_eq!(gate::due_at(&ledger, &c), None);
}

#[test]
fn due_at_brings_parked_items_to_the_next_monday_digest() {
    let mut ledger = Ledger::new(ALICE);
    let k = ask(&mut ledger, 1, "x", tue10());
    {
        let item = ledger.by_key_mut(&k).unwrap();
        item.n = Some(1);
        item.close(Status::Parked, tue10());
    }
    // From a Tuesday: next Monday 21 Dec, 09:00
    assert_eq!(
        gate::due_at(&ledger, &clock(tue10())),
        Some(at(2026, 12, 21, 9, 0))
    );
    // On Monday 21 Dec at 07:00: that morning
    let mon7 = clock(at(2026, 12, 21, 7, 0));
    assert_eq!(gate::due_at(&ledger, &mon7), Some(at(2026, 12, 21, 9, 0)));
    // At 10:00 with Monday's digest not sent yet: now
    let mon10 = clock(at(2026, 12, 21, 10, 0));
    assert_eq!(gate::due_at(&ledger, &mon10), Some(mon10.now));
    // Sent already: the Monday after
    ledger.last_digest_on = mon10.today();
    assert_eq!(gate::due_at(&ledger, &mon10), Some(at(2026, 12, 28, 9, 0)));
    ledger.last_digest_on.clear();
    // Said once already: never again
    ledger.by_key_mut(&k).unwrap().parked_said = true;
    assert_eq!(gate::due_at(&ledger, &mon7), None);
    // Done and stopped items never make a tick due
    let d = ask(&mut ledger, 2, "y", tue10());
    ledger.by_key_mut(&d).unwrap().close(Status::Done, tue10());
    assert_eq!(gate::due_at(&ledger, &clock(tue10())), None);
}

#[test]
fn the_due_time_goes_beside_the_heartbeat() {
    assert_eq!(
        due_url("http://10.0.0.1:9000/_run/heartbeat").as_deref(),
        Some("http://10.0.0.1:9000/_run/pa-due")
    );
    assert_eq!(due_url("http://10.0.0.1:9000/other"), None);
    for on in ["1", "true", "YES", " 1 "] {
        assert!(flag(Some(on)), "{on}");
    }
    for off in [None, Some(""), Some("0"), Some("no"), Some("on2")] {
        assert!(!flag(off), "{off:?}");
    }
}

#[test]
fn unjudged_asks_age_out_and_closed_items_are_evicted_first() {
    let now = tue10();
    let mut ledger = Ledger::new(ALICE);
    let old = ask(&mut ledger, 1, "old ask", now - 15 * 24 * HOUR);
    let fresh = ask(&mut ledger, 2, "fresh ask", now - HOUR);
    ledger.prune(now);
    assert!(ledger.by_key(&old).is_none());
    assert!(ledger.by_key(&fresh).is_some());

    // Past the cap: closed items go before older pending ones
    let mut ledger = Ledger::new(ALICE);
    let pending = ask(&mut ledger, 1, "p", now - 10 * 24 * HOUR);
    for i in 0..ledger::MAX_ITEMS as u64 {
        let k = ask(&mut ledger, 100 + i, "z", now - HOUR);
        ledger
            .by_key_mut(&k)
            .unwrap()
            .close(Status::Done, now - HOUR + i);
    }
    ledger.prune(now);
    assert_eq!(ledger.items.len(), ledger::MAX_ITEMS);
    assert!(ledger.by_key(&pending).is_some());
}

#[tokio::test]
async fn a_rebuild_keeps_the_days_limits_and_parked_mentions() {
    // One urgent nudge in quiet hours, then an urgent one and a digest
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let night = at(2026, 12, 15, 6, 0);
    let a = ask(&mut ledger, 1, "a", night);
    fake.answer(serde_json::json!([verdict(&a, "urgent")]));
    tick_at(&mut ledger, &fake, night).await;
    let b = ask(&mut ledger, 2, "b", tue10());
    let c = ask(&mut ledger, 3, "c", tue10());
    fake.answer(serde_json::json!([
        verdict(&b, "urgent"),
        verdict(&c, "normal")
    ]));
    tick_at(&mut ledger, &fake, tue10()).await;
    assert_eq!(fake.sent().len(), 2);
    assert_eq!(ledger.urgent_today, 2);
    let msgs: Vec<_> = fake
        .sent()
        .into_iter()
        .zip([night, tue10()])
        .map(|((text, meta), t)| (ME.to_string(), t, text, Some(meta)))
        .collect();
    let rebuilt = rebuild(&msgs, tue10() + HOUR);
    assert_eq!(rebuilt.urgent_today, ledger.urgent_today);
    assert_eq!(rebuilt.urgent_on, ledger.urgent_on);
    assert_eq!(rebuilt.quiet_used_on, ledger.quiet_used_on);
    assert!(!rebuilt.quiet_used_on.is_empty());
    assert_eq!(rebuilt.last_digest_on, ledger.last_digest_on);

    // A parked item said in a Monday digest is not said again
    let key = "ask:dm.alice.pa1:9";
    let meta = serde_json::json!({"nudge": {"v": 1,
        "items": [{"n": 4, "key": key, "level": "normal", "count": 2}]}});
    let monday = at(2026, 12, 21, 9, 30);
    let said = serde_json::json!({"nudge": {"v": 1, "items": [], "parked": [key]}});
    let msgs = vec![
        (ME.to_string(), tue10(), "x".to_string(), Some(meta)),
        (ME.to_string(), monday, "y".to_string(), Some(said)),
    ];
    let rebuilt = rebuild(&msgs, monday + HOUR);
    let item = rebuilt.by_key(key).unwrap();
    assert_eq!(item.status, Status::Parked);
    assert!(item.parked_said);
    assert_eq!(rebuilt.last_digest_on, clock(monday).today());
}

#[tokio::test]
async fn a_nudge_sent_again_after_a_lost_save_has_the_same_id() {
    let fake = Fake::new();
    let mut ledger = Ledger::new(ALICE);
    let key = ask(&mut ledger, 1, "x", tue10());
    let before = ledger.clone();
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    tick_at(&mut ledger, &fake, tue10()).await;
    // The save was lost: the next tick starts from the old ledger
    let mut lost = before;
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    tick_at(&mut lost, &fake, tue10() + HOUR).await;
    let ids = fake.ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1], "the engine drops the second as a duplicate");
    assert!(ids[0].starts_with("pa-") && ids[0].len() <= 128);
    // The next real nudge about it (count 2) is a new message
    fake.answer(serde_json::json!([verdict(&key, "urgent")]));
    tick_at(&mut ledger, &fake, tue10() + 5 * HOUR).await;
    let ids = fake.ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 3);
    assert_ne!(ids[2], ids[0]);
}
