//! Where a local agent keeps its secret: the token, where it connects, its
//! owner and the hash of its security settings (H4, X4). nubi-agent writes
//! and reads it itself, so on macOS the item's ACL names this binary and no
//! other process reads it without an OS prompt.
//!
//! - macOS: login keychain (Security framework), and nothing else: a
//!   service.json naming the file backend is refused there (round 3 M1),
//!   so same-user code cannot swap in a secret file of its own to skip
//!   Touch ID.
//! - Linux: Secret Service through `secret-tool` (secret on stdin), else a
//!   0600 file outside every work folder, with a warning in `status`.
//! - Windows (P3): the 0600-equivalent file for now.
//!
//! `NUBI_AGENT_SECRET_DIR` forces the file backend into that folder (tests).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const SERVICE: &str = "chat.nubi.agent";

/// The keychain item's contents.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Secret {
    pub token: String,
    pub url: String,
    pub mcp_url: String,
    pub agent_id: String,
    pub space: String,
    pub owner: String,
    /// sha256 of the security settings in service.json (see
    /// [`super::config::ServiceConfig::security_hash`]).
    pub settings_hash: String,
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secret")
            .field("token", &"<redacted>")
            .field("url", &self.url)
            .field("agent_id", &self.agent_id)
            .field("owner", &self.owner)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Keychain,
    SecretService,
    File,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Keychain => "keychain",
            Backend::SecretService => "secret_service",
            Backend::File => "file",
        }
    }
}

/// Tests only (durian L12): a release build never honours the override,
/// so nothing outside can push the token into a plaintext file.
fn forced_dir() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os("NUBI_AGENT_SECRET_DIR").map(PathBuf::from)
    } else {
        None
    }
}

/// The fallback file for agent `name`.
pub fn fallback_path(name: &str) -> PathBuf {
    if let Some(d) = forced_dir() {
        return d.join(format!("agent-{name}.secret"));
    }
    super::config::state_root().join(format!("agent-{name}.secret"))
}

/// Where [`store`] puts a secret first on this OS.
pub fn preferred() -> Backend {
    if forced_dir().is_some() {
        Backend::File
    } else if cfg!(target_os = "macos") {
        Backend::Keychain
    } else if cfg!(target_os = "linux") {
        Backend::SecretService
    } else {
        Backend::File
    }
}

/// Store the secret; returns where it went.
pub fn store(name: &str, secret: &Secret) -> anyhow::Result<Backend> {
    let json = serde_json::to_string(secret)?;
    if forced_dir().is_none() {
        if let Some(backend) = store_native(name, &json)? {
            return Ok(backend);
        }
    }
    crate::harness::write_private(&fallback_path(name), &json)?;
    Ok(Backend::File)
}

#[cfg(target_os = "macos")]
fn store_native(name: &str, json: &str) -> anyhow::Result<Option<Backend>> {
    // Delete, then add (round 3 M1): an update keeps the existing item's
    // ACL, which may name another program; a new item trusts this binary.
    let _ = security_framework::passwords::delete_generic_password(SERVICE, name);
    security_framework::passwords::set_generic_password(SERVICE, name, json.as_bytes())?;
    let _ = std::fs::remove_file(fallback_path(name));
    Ok(Some(Backend::Keychain))
}

#[cfg(target_os = "linux")]
fn store_native(name: &str, json: &str) -> anyhow::Result<Option<Backend>> {
    match secret_tool_store(name, json) {
        Ok(()) => {
            let _ = std::fs::remove_file(fallback_path(name));
            Ok(Some(Backend::SecretService))
        }
        Err(e) => {
            eprintln!(
                "[nubi-agent] Secret Service unavailable ({e}); keeping the token in a 0600 file"
            );
            Ok(None)
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn store_native(_name: &str, _json: &str) -> anyhow::Result<Option<Backend>> {
    Ok(None)
}

/// Read the secret from `backend`.
pub fn load(name: &str, backend: Backend) -> anyhow::Result<Secret> {
    // macOS: only the Keychain (round 3 M1). Tests force the file.
    if cfg!(target_os = "macos") && backend != Backend::Keychain && forced_dir().is_none() {
        anyhow::bail!(
            "secret backend {} is refused on macOS (Keychain only)",
            backend.as_str()
        );
    }
    let raw = match backend {
        Backend::File => std::fs::read_to_string(fallback_path(name))?,
        #[cfg(target_os = "macos")]
        Backend::Keychain => String::from_utf8(
            security_framework::passwords::get_generic_password(SERVICE, name)?,
        )?,
        #[cfg(target_os = "linux")]
        Backend::SecretService => secret_tool_lookup(name)?,
        #[allow(unreachable_patterns)]
        _ => anyhow::bail!("secret backend {} is not available here", backend.as_str()),
    };
    Ok(serde_json::from_str(raw.trim())?)
}

/// Remove the secret wherever it is.
pub fn delete(name: &str) {
    let _ = std::fs::remove_file(fallback_path(name));
    if forced_dir().is_some() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = security_framework::passwords::delete_generic_password(SERVICE, name);
    }
    #[cfg(target_os = "linux")]
    {
        let _ = super::proc::output_timeout(
            std::process::Command::new("secret-tool")
                .args(["clear", "service", SERVICE, "account", name]),
            None,
            super::proc::HELPER_TIMEOUT,
        );
    }
}

#[cfg(target_os = "linux")]
fn secret_tool_store(name: &str, json: &str) -> anyhow::Result<()> {
    // A keyring still locked at login must not hang install or the service
    // (durian M4): killed after a deadline, the caller's retry takes over.
    let out = super::proc::output_timeout(
        std::process::Command::new("secret-tool").args([
            "store",
            "--label",
            &format!("nubi agent {name}"),
            "service",
            SERVICE,
            "account",
            name,
        ]),
        Some(json.as_bytes()),
        super::proc::HELPER_TIMEOUT,
    )?;
    if !out.status.success() {
        anyhow::bail!(
            "secret-tool store failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn secret_tool_lookup(name: &str) -> anyhow::Result<String> {
    let out = super::proc::output_timeout(
        std::process::Command::new("secret-tool")
            .args(["lookup", "service", SERVICE, "account", name]),
        None,
        super::proc::HELPER_TIMEOUT,
    )?;
    if !out.status.success() || out.stdout.is_empty() {
        anyhow::bail!("Secret Service has no item for {name} (locked or missing)");
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// [`load`] off the async workers, with a deadline.
pub async fn load_async(name: &str, backend: Backend) -> anyhow::Result<Secret> {
    let n = name.to_string();
    match tokio::time::timeout(
        super::proc::HELPER_TIMEOUT + std::time::Duration::from_secs(2),
        tokio::task::spawn_blocking(move || load(&n, backend)),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => anyhow::bail!("keychain read failed: {e}"),
        Err(_) => anyhow::bail!("keychain read timed out"),
    }
}

/// Whether a generic-password item for `service` exists, without reading
/// its data: an attribute-only query never raises a keychain prompt.
/// None where there is no keychain to ask.
#[cfg(target_os = "macos")]
pub fn item_exists(service: &str) -> Option<bool> {
    use security_framework::item::{ItemClass, ItemSearchOptions};
    let found = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(service)
        .load_attributes(true)
        .limit(1)
        .search();
    Some(found.map(|r| !r.is_empty()).unwrap_or(false))
}

/// Whether a generic-password item exists: no keychain to ask here.
#[cfg(not(target_os = "macos"))]
pub fn item_exists(_service: &str) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_the_token() {
        let s = Secret {
            token: "nubi_SECRET".into(),
            url: "u".into(),
            mcp_url: "m".into(),
            agent_id: "a".into(),
            space: "s".into(),
            owner: "o".into(),
            settings_hash: "h".into(),
        };
        assert!(!format!("{s:?}").contains("nubi_SECRET"));
    }
}
