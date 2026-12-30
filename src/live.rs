//! A CLI session that stays up between messages (Claude Code with
//! `--input-format stream-json`).
//!
//! The per-turn mode starts `claude -p` for every message and ends it with
//! the reply, so anything the agent started in the background dies with the
//! turn. Here one process per room stays up: messages are written to its
//! stdin, one `result` event ends each turn, and when a background command
//! the agent started finishes, the CLI starts a turn of its own.
//!
//! The agent answers with nubi_send (the CLI's final text is never posted),
//! so turns are only told apart, not parsed for a reply: a turn begins with
//! the echo of a message we wrote (`--replay-user-messages`), or with no echo
//! at all when the CLI started it. The latter come out of
//! [`LiveSession::spontaneous`].
//!
//! A message for a room whose turn is still running need not wait for it:
//! [`LiveSession::steer`] writes it at once, and the CLI hands it to the
//! model at its next step (after the tool call in progress), inside the
//! same turn. That turn's one `result` ends it too. When it arrives as the
//! model is already writing its last answer, the CLI ends the turn and runs
//! the message as the next one; the turn waits for that one as well.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

/// The tool a live session answers people with.
pub const SEND_TOOL: &str = "mcp__nubi__nubi_send";

/// How to start a live session for a room.
#[derive(Debug, Clone)]
pub struct LiveCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: Option<PathBuf>,
    /// Changes with the system prompt (mandate, skills): a session started
    /// with another one is restarted before its next turn.
    pub prompt_key: u64,
    pub mandate_hash: Option<String>,
    /// Written (0600) before the CLI starts, removed when the session ends.
    pub files: Vec<(PathBuf, String)>,
}

/// One finished turn.
#[derive(Debug, Clone, Default)]
pub struct LiveTurn {
    /// The `result` event that ended it; Null when the session ended first.
    pub result: Value,
    /// Rooms it sent a message to with nubi_send, in order.
    pub sent_to: Vec<String>,
    /// Started by the CLI itself (a background command finished), not by a
    /// message of ours.
    pub spontaneous: bool,
}

impl LiveTurn {
    pub fn answered(&self, room_id: &str) -> bool {
        self.sent_to.iter().any(|r| r == room_id)
    }
}

/// What one stdout line says, as far as turns go.
#[derive(Debug, PartialEq)]
enum Event {
    /// A message we wrote, taken up by the session.
    Echo,
    /// The model is working (text, a tool call, a tool result).
    Activity,
    /// A nubi_send to this room.
    Sent(String),
    BackgroundStarted(String),
    BackgroundEnded(String),
    Result(Value),
    Ignore,
}

fn parse_line(line: &str) -> Vec<Event> {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return vec![Event::Ignore];
    };
    match v["type"].as_str() {
        Some("user") if v["isReplay"].as_bool() == Some(true) => vec![Event::Echo],
        Some("user") => vec![Event::Activity],
        Some("assistant") => {
            let mut out = vec![Event::Activity];
            for block in v["message"]["content"].as_array().into_iter().flatten() {
                if block["type"] == "tool_use" && block["name"] == SEND_TOOL {
                    if let Some(room) = block["input"]["room_id"].as_str() {
                        out.push(Event::Sent(room.to_string()));
                    }
                }
            }
            out
        }
        Some("system") => match v["subtype"].as_str() {
            Some("task_started") => match v["task_id"].as_str() {
                Some(id) => vec![Event::BackgroundStarted(id.to_string())],
                None => vec![Event::Ignore],
            },
            Some("task_notification") => match v["task_id"].as_str() {
                Some(id) => vec![Event::BackgroundEnded(id.to_string())],
                None => vec![Event::Ignore],
            },
            _ => vec![Event::Ignore],
        },
        Some("result") => vec![Event::Result(v)],
        _ => vec![Event::Ignore],
    }
}

/// What a session is up to, as far as its status goes. Watchers see each
/// change (see [`LiveSession::watch`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Activity {
    /// Background commands running.
    pub background: usize,
    /// Background commands that finished so far.
    pub background_done: u64,
    /// A turn the CLI started on its own is running.
    pub spontaneous: bool,
    pub ended: bool,
}

/// Called with (before, after) on every change, under the session's lock.
type Watcher = Box<dyn FnMut(Activity, Activity) + Send>;

#[derive(Default)]
struct Current {
    owner: Option<oneshot::Sender<LiveTurn>>,
    sent_to: Vec<String>,
}

#[derive(Default)]
struct State {
    /// Messages written and not yet taken up, oldest first: a turn's,
    /// with whoever waits for it, or `None` for one steered into the
    /// running turn.
    waiting: VecDeque<Option<oneshot::Sender<LiveTurn>>>,
    /// The turn in progress, if any.
    current: Option<Current>,
    /// A turn of ours that ended before the CLI took up a message steered
    /// into it: the CLI runs that message as the next turn, and the turn
    /// carries on into it, so whoever waits gets the end of both.
    carried: Option<Current>,
    background: HashSet<String>,
    background_done: u64,
    last_activity: Option<Instant>,
    ended: bool,
    watcher: Option<Watcher>,
    /// What the watcher saw last.
    seen: Activity,
}

impl State {
    fn take_up(&mut self) {
        let owner = match self.waiting.pop_front() {
            Some(Some(owner)) => Some(owner),
            // Steered: folded into the running turn, or, when that turn had
            // already ended, starting one of the CLI's own.
            Some(None) => {
                if self.current.is_none() {
                    self.current = Some(self.carried.take().unwrap_or_default());
                }
                return;
            }
            None => None,
        };
        match self.current.as_mut() {
            // The CLI started a turn and our message was folded into it.
            Some(c) if c.owner.is_none() => c.owner = owner,
            Some(_) => {
                if let Some(o) = owner {
                    self.waiting.push_front(Some(o));
                }
            }
            None => {
                self.current = Some(Current {
                    owner,
                    sent_to: Vec::new(),
                })
            }
        }
    }

    fn apply(&mut self, event: Event, spontaneous: &mpsc::UnboundedSender<LiveTurn>) {
        if event != Event::Ignore {
            self.last_activity = Some(Instant::now());
        }
        match event {
            Event::Echo => self.take_up(),
            Event::Activity => {
                self.current.get_or_insert_with(Current::default);
            }
            Event::Sent(room) => self
                .current
                .get_or_insert_with(Current::default)
                .sent_to
                .push(room),
            Event::BackgroundStarted(id) => {
                self.background.insert(id);
            }
            Event::BackgroundEnded(id) => {
                self.background.remove(&id);
                self.background_done += 1;
            }
            Event::Result(result) => {
                let cur = self.current.take().unwrap_or_default();
                if cur.owner.is_some() && matches!(self.waiting.front(), Some(None)) {
                    self.carried = Some(cur);
                    return;
                }
                let turn = LiveTurn {
                    result,
                    sent_to: cur.sent_to,
                    spontaneous: cur.owner.is_none(),
                };
                match cur.owner {
                    Some(owner) => {
                        let _ = owner.send(turn);
                    }
                    None => {
                        let _ = spontaneous.send(turn);
                    }
                }
            }
            Event::Ignore => {}
        }
    }

    /// The session is gone: whoever is waiting gets nothing back.
    fn end(&mut self) {
        self.ended = true;
        self.waiting.clear();
        self.current = None;
        self.carried = None;
        self.background.clear();
        self.notify();
    }

    fn activity(&self) -> Activity {
        Activity {
            background: self.background.len(),
            background_done: self.background_done,
            spontaneous: !self.ended
                && self.waiting.is_empty()
                && self.carried.is_none()
                && self.current.as_ref().is_some_and(|c| c.owner.is_none()),
            ended: self.ended,
        }
    }

    /// Tell the watcher, if anything changed since it last heard.
    fn notify(&mut self) {
        let next = self.activity();
        if next == self.seen {
            return;
        }
        let prev = std::mem::replace(&mut self.seen, next);
        if let Some(watch) = self.watcher.as_mut() {
            watch(prev, next);
        }
    }
}

/// One room's session.
pub struct LiveSession {
    stdin: tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>,
    state: Arc<Mutex<State>>,
    child: Mutex<Option<Child>>,
    pub prompt_key: u64,
    pub mandate_hash: Option<String>,
    started: Instant,
    /// [`LiveCommand::files`], removed on [`Self::stop`].
    files: Mutex<Vec<PathBuf>>,
}

impl LiveSession {
    /// Start the CLI. Turns it starts on its own go to `spontaneous`.
    pub fn spawn(
        cmd: &LiveCommand,
        spontaneous: mpsc::UnboundedSender<LiveTurn>,
    ) -> anyhow::Result<Arc<Self>> {
        let mut written = Vec::new();
        for (path, contents) in &cmd.files {
            if let Err(e) = crate::harness::write_private(path, contents) {
                remove_files(&written);
                return Err(e.context(format!("writing {}", path.display())));
            }
            written.push(path.clone());
        }
        let mut c = Command::new(&cmd.program);
        c.args(&cmd.args)
            .env_clear()
            .envs(cmd.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        c.process_group(0);
        if let Some(dir) = &cmd.cwd {
            c.current_dir(dir);
        }
        let mut child = match c.spawn() {
            Ok(child) => child,
            Err(e) => {
                remove_files(&written);
                return Err(e.into());
            }
        };
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let session = Self::from_io(
            stdout,
            stdin,
            cmd.prompt_key,
            cmd.mandate_hash.clone(),
            spontaneous,
        );
        *session.child.lock().unwrap() = Some(child);
        *session.files.lock().unwrap() = written;
        Ok(session)
    }

    /// A session over any pipe pair; `spawn` and the tests use it.
    pub fn from_io(
        stdout: impl AsyncRead + Send + Unpin + 'static,
        stdin: impl AsyncWrite + Send + Unpin + 'static,
        prompt_key: u64,
        mandate_hash: Option<String>,
        spontaneous: mpsc::UnboundedSender<LiveTurn>,
    ) -> Arc<Self> {
        let state = Arc::new(Mutex::new(State::default()));
        let reader_state = Arc::clone(&state);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut s = reader_state.lock().unwrap();
                for event in parse_line(&line) {
                    s.apply(event, &spontaneous);
                }
                s.notify();
            }
            reader_state.lock().unwrap().end();
        });
        Arc::new(Self {
            stdin: tokio::sync::Mutex::new(Box::new(stdin)),
            state,
            child: Mutex::new(None),
            prompt_key,
            mandate_hash,
            started: Instant::now(),
            files: Mutex::new(Vec::new()),
        })
    }

    /// Send a message and wait for the turn it starts. Errors when the
    /// session ends first or the turn outlasts `timeout`; the caller should
    /// then [`Self::stop`] it.
    pub async fn turn(&self, text: &str, timeout: Duration) -> anyhow::Result<LiveTurn> {
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.state.lock().unwrap();
            if s.ended {
                anyhow::bail!("the session has ended");
            }
            s.waiting.push_back(Some(tx));
        }
        if let Err(e) = self.write(text).await {
            // The pipe is gone, so is the session: end it, which also drops
            // the slot this message took in `waiting`.
            self.stop();
            return Err(anyhow::anyhow!("writing to the session: {e}"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(turn)) => Ok(turn),
            Ok(Err(_)) => anyhow::bail!("the session ended during the turn"),
            Err(_) => anyhow::bail!("no answer within {}s", timeout.as_secs()),
        }
    }

    /// Hand a message to the turn that is running (or about to), without
    /// waiting for it to end: the CLI shows it to the model at its next
    /// step. False, with nothing written, when no turn of ours is under way
    /// or the session is gone; the message then needs a turn of its own.
    ///
    /// Written just as the turn ends, the CLI may take it up as a turn of its
    /// own, which comes out of `spontaneous` like any other.
    pub async fn steer(&self, text: &str) -> bool {
        self.reserve_steer() && self.write_steered(text).await
    }

    /// The first half of [`Self::steer`]: take a place in the running turn,
    /// or false when there is none. Once it is taken, that turn can't end
    /// before the message is taken up (or the session ends), so a caller
    /// can record the message as the turn's before writing it.
    pub fn reserve_steer(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        let ours = s.current.as_ref().is_some_and(|c| c.owner.is_some())
            || s.carried.is_some()
            || s.waiting.iter().any(Option::is_some);
        if s.ended || !ours {
            return false;
        }
        s.waiting.push_back(None);
        true
    }

    /// The second half of [`Self::steer`]: write the message whose place
    /// [`Self::reserve_steer`] took. On failure the session is stopped, so
    /// the turn it was meant for fails too.
    pub async fn write_steered(&self, text: &str) -> bool {
        if self.write(text).await.is_err() {
            self.stop();
            return false;
        }
        true
    }

    async fn write(&self, text: &str) -> std::io::Result<()> {
        let line = serde_json::json!({
            "type": "user",
            "message": { "role": "user", "content": text },
        })
        .to_string();
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    }

    pub fn ended(&self) -> bool {
        self.state.lock().unwrap().ended
    }

    /// A turn is running or waiting, or a background command is.
    pub fn busy(&self) -> bool {
        let s = self.state.lock().unwrap();
        !s.ended
            && (!s.waiting.is_empty()
                || s.current.is_some()
                || s.carried.is_some()
                || !s.background.is_empty())
    }

    /// Call `watch(before, after)` whenever the session's [`Activity`]
    /// changes, from now on. It runs under the session's lock, in order
    /// with the turns the session sends: keep it short and never call back
    /// into the session.
    pub fn watch(&self, watch: impl FnMut(Activity, Activity) + Send + 'static) {
        let mut s = self.state.lock().unwrap();
        s.seen = s.activity();
        s.watcher = Some(Box::new(watch));
    }

    /// Background commands still running.
    pub fn background(&self) -> usize {
        self.state.lock().unwrap().background.len()
    }

    /// Since the session last did anything.
    pub fn idle_for(&self) -> Duration {
        let s = self.state.lock().unwrap();
        s.last_activity.unwrap_or(self.started).elapsed()
    }

    /// End the process and everything it started.
    pub fn stop(&self) {
        if let Some(child) = self.child.lock().unwrap().take() {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // SAFETY: killpg takes plain integers and has no memory effects.
                unsafe {
                    libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                }
            }
            drop(child);
        }
        remove_files(&std::mem::take(&mut *self.files.lock().unwrap()));
        self.state.lock().unwrap().end();
    }
}

fn remove_files(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A stable key for a system prompt (FNV-1a: the same everywhere, unlike
/// `DefaultHasher`).
pub fn prompt_key(system_prompt: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in system_prompt.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn file_cmd(files: Vec<(PathBuf, String)>) -> LiveCommand {
        LiveCommand {
            program: "sh".into(),
            args: vec!["-c".into(), "cat >/dev/null".into()],
            env: vec![("PATH".into(), std::env::var_os("PATH").unwrap_or_default())],
            cwd: None,
            prompt_key: 1,
            mandate_hash: None,
            files,
        }
    }

    /// A session's own files exist (0600) only while it runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_sessions_files_live_as_long_as_it_does() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scope").join("wa1.json");
        let (tx, _rx) = mpsc::unbounded_channel();
        let session = LiveSession::spawn(&file_cmd(vec![(path.clone(), "{}".into())]), tx).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        session.stop();
        assert!(!path.exists());
    }

    /// A file it can't write keeps the session from starting at all, and
    /// leaves none of the others behind.
    #[tokio::test]
    async fn a_session_whose_file_cannot_be_written_does_not_start() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.json");
        // A regular file where the directory should be.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let bad = blocker.join("wa1.json");
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = LiveSession::spawn(
            &file_cmd(vec![(ok.clone(), "{}".into()), (bad, "{}".into())]),
            tx,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("writing"), "{err}");
        assert!(!ok.exists());
    }

    /// A fake CLI on the other end of the pipes: what it reads, and a way to
    /// print events.
    struct Fake {
        out: tokio::io::DuplexStream,
        input: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    }

    impl Fake {
        async fn say(&mut self, v: Value) {
            self.out
                .write_all(format!("{v}\n").as_bytes())
                .await
                .unwrap();
        }
        async fn read(&mut self) -> Value {
            let line = self.input.next_line().await.unwrap().unwrap();
            serde_json::from_str(&line).unwrap()
        }
        async fn echo(&mut self) {
            let msg = self.read().await;
            let mut echo = msg.clone();
            echo["isReplay"] = Value::Bool(true);
            self.say(echo).await;
        }
        async fn send(&mut self, room: &str) {
            self.say(serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": SEND_TOOL, "input": {"room_id": room, "text": "hi"}}
            ]}}))
            .await;
        }
        async fn result(&mut self, text: &str) {
            self.say(serde_json::json!({"type": "result", "subtype": "success", "result": text}))
                .await;
        }
    }

    fn session() -> (Arc<LiveSession>, Fake, mpsc::UnboundedReceiver<LiveTurn>) {
        let (ours_out, theirs_out) = duplex(1 << 16);
        let (ours_in, theirs_in) = duplex(1 << 16);
        let (tx, rx) = mpsc::unbounded_channel();
        let s = LiveSession::from_io(ours_out, ours_in, 1, None, tx);
        let fake = Fake {
            out: theirs_out,
            input: BufReader::new(theirs_in).lines(),
        };
        (s, fake, rx)
    }

    const T: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_turn_ends_with_its_result_and_knows_where_it_sent() {
        let (s, mut cli, _rx) = session();
        let turn = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("hello", T).await }
        });
        let msg = cli.read().await;
        assert_eq!(msg["message"]["content"], "hello");
        let mut echo = msg.clone();
        echo["isReplay"] = Value::Bool(true);
        cli.say(echo).await;
        cli.send("general").await;
        cli.result("done").await;
        let turn = turn.await.unwrap().unwrap();
        assert!(!turn.spontaneous);
        assert!(turn.answered("general"));
        assert!(!turn.answered("other"));
        assert_eq!(turn.result["result"], "done");
    }

    #[tokio::test]
    async fn a_turn_the_cli_starts_itself_is_spontaneous() {
        let (s, mut cli, mut rx) = session();
        cli.say(serde_json::json!({"type": "system", "subtype": "task_started", "task_id": "b1"}))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(s.background(), 1);
        assert!(s.busy());
        cli.say(serde_json::json!({"type": "system", "subtype": "task_notification", "task_id": "b1", "status": "completed"}))
            .await;
        cli.send("general").await;
        cli.result("FINISHED").await;
        let turn = tokio::time::timeout(T, rx.recv()).await.unwrap().unwrap();
        assert!(turn.spontaneous);
        assert!(turn.answered("general"));
        assert_eq!(s.background(), 0);
        assert!(!s.busy());
    }

    #[tokio::test]
    async fn our_message_after_a_spontaneous_turn_gets_its_own_result() {
        let (s, mut cli, mut rx) = session();
        // The CLI is in a turn of its own when our message is written.
        cli.say(serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "checking"}]}}))
            .await;
        let ours = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("second", T).await }
        });
        let msg = cli.read().await;
        cli.result("own turn").await;
        let mut echo = msg.clone();
        echo["isReplay"] = Value::Bool(true);
        cli.say(echo).await;
        cli.send("general").await;
        cli.result("ours").await;

        let own = tokio::time::timeout(T, rx.recv()).await.unwrap().unwrap();
        assert!(own.spontaneous);
        assert!(!own.answered("general"));
        let ours = ours.await.unwrap().unwrap();
        assert_eq!(ours.result["result"], "ours");
        assert!(ours.answered("general"));
    }

    #[tokio::test]
    async fn a_session_that_ends_fails_the_turn_waiting_on_it() {
        let (s, mut cli, _rx) = session();
        let turn = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("hello", T).await }
        });
        cli.echo().await;
        drop(cli);
        assert!(turn.await.unwrap().is_err());
        assert!(s.ended());
        assert!(s.turn("again", T).await.is_err());
    }

    #[tokio::test]
    async fn a_turn_that_takes_too_long_times_out() {
        let (s, mut cli, _rx) = session();
        let turn = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("hello", Duration::from_millis(100)).await }
        });
        cli.echo().await;
        let err = turn.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("no answer"), "{err}");
    }

    #[tokio::test]
    async fn a_session_whose_pipe_is_gone_ends_instead_of_holding_a_slot() {
        let (ours_out, _theirs_out) = duplex(64);
        let (ours_in, theirs_in) = duplex(64);
        drop(theirs_in);
        let (tx, _rx) = mpsc::unbounded_channel();
        let s = LiveSession::from_io(ours_out, ours_in, 1, None, tx);
        assert!(s.turn("hello", T).await.is_err());
        assert!(s.ended());
        assert!(!s.busy());
    }

    #[tokio::test]
    async fn a_steered_message_joins_the_running_turn() {
        let (s, mut cli, mut rx) = session();
        // Nothing of ours is running: nothing to steer into.
        assert!(!s.steer("early").await);

        let turn = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("first", T).await }
        });
        cli.echo().await;
        cli.say(
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "Bash", "input": {"command": "sleep 1"}}
            ]}}),
        )
        .await;
        assert!(s.steer("second").await);
        // The CLI takes it up after the tool call, in the same turn.
        let steered = cli.read().await;
        assert_eq!(steered["message"]["content"], "second");
        let mut echo = steered.clone();
        echo["isReplay"] = Value::Bool(true);
        cli.say(echo).await;
        cli.send("r1").await;
        cli.result("done").await;

        let t = turn.await.unwrap().unwrap();
        assert!(!t.spontaneous);
        assert_eq!(t.sent_to, vec!["r1".to_string()]);
        assert!(!s.busy());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_message_steered_as_the_turn_ends_carries_the_turn_into_the_next() {
        let (s, mut cli, mut rx) = session();
        let turn = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("first", T).await }
        });
        cli.echo().await;
        assert!(s.steer("second").await);
        let steered = cli.read().await;
        // The model was already writing its answer: the turn ends first...
        cli.send("r1").await;
        cli.result("done").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !turn.is_finished(),
            "the turn waits for the steered message"
        );
        assert!(s.busy());
        // ...and the CLI runs the message as the next one.
        let mut echo = steered.clone();
        echo["isReplay"] = Value::Bool(true);
        cli.say(echo).await;
        cli.send("r2").await;
        cli.result("second done").await;
        let t = turn.await.unwrap().unwrap();
        assert!(!t.spontaneous);
        assert_eq!(t.result["result"], "second done");
        assert_eq!(t.sent_to, vec!["r1".to_string(), "r2".to_string()]);
        assert!(rx.try_recv().is_err(), "nothing spontaneous");
        assert!(!s.busy());
        // And our next turn still gets its own result.
        let next = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("third", T).await }
        });
        cli.echo().await;
        cli.result("third done").await;
        let t = next.await.unwrap().unwrap();
        assert_eq!(t.result["result"], "third done");
    }

    #[tokio::test]
    async fn a_carried_turn_fails_when_the_session_ends() {
        let (s, mut cli, _rx) = session();
        let turn = tokio::spawn({
            let s = Arc::clone(&s);
            async move { s.turn("first", T).await }
        });
        cli.echo().await;
        assert!(s.steer("second").await);
        cli.read().await;
        cli.result("done").await;
        drop(cli);
        assert!(turn.await.unwrap().is_err());
    }

    #[test]
    fn the_prompt_key_is_fixed_fnv() {
        assert_eq!(prompt_key(""), 0xcbf2_9ce4_8422_2325);
        assert_ne!(prompt_key("a"), prompt_key("b"));
    }

    #[test]
    fn lines_that_are_not_events_are_ignored() {
        assert_eq!(parse_line("not json"), vec![Event::Ignore]);
        assert_eq!(
            parse_line(r#"{"type":"system","subtype":"init"}"#),
            vec![Event::Ignore]
        );
        assert_eq!(
            parse_line(r#"{"type":"user","isReplay":true,"message":{"content":"x"}}"#),
            vec![Event::Echo]
        );
    }
}
