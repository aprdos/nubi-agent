//! The OS-auth gate before widening what a local agent may do (X4, v6 low
//! (a)): raised by this binary, not by the desktop app, so a process that
//! calls `nubi-agent service set` cannot skip it.
//!
//! - macOS: LocalAuthentication `deviceOwnerAuthentication` (Touch ID or the
//!   login password).
//! - Linux / Windows: the person types the agent's name, on a terminal
//!   (round 3 M4: `echo <name> | ... set` is refused). Weaker still: a
//!   process of the same user can open a pseudo-terminal and type it.
//!   Stated in the PR, the README and `status`.

/// Ask the person at the laptop to confirm `reason` for agent `name`.
pub fn confirm(name: &str, reason: &str) -> anyhow::Result<()> {
    confirm_native(name, reason)
}

#[cfg(target_os = "macos")]
fn confirm_native(_name: &str, reason: &str) -> anyhow::Result<()> {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LAContext, LAPolicy};

    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let reply = RcBlock::new(move |ok: Bool, _err: *mut NSError| {
        let _ = tx.send(ok.as_bool());
    });
    let reason = NSString::from_str(reason);
    // SAFETY: a fresh context, a valid NSString and a 'static block; the
    // reply runs on a framework queue and only sends on a channel.
    let ctx = unsafe {
        let ctx = LAContext::new();
        ctx.evaluatePolicy_localizedReason_reply(
            LAPolicy::DeviceOwnerAuthentication,
            &reason,
            &reply,
        );
        ctx
    };
    let r = rx.recv_timeout(std::time::Duration::from_secs(120));
    // The context lives until the reply came (round 3 L12): dropping it
    // while Touch ID runs may cancel the prompt.
    drop(ctx);
    match r {
        Ok(true) => Ok(()),
        Ok(false) => anyhow::bail!("not confirmed (cancelled or failed)"),
        Err(_) => anyhow::bail!("not confirmed (timed out)"),
    }
}

#[cfg(not(target_os = "macos"))]
fn confirm_native(name: &str, reason: &str) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "not confirmed: widening needs the agent's name typed on a terminal, not piped in"
        );
    }
    eprintln!("{reason}\nType the agent's name ({name}) to confirm (2 min):");
    // Bounded like Touch ID (round 5 L10): a prompt nobody answers must not
    // hold the settings lock forever.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let r = std::io::stdin().read_line(&mut line).map(|_| line);
        let _ = tx.send(r);
    });
    match rx.recv_timeout(std::time::Duration::from_secs(120)) {
        Ok(Ok(line)) => typed_matches(name, &line),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => anyhow::bail!("not confirmed (timed out)"),
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn typed_matches(name: &str, typed: &str) -> anyhow::Result<()> {
    if typed.trim() == name {
        Ok(())
    } else {
        anyhow::bail!("not confirmed: the name did not match")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_typed_name_must_match_exactly() {
        assert!(typed_matches("laptop", "laptop\n").is_ok());
        assert!(typed_matches("laptop", "yes\n").is_err());
        assert!(typed_matches("laptop", "").is_err());
    }
}
