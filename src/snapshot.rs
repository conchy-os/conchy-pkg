//! Btrfs Snapper orchestration and flat-subvolume (`@` / `@snapshots`) rollback support.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::runner::{CommandRunner, run_checked};
use crate::validate_snapshot_restore_path;

/// Metadata for a Snapper root snapshot parsed from `snapper --jsonout list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub number: u64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "pre-number")]
    pub pre_number: Option<u64>,
    pub date: String,
    pub user: String,
    pub cleanup: String,
    pub description: String,
}

#[derive(Debug, Deserialize)]
struct SnapperListJson {
    root: Vec<SnapshotInfo>,
}

/// Manages Snapper lifecycle, diffing, single-file restore, and `@` Btrfs rollback.
pub struct SnapperManager<'a> {
    pub runner: &'a dyn CommandRunner,
    pub root: PathBuf,
}

impl<'a> SnapperManager<'a> {
    pub fn is_configured(&self) -> bool {
        self.runner.which("snapper")
            && self
                .runner
                .path_exists(&self.root.join("etc/snapper/configs/root").to_string_lossy())
    }

    pub fn list(&self) -> Result<Vec<SnapshotInfo>> {
        let out = run_checked(
            self.runner,
            "snapper",
            &["--no-dbus", "-c", "root", "--jsonout", "list"],
        )?;
        let parsed: SnapperListJson = serde_json::from_str(&out.stdout)
            .context("failed to parse snapper --jsonout list output")?;
        Ok(parsed.root)
    }

    pub fn create(
        &self,
        snap_type: &str,
        description: &str,
        pre_number: Option<u64>,
    ) -> Result<u64> {
        let mut args = vec![
            "--no-dbus",
            "-c",
            "root",
            "create",
            "--print-number",
            "--type",
            snap_type,
            "--description",
            description,
        ];
        let pre_str = pre_number.map(|n| n.to_string());
        if let Some(ref p) = pre_str {
            args.push("--pre-number");
            args.push(p.as_str());
        }
        let out = run_checked(self.runner, "snapper", &args)?;
        let id: u64 =
            out.stdout.trim().parse().with_context(|| {
                format!("unexpected snapper snapshot id '{}'", out.stdout.trim())
            })?;
        self.sync_boot_menu();
        Ok(id)
    }

    pub fn status(&self, from: u64, to: u64) -> Result<String> {
        let range = format!("{from}..{to}");
        let out = run_checked(
            self.runner,
            "snapper",
            &["--no-dbus", "-c", "root", "status", &range],
        )?;
        Ok(out.stdout)
    }

    /// Restores a single relative file path from `snapshot` into live `self.root` safely.
    pub fn restore_file(&self, snapshot: u64, rel_path: &str) -> Result<PathBuf> {
        let rel = validate_snapshot_restore_path(rel_path)?;
        let src = self
            .root
            .join(".snapshots")
            .join(snapshot.to_string())
            .join("snapshot")
            .join(&rel);
        if !src.exists() {
            bail!("snapshot file does not exist: {}", src.display());
        }
        let dst = self.root.join(&rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst)
            .with_context(|| format!("failed to copy {} -> {}", src.display(), dst.display()))?;
        Ok(dst)
    }

    pub fn delete(&self, snapshot: u64) -> Result<()> {
        if snapshot == 0 {
            bail!("cannot delete active root subvolume #0");
        }
        let id = snapshot.to_string();
        run_checked(
            self.runner,
            "snapper",
            &["--no-dbus", "-c", "root", "delete", &id],
        )?;
        self.sync_boot_menu();
        Ok(())
    }

    /// Performs a safe rollback onto `@` in flat `@` + `@snapshots` Btrfs layout.
    pub fn rollback_to(&self, snapshot: u64) -> Result<String> {
        if snapshot == 0 {
            bail!("cannot rollback to snapshot 0");
        }
        let source_snap = self
            .root
            .join(".snapshots")
            .join(snapshot.to_string())
            .join("snapshot");
        if !source_snap.exists() && !self.runner.path_exists(&source_snap.to_string_lossy()) {
            bail!(
                "snapshot #{snapshot} not found at {}",
                source_snap.display()
            );
        }

        // Always record a safety backup snapshot of current live root when possible.
        let _ = self.create("single", &format!("pre-rollback to #{snapshot}"), None);

        // Locate underlying Btrfs block device holding `/` via `findmnt` and mount subvolid=5.
        let src_dev = self.resolve_root_btrfs_device()?;
        let mnt_dir = self.root.join("run/conchy-btrfs-rollback");
        fs::create_dir_all(&mnt_dir)?;

        let mnt_str = mnt_dir.to_string_lossy().into_owned();
        run_checked(
            self.runner,
            "mount",
            &["-o", "subvolid=5", &src_dev, &mnt_str],
        )?;

        let res = self.swap_at_subvolume(&mnt_dir, snapshot);
        let _ = self.runner.run("umount", &[&mnt_str], &[]);
        let _ = fs::remove_dir(&mnt_dir);
        res?;
        self.sync_boot_menu();
        Ok(format!(
            "Rolled back @ to snapshot #{snapshot}; reboot to enter restored root."
        ))
    }

    fn resolve_root_btrfs_device(&self) -> Result<String> {
        for target in ["/.snapshots", "/", "/home", "/var/log"] {
            if let Ok(out) = self
                .runner
                .run("findmnt", &["-n", "-o", "FSTYPE,SOURCE", target], &[])
                && out.status == 0
            {
                let mut parts = out.stdout.split_whitespace();
                let fstype = parts.next().unwrap_or("");
                let raw_src = parts.next().unwrap_or("");
                if fstype == "btrfs" {
                    let dev = raw_src.split('[').next().unwrap_or(raw_src).trim();
                    if dev.starts_with('/') {
                        return Ok(dev.to_string());
                    }
                }
            }
        }
        bail!("unable to determine Btrfs root device from findmnt");
    }

    fn swap_at_subvolume(&self, top_mnt: &Path, snapshot: u64) -> Result<()> {
        let current_at = top_mnt.join("@");
        let backup_at = top_mnt.join(format!(
            "@broken-{}",
            chrono::Utc::now().format("%Y%m%d%H%M%S")
        ));
        let target_snap = top_mnt
            .join("@snapshots")
            .join(snapshot.to_string())
            .join("snapshot");

        if current_at.exists() {
            fs::rename(&current_at, &backup_at).with_context(|| {
                format!(
                    "failed to move {} -> {}",
                    current_at.display(),
                    backup_at.display()
                )
            })?;
        }
        run_checked(
            self.runner,
            "btrfs",
            &[
                "subvolume",
                "snapshot",
                &target_snap.to_string_lossy(),
                &current_at.to_string_lossy(),
            ],
        )?;
        for mp in [".snapshots", "home", "var/log", "var/cache", "swap"] {
            let _ = fs::create_dir_all(current_at.join(mp));
        }
        if backup_at.exists() {
            let _ = self.runner.run(
                "btrfs",
                &["subvolume", "delete", &backup_at.to_string_lossy()],
                &[],
            );
        }
        Ok(())
    }

    fn sync_boot_menu(&self) {
        if self.runner.which("conchy-snap-boot") {
            let _ = self.runner.run("conchy-snap-boot", &["sync"], &[]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{CmdOutput, CommandRunner};

    struct OverlayMockRunner;

    impl CommandRunner for OverlayMockRunner {
        fn which(&self, _program: &str) -> bool {
            true
        }

        fn run(&self, program: &str, args: &[&str], _env: &[(&str, &str)]) -> Result<CmdOutput> {
            assert_eq!(program, "findmnt");
            let stdout = match args.last().copied() {
                Some("/.snapshots") => "btrfs /dev/mapper/cryptroot[@snapshots]\n",
                Some("/") => "overlay overlay\n",
                _ => "",
            };
            Ok(CmdOutput {
                status: 0,
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn resolves_btrfs_device_when_root_is_overlayfs() {
        let mgr = SnapperManager {
            runner: &OverlayMockRunner,
            root: PathBuf::from("/"),
        };
        assert_eq!(
            mgr.resolve_root_btrfs_device().unwrap(),
            "/dev/mapper/cryptroot"
        );
    }
}
