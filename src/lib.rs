//! Unified package update abstraction, snapshot coordinator, and polkit helper core.

pub mod backends;
pub mod news;
pub mod runner;
pub mod snapshot;

use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Category of update entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateKind {
    Repo,
    Aur,
    Flatpak,
    LocalDev,
    Firmware,
}

/// One pending package/firmware update discovered by a backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageUpdate {
    pub backend: String,
    pub name: String,
    pub from: String,
    pub to: String,
    pub size_bytes: u64,
    pub kind: UpdateKind,
}

/// Structured progress event streamed by upgrade operations and `conchy-pkg-helper`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub stage: String,
    pub percent: Option<u8>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

/// Summary of an individual backend upgrade pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpgradeOutcome {
    pub backend: String,
    pub updated_packages: Vec<String>,
    pub reboot_hint_packages: Vec<String>,
}

/// Full report returned by `conchy-update --check --json` or completed update run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateRunReport {
    pub check_only: bool,
    pub active_backends: Vec<String>,
    pub updates: Vec<PackageUpdate>,
    #[serde(default)]
    pub unread_news: Vec<news::NewsItem>,
    #[serde(default)]
    pub news_action_required: bool,
    pub pre_snapshot: Option<u64>,
    pub post_snapshot: Option<u64>,
    pub upgraded: Vec<UpgradeOutcome>,
    pub migrations_run: bool,
    pub system_applied: bool,
    pub reboot_recommended: bool,
    pub reboot_reasons: Vec<String>,
}

/// Validates a package identifier strictly against flag injection or shell metacharacters.
pub fn validate_pkg_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('-') || name.len() > 160 {
        bail!("invalid package name '{name}'");
    }
    let valid = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '_' | '-' | ':' | '/'));
    if !valid || name.contains("..") {
        bail!("disallowed characters in package identifier '{name}'");
    }
    Ok(())
}

/// Validates a backend identifier against known backends.
pub fn validate_backend_id(id: &str) -> Result<()> {
    match id {
        "xbps" | "pacman" | "paru" | "flatpak-system" | "flatpak-user" | "xbps-src" | "fwupd" => {
            Ok(())
        }
        other => bail!("unknown package backend '{other}'"),
    }
}

/// Validates a relative path for `snapshot-restore` so path traversal is impossible.
pub fn validate_snapshot_restore_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') {
        bail!("empty or invalid restore path");
    }
    let p = Path::new(trimmed);
    for c in p.components() {
        match c {
            std::path::Component::Normal(_) => {}
            _ => bail!("path traversal not allowed in '{raw}'"),
        }
    }
    Ok(trimmed.to_string())
}

/// Returns `true` when upgrading `pkg_name` warrants recommending a reboot.
pub fn triggers_reboot_hint(pkg_name: &str) -> bool {
    let lower = pkg_name.to_ascii_lowercase();
    lower == "linux"
        || lower.starts_with("linux6.")
        || lower.starts_with("linux-")
        || lower == "glibc"
        || lower == "mesa"
        || lower.starts_with("mesa-")
        || lower == "conchy-wm"
        || lower == "xbps"
}

/// Common interface across all package and firmware backends.
pub trait Backend: Send + Sync {
    fn id(&self) -> &'static str;
    fn available(&self) -> bool;
    fn needs_root(&self) -> bool;
    fn refresh(&self) -> Result<()>;
    fn updates(&self) -> Result<Vec<PackageUpdate>>;
    fn upgrade(
        &self,
        selection: Option<&[String]>,
        emit: &mut dyn FnMut(ProgressEvent),
    ) -> Result<UpgradeOutcome>;
}
