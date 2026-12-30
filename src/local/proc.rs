//! Child processes the local service starts for itself (secret-tool,
//! launchctl, schtasks, the login shell): never without a deadline, and on
//! Windows never with a console window (durian M4, L13).

use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long a helper command may take before it is killed.
pub const HELPER_TIMEOUT: Duration = Duration::from_secs(10);

/// No console window for a child of the (windowless) service on Windows.
pub fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Same for a tokio command.
pub fn no_window_async(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Start `cmd` as the leader of a new session, with no controlling
/// terminal: its process group id is its pid, so `killpg` reaches it and
/// what it started, and no terminal stops it for reading (round 4 M3).
pub fn new_session(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd
}

/// Run `cmd` with `input` on stdin; killed after `timeout`, the deadline
/// covering the output too: a helper (a login shell's profile) that leaves
/// a background process holding stdout open does not hang the caller
/// (round 3 L5). The child leads its own session (`setsid`), killed whole:
/// not merely its own process group, which under a terminal is a
/// background group, so an interactive `$SHELL -lic` stops on SIGTTIN
/// (round 4 M3).
pub fn output_timeout(
    cmd: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> anyhow::Result<Output> {
    no_window(cmd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    new_session(cmd);
    let mut child = cmd.spawn()?;
    // Waited for here, so the stop sweep leaves it alone (round 5 L8).
    let _owned = crate::harness::OwnedPid::new(child.id());
    let kill = |child: &mut std::process::Child| {
        #[cfg(unix)]
        // SAFETY: killpg takes plain integers.
        unsafe {
            libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    };
    if let Some(input) = input {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input)?;
        }
    }
    // Each pipe read on its own thread; the result waits with a deadline.
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let out_rx = reader(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err_rx = reader(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() >= timeout {
            kill(&mut child);
            anyhow::bail!("timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let left = |start: Instant| timeout.saturating_sub(start.elapsed());
    let (Ok(stdout), Ok(stderr)) = (
        out_rx.recv_timeout(left(start)),
        err_rx.recv_timeout(left(start)),
    ) else {
        kill(&mut child);
        anyhow::bail!(
            "output still open after {}s (a process it started holds it)",
            timeout.as_secs()
        );
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_hung_helper_is_killed() {
        let t = Instant::now();
        let r = output_timeout(
            Command::new("sleep").arg("5"),
            None,
            Duration::from_millis(200),
        );
        assert!(r.is_err());
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_background_process_holding_stdout_does_not_hang_it() {
        let t = Instant::now();
        let r = output_timeout(
            Command::new("sh").args(["-c", "sleep 5 & echo hi"]),
            None,
            Duration::from_millis(500),
        );
        assert!(r.is_err());
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    /// round 4 M3: the helper leads its own session, so a terminal's job
    /// control (SIGTTIN on an interactive shell) never stops it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_helper_leads_its_own_session() {
        let out = output_timeout(
            Command::new("sh").args(["-c", "echo $$; cut -d' ' -f6 /proc/$$/stat"]),
            None,
            HELPER_TIMEOUT,
        )
        .unwrap();
        let s = String::from_utf8_lossy(&out.stdout);
        let mut l = s.lines();
        assert_eq!(l.next(), l.next(), "pid and session id");
    }

    #[test]
    fn stdin_and_stdout_go_through() {
        let out = output_timeout(&mut Command::new("cat"), Some(b"abc"), HELPER_TIMEOUT).unwrap();
        assert_eq!(out.stdout, b"abc");
    }
}
