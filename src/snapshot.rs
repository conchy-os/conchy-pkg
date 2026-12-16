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

#[derive(Debug, PartialEq, Eq)]
enum VersionToken<'a> {
    Num(u64),
    Text(&'a str),
}

fn tokenize_version(s: &str) -> Vec<VersionToken<'_>> {
    let mut tokens = Vec::new();
    for seg in s.split(['.', '_', '-']).filter(|p| !p.is_empty()) {
        let bytes = seg.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let is_digit = bytes[i].is_ascii_digit();
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() == is_digit {
                i += 1;
            }
            let part = &seg[start..i];
            if is_digit {
                if let Ok(n) = part.parse::<u64>() {
                    tokens.push(VersionToken::Num(n));
                } else {
                    tokens.push(VersionToken::Text(part));
                }
            } else {
                tokens.push(VersionToken::Text(part));
            }
        }
    }
    tokens
}

/// Compares two kernel version strings using numeric segment awareness
/// (e.g. `6.9.0_1 < 6.18.0_1 < 7.3.0_1`).
pub fn compare_kernel_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let ta = tokenize_version(a);
    let tb = tokenize_version(b);
    for (xa, xb) in ta.iter().zip(tb.iter()) {
        let ord = match (xa, xb) {
            (VersionToken::Num(na), VersionToken::Num(nb)) => na.cmp(nb),
            (VersionToken::Text(sa), VersionToken::Text(sb)) => sa.cmp(sb),
            (VersionToken::Text(_), VersionToken::Num(_)) => Ordering::Less,
            (VersionToken::Num(_), VersionToken::Text(_)) => Ordering::Greater,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    ta.len().cmp(&tb.len()).then_with(|| a.cmp(b))
}

/// Detects the highest kernel version installed in a snapshot's `/lib/modules`
/// (falling back to `/boot/vmlinuz-*` if `/lib/modules` is absent).
pub fn detect_snapshot_kernel(snapshot_root: &Path) -> Option<String> {
    let modules_dir = snapshot_root.join("lib/modules");
    if let Ok(entries) = fs::read_dir(&modules_dir) {
        let mut versions: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str().map(ToOwned::to_owned))
            .collect();
        versions.sort_by(|a, b| compare_kernel_versions(a, b));
        if let Some(latest) = versions.pop() {
            return Some(latest);
        }
    }

    let boot_dir = snapshot_root.join("boot");
    if let Ok(entries) = fs::read_dir(&boot_dir) {
        let mut versions: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_file())
            .filter_map(|e| {
                let name = e.file_name();
                let kver = name.to_str()?.strip_prefix("vmlinuz-")?;
                boot_dir
                    .join(format!("initramfs-{kver}.img"))
                    .is_file()
                    .then(|| kver.to_string())
            })
            .collect();
        versions.sort_by(|a, b| compare_kernel_versions(a, b));
        if let Some(latest) = versions.pop() {
            return Some(latest);
        }
    }

    None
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

        let snap_kver = detect_snapshot_kernel(&source_snap);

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
        let deferred_broken = res?;

        if let Some(ref kver) = snap_kver
            && let Err(err) = self.restore_boot_kernel_if_missing(kver)
        {
            eprintln!("conchy-pkg: warning: failed to restore kernel {kver} into /boot: {err}");
        }

        self.sync_boot_menu_with_kernel(snap_kver.as_deref());

        let mut msg = format!("Rolled back @ to snapshot #{snapshot}");
        if let Some(ref kver) = snap_kver {
            msg.push_str(&format!(" (kernel {kver})"));
        }
        msg.push_str("; reboot to enter restored root.");
        if let Some(broken_name) = deferred_broken {
            msg.push_str(&format!(
                " Previous root {broken_name} is still mounted and will be cleaned up automatically after reboot by `conchy-snap-boot sync`."
            ));
        }
        Ok(msg)
    }

    /// Ensures `/boot/vmlinuz-<kver>` and `/boot/initramfs-<kver>.img` exist by restoring
    /// missing files from `/boot/conchy-kernels/<kver>/{vmlinuz,initramfs.img}`.
    pub fn restore_boot_kernel_if_missing(&self, kver: &str) -> Result<bool> {
        let boot_dir = self.root.join("boot");
        let cache_dir = boot_dir.join("conchy-kernels").join(kver);
        let dst_vmlinuz = boot_dir.join(format!("vmlinuz-{kver}"));
        let dst_initramfs = boot_dir.join(format!("initramfs-{kver}.img"));
        let mut restored = false;

        if !dst_vmlinuz.exists() {
            let src_vmlinuz = cache_dir.join("vmlinuz");
            if src_vmlinuz.is_file() {
                fs::create_dir_all(&boot_dir)?;
                fs::copy(&src_vmlinuz, &dst_vmlinuz).with_context(|| {
                    format!(
                        "failed to restore {} -> {}",
                        src_vmlinuz.display(),
                        dst_vmlinuz.display()
                    )
                })?;
                restored = true;
            } else {
                eprintln!(
                    "conchy-pkg: warning: {} is missing and not found in {}",
                    dst_vmlinuz.display(),
                    src_vmlinuz.display()
                );
            }
        }

        if !dst_initramfs.exists() {
            let src_initramfs = cache_dir.join("initramfs.img");
            if src_initramfs.is_file() {
                fs::create_dir_all(&boot_dir)?;
                fs::copy(&src_initramfs, &dst_initramfs).with_context(|| {
                    format!(
                        "failed to restore {} -> {}",
                        src_initramfs.display(),
                        dst_initramfs.display()
                    )
                })?;
                restored = true;
            } else {
                eprintln!(
                    "conchy-pkg: warning: {} is missing and not found in {}",
                    dst_initramfs.display(),
                    src_initramfs.display()
                );
            }
        }

        Ok(restored)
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

    fn swap_at_subvolume(&self, top_mnt: &Path, snapshot: u64) -> Result<Option<String>> {
        let current_at = top_mnt.join("@");
        let backup_name = format!("@broken-{}", chrono::Utc::now().format("%Y%m%d%H%M%S"));
        let backup_at = top_mnt.join(&backup_name);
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
            match self.runner.run(
                "btrfs",
                &["subvolume", "delete", &backup_at.to_string_lossy()],
                &[],
            ) {
                Ok(out) if out.status == 0 => return Ok(None),
                Ok(out) => {
                    eprintln!(
                        "conchy-pkg: {} could not be deleted immediately because it is still mounted as / ({}); it will be cleaned up automatically after reboot by `conchy-snap-boot sync`.",
                        backup_name,
                        out.stderr.trim()
                    );
                    return Ok(Some(backup_name));
                }
                Err(err) => {
                    eprintln!(
                        "conchy-pkg: {} could not be deleted immediately ({err}); it will be cleaned up automatically after reboot by `conchy-snap-boot sync`.",
                        backup_name
                    );
                    return Ok(Some(backup_name));
                }
            }
        }
        Ok(None)
    }

    fn sync_boot_menu(&self) {
        self.sync_boot_menu_with_kernel(None);
    }

    fn sync_boot_menu_with_kernel(&self, primary_kernel: Option<&str>) {
        if self.runner.which("conchy-snap-boot") {
            if let Some(kver) = primary_kernel {
                let _ =
                    self.runner
                        .run("conchy-snap-boot", &["sync", "--primary-kernel", kver], &[]);
            } else {
                let _ = self.runner.run("conchy-snap-boot", &["sync"], &[]);
            }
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

    #[test]
    fn detects_highest_snapshot_kernel_with_version_aware_sort() {
        let tmp = tempfile::TempDir::new().unwrap();
        let snap = tmp.path();
        for kver in ["6.9.0_1", "6.18.0_1", "6.18.67_2", "6.18.67_10", "7.3.0_1"] {
            fs::create_dir_all(snap.join("lib/modules").join(kver)).unwrap();
        }
        assert_eq!(detect_snapshot_kernel(snap).as_deref(), Some("7.3.0_1"));

        // Without 7.3.0_1, 6.18.67_10 must beat 6.18.67_2 and 6.9.0_1.
        fs::remove_dir(snap.join("lib/modules/7.3.0_1")).unwrap();
        assert_eq!(detect_snapshot_kernel(snap).as_deref(), Some("6.18.67_10"));
    }

    #[test]
    fn rollback_restores_missing_boot_kernel_passes_primary_kernel_and_handles_busy_broken_subvol()
    {
        use crate::runner::MockRunner;

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();

        // Snapshot #5 has both 6.9.0_1 and 6.18.0_1 -> must pick 6.18.0_1.
        let snap5 = root.join(".snapshots/5/snapshot");
        fs::create_dir_all(snap5.join("lib/modules/6.9.0_1")).unwrap();
        fs::create_dir_all(snap5.join("lib/modules/6.18.0_1")).unwrap();

        // /boot only has newer kernel 7.3.0_1, while 6.18.0_1 is in /boot/conchy-kernels/6.18.0_1/.
        fs::create_dir_all(root.join("boot/conchy-kernels/6.18.0_1")).unwrap();
        fs::write(root.join("boot/vmlinuz-7.3.0_1"), b"new-kernel").unwrap();
        fs::write(root.join("boot/initramfs-7.3.0_1.img"), b"new-initrd").unwrap();
        fs::write(
            root.join("boot/conchy-kernels/6.18.0_1/vmlinuz"),
            b"old-kernel",
        )
        .unwrap();
        fs::write(
            root.join("boot/conchy-kernels/6.18.0_1/initramfs.img"),
            b"old-initrd",
        )
        .unwrap();

        // Simulate existing `@` inside the temporary rollback mountpoint so rename -> `@broken-*` happens.
        let mnt_dir = root.join("run/conchy-btrfs-rollback");
        fs::create_dir_all(mnt_dir.join("@")).unwrap();

        let mut mock = MockRunner {
            bins: vec!["conchy-snap-boot".into(), "snapper".into()],
            ..Default::default()
        };
        mock.responses.insert(
            "findmnt -n -o FSTYPE,SOURCE /.snapshots".into(),
            CmdOutput {
                status: 0,
                stdout: "btrfs /dev/vda2[@snapshots]\n".into(),
                stderr: String::new(),
            },
        );
        // Simulate live rollback where `btrfs subvolume delete @broken-*` fails because it is mounted as `/`.
        mock.responses.insert(
            "btrfs".into(),
            CmdOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
        );

        // Custom wrapper that returns status 1 for `btrfs subvolume delete` and delegates the rest to MockRunner.
        struct BusyDeleteRunner {
            inner: MockRunner,
        }
        impl CommandRunner for BusyDeleteRunner {
            fn which(&self, program: &str) -> bool {
                self.inner.which(program)
            }
            fn run(&self, program: &str, args: &[&str], env: &[(&str, &str)]) -> Result<CmdOutput> {
                let res = self.inner.run(program, args, env)?;
                if program == "btrfs" && args.starts_with(&["subvolume", "delete"]) {
                    return Ok(CmdOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "ERROR: Could not destroy subvolume/snapshot: Directory not empty"
                            .into(),
                    });
                }
                Ok(res)
            }
        }

        let runner = BusyDeleteRunner { inner: mock };
        let mgr = SnapperManager {
            runner: &runner,
            root: root.to_path_buf(),
        };

        let msg = mgr.rollback_to(5).unwrap();
        assert!(msg.contains("snapshot #5"));
        assert!(msg.contains("6.18.0_1"));
        assert!(msg.contains("cleaned up automatically after reboot"));

        // Verify kernel and initramfs were restored into /boot from conchy-kernels.
        assert_eq!(
            fs::read(root.join("boot/vmlinuz-6.18.0_1")).unwrap(),
            b"old-kernel"
        );
        assert_eq!(
            fs::read(root.join("boot/initramfs-6.18.0_1.img")).unwrap(),
            b"old-initrd"
        );

        // Verify conchy-snap-boot sync was called with --primary-kernel 6.18.0_1.
        let recorded = runner.inner.recorded.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|c| c == "conchy-snap-boot sync --primary-kernel 6.18.0_1"),
            "expected conchy-snap-boot sync --primary-kernel 6.18.0_1, got: {recorded:?}"
        );
    }
}
