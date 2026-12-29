//! Child processes the local service starts for itself (secret-tool,
//! launchctl, schtasks, the login shell): never without a deadline, and on
//! Windows never with a console window (durian M4, L13).

use std::io::Write;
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

/// Run `cmd` with `input` on stdin; killed after `timeout`. Output is small
/// (a secret, a PATH), so reading it after exit cannot fill a pipe first.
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
    let mut child = cmd.spawn()?;
    if let Some(input) = input {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input)?;
        }
    }
    let start = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return Ok(child.wait_with_output()?);
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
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
    fn stdin_and_stdout_go_through() {
        let out = output_timeout(&mut Command::new("cat"), Some(b"abc"), HELPER_TIMEOUT).unwrap();
        assert_eq!(out.stdout, b"abc");
    }
}
