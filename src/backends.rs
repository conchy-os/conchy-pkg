//! Multi-backend implementations: xbps, pacman, paru, flatpak, xbps-src, fwupd.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Result;
use serde::Deserialize;

use crate::runner::{CommandRunner, run_checked};
use crate::{
    Backend, PackageUpdate, ProgressEvent, UpdateKind, UpgradeOutcome, triggers_reboot_hint,
    validate_pkg_name,
};

/// Builds every backend wrapped cleanly in trait objects.
pub fn all_backends(runner: Arc<dyn CommandRunner>) -> Vec<Box<dyn Backend>> {
    vec![
        Box::new(XbpsBackend {
            runner: runner.clone(),
        }),
        Box::new(PacmanBackend {
            runner: runner.clone(),
        }),
        Box::new(ParuBackend {
            runner: runner.clone(),
        }),
        Box::new(FlatpakBackend {
            runner: runner.clone(),
            system: true,
        }),
        Box::new(FlatpakBackend {
            runner: runner.clone(),
            system: false,
        }),
        Box::new(XbpsSrcLocalBackend {
            runner: runner.clone(),
        }),
        Box::new(FwupdBackend { runner }),
    ]
}

/// Splits Void `pkgver` like `conchy-shell-20261207.2+g10551f3_1` into `(name, ver)`.
pub fn split_xbps_pkgver(pkgver: &str) -> Option<(&str, &str)> {
    let idx = pkgver.rfind('-')?;
    if idx == 0 || idx + 1 >= pkgver.len() {
        return None;
    }
    Some((&pkgver[..idx], &pkgver[idx + 1..]))
}

// ---------------------------------------------------------------------------
// 1. xbps (Void Linux)
// ---------------------------------------------------------------------------

pub struct XbpsBackend {
    pub runner: Arc<dyn CommandRunner>,
}

impl XbpsBackend {
    fn privileged(&self) -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    fn install_checked(&self, args: &[&str]) -> Result<crate::runner::CmdOutput> {
        let out = run_checked(self.runner.as_ref(), "xbps-install", args)?;
        // XBPS may return success after skipping an unreachable repository.
        if out
            .stderr
            .lines()
            .any(|line| line.trim_start().starts_with("ERROR:"))
        {
            anyhow::bail!("xbps-install {}: {}", args.join(" "), out.stderr.trim());
        }
        Ok(out)
    }

    fn installed_versions(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Ok(out) = self.runner.run("xbps-query", &["-l"], &[])
            && out.status == 0
        {
            for line in out.stdout.lines() {
                let mut cols = line.split_whitespace();
                let _state = cols.next();
                if let Some(pkgver) = cols.next()
                    && let Some((name, ver)) = split_xbps_pkgver(pkgver)
                {
                    map.insert(name.to_string(), ver.to_string());
                }
            }
        }
        map
    }
}

impl Backend for XbpsBackend {
    fn id(&self) -> &'static str {
        "xbps"
    }

    fn available(&self) -> bool {
        self.runner.which("xbps-install") && self.runner.which("xbps-query")
    }

    fn needs_root(&self) -> bool {
        true
    }

    fn refresh(&self) -> Result<()> {
        // Only root can refresh the on-disk index. Other callers sync in the query.
        if self.privileged() {
            self.install_checked(&["-S"])?;
        }
        Ok(())
    }

    fn updates(&self) -> Result<Vec<PackageUpdate>> {
        let flags = if self.privileged() { "-un" } else { "-Mun" };
        let out = self.install_checked(&[flags])?;
        let installed = self.installed_versions();
        let mut items = Vec::new();
        for line in out.stdout.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 2 && matches!(cols[1], "update" | "install") {
                let Some((name, to_ver)) = split_xbps_pkgver(cols[0]) else {
                    continue;
                };
                let size_bytes = cols.get(5).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let from = installed
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| "new".to_string());
                items.push(PackageUpdate {
                    backend: self.id().to_string(),
                    name: name.to_string(),
                    from,
                    to: to_ver.to_string(),
                    size_bytes,
                    kind: UpdateKind::Repo,
                });
            }
        }
        Ok(items)
    }

    fn upgrade(
        &self,
        selection: Option<&[String]>,
        emit: &mut dyn FnMut(ProgressEvent),
    ) -> Result<UpgradeOutcome> {
        let pending = self.updates()?;
        let targets: Vec<String> = match selection {
            Some(sel) => {
                for p in sel {
                    validate_pkg_name(p)?;
                }
                sel.to_vec()
            }
            None => pending.iter().map(|u| u.name.clone()).collect(),
        };
        if targets.is_empty() && selection.is_none() {
            return Ok(UpgradeOutcome {
                backend: self.id().to_string(),
                updated_packages: Vec::new(),
                reboot_hint_packages: Vec::new(),
            });
        }

        emit(ProgressEvent {
            stage: "upgrade".into(),
            percent: Some(25),
            message: format!("Upgrading {} xbps package(s)", targets.len()),
            backend: Some(self.id().into()),
        });

        let mut args = vec!["-uy"];
        let mut refs: Vec<&str> = targets.iter().map(String::as_str).collect();
        if selection.is_some() {
            args.append(&mut refs);
        }
        run_checked(self.runner.as_ref(), "xbps-install", &args)?;

        let reboot_hint_packages = targets
            .iter()
            .filter(|p| triggers_reboot_hint(p))
            .cloned()
            .collect();
        emit(ProgressEvent {
            stage: "upgrade".into(),
            percent: Some(100),
            message: "xbps upgrade completed".into(),
            backend: Some(self.id().into()),
        });
        Ok(UpgradeOutcome {
            backend: self.id().to_string(),
            updated_packages: targets,
            reboot_hint_packages,
        })
    }
}

// ---------------------------------------------------------------------------
// 2. pacman (Arch / CachyOS)
// ---------------------------------------------------------------------------

pub struct PacmanBackend {
    pub runner: Arc<dyn CommandRunner>,
}

impl Backend for PacmanBackend {
    fn id(&self) -> &'static str {
        "pacman"
    }

    fn available(&self) -> bool {
        self.runner.which("pacman") && !self.runner.which("xbps-install")
    }

    fn needs_root(&self) -> bool {
        true
    }

    fn refresh(&self) -> Result<()> {
        run_checked(self.runner.as_ref(), "pacman", &["-Sy", "--noconfirm"])?;
        Ok(())
    }

    fn updates(&self) -> Result<Vec<PackageUpdate>> {
        let cmd = if self.runner.which("checkupdates") {
            "checkupdates"
        } else {
            "pacman"
        };
        let args: &[&str] = if cmd == "pacman" { &["-Qu"] } else { &[] };
        let out = self.runner.run(cmd, args, &[])?;
        Ok(parse_pacman_updates(
            &out.stdout,
            self.id(),
            UpdateKind::Repo,
        ))
    }

    fn upgrade(
        &self,
        selection: Option<&[String]>,
        emit: &mut dyn FnMut(ProgressEvent),
    ) -> Result<UpgradeOutcome> {
        let targets: Vec<String> = match selection {
            Some(sel) => {
                for p in sel {
                    validate_pkg_name(p)?;
                }
                sel.to_vec()
            }
            None => self.updates()?.into_iter().map(|u| u.name).collect(),
        };
        if targets.is_empty() && selection.is_none() {
            return Ok(UpgradeOutcome {
                backend: self.id().into(),
                updated_packages: Vec::new(),
                reboot_hint_packages: Vec::new(),
            });
        }
        emit(ProgressEvent {
            stage: "upgrade".into(),
            percent: Some(30),
            message: format!("Upgrading {} pacman package(s)", targets.len()),
            backend: Some(self.id().into()),
        });
        let mut args = if selection.is_some() {
            vec!["-S", "--noconfirm", "--needed"]
        } else {
            vec!["-Su", "--noconfirm"]
        };
        let mut refs: Vec<&str> = targets.iter().map(String::as_str).collect();
        if selection.is_some() {
            args.append(&mut refs);
        }
        run_checked(self.runner.as_ref(), "pacman", &args)?;
        let reboot_hint_packages = targets
            .iter()
            .filter(|p| triggers_reboot_hint(p))
            .cloned()
            .collect();
        Ok(UpgradeOutcome {
            backend: self.id().into(),
            updated_packages: targets,
            reboot_hint_packages,
        })
    }
}

fn parse_pacman_updates(stdout: &str, backend: &str, kind: UpdateKind) -> Vec<PackageUpdate> {
    let mut items = Vec::new();
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 && cols[2] == "->" {
            items.push(PackageUpdate {
                backend: backend.to_string(),
                name: cols[0].to_string(),
                from: cols[1].to_string(),
                to: cols[3].to_string(),
                size_bytes: 0,
                kind,
            });
        }
    }
    items
}

// ---------------------------------------------------------------------------
// 3. paru (AUR)
// ---------------------------------------------------------------------------

pub struct ParuBackend {
    pub runner: Arc<dyn CommandRunner>,
}

impl Backend for ParuBackend {
    fn id(&self) -> &'static str {
        "paru"
    }

    fn available(&self) -> bool {
        self.runner.which("paru")
    }

    fn needs_root(&self) -> bool {
        false
    }

    fn refresh(&self) -> Result<()> {
        Ok(())
    }

    fn updates(&self) -> Result<Vec<PackageUpdate>> {
        let out = self.runner.run("paru", &["-Qua"], &[])?;
        Ok(parse_pacman_updates(
            &out.stdout,
            self.id(),
            UpdateKind::Aur,
        ))
    }

    fn upgrade(
        &self,
        selection: Option<&[String]>,
        emit: &mut dyn FnMut(ProgressEvent),
    ) -> Result<UpgradeOutcome> {
        let targets: Vec<String> = match selection {
            Some(sel) => {
                for p in sel {
                    validate_pkg_name(p)?;
                }
                sel.to_vec()
            }
            None => self.updates()?.into_iter().map(|u| u.name).collect(),
        };
        if targets.is_empty() {
            return Ok(UpgradeOutcome {
                backend: self.id().into(),
                updated_packages: Vec::new(),
                reboot_hint_packages: Vec::new(),
            });
        }
        emit(ProgressEvent {
            stage: "upgrade".into(),
            percent: Some(50),
            message: format!("Upgrading {} AUR package(s)", targets.len()),
            backend: Some(self.id().into()),
        });
        let mut args = vec!["-Sua", "--noconfirm"];
        let mut refs: Vec<&str> = targets.iter().map(String::as_str).collect();
        if selection.is_some() {
            args.append(&mut refs);
        }
        run_checked(self.runner.as_ref(), "paru", &args)?;
        Ok(UpgradeOutcome {
            backend: self.id().into(),
            updated_packages: targets,
            reboot_hint_packages: Vec::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// 4 & 5. flatpak (system & user)
// ---------------------------------------------------------------------------

pub struct FlatpakBackend {
    pub runner: Arc<dyn CommandRunner>,
    pub system: bool,
}

impl FlatpakBackend {
    fn scope_flag(&self) -> &'static str {
        if self.system { "--system" } else { "--user" }
    }
}

impl Backend for FlatpakBackend {
    fn id(&self) -> &'static str {
        if self.system {
            "flatpak-system"
        } else {
            "flatpak-user"
        }
    }

    fn available(&self) -> bool {
        self.runner.which("flatpak")
    }

    fn needs_root(&self) -> bool {
        self.system
    }

    fn refresh(&self) -> Result<()> {
        let _ = self.runner.run(
            "flatpak",
            &["remote-ls", self.scope_flag(), "--updates"],
            &[],
        )?;
        Ok(())
    }

    fn updates(&self) -> Result<Vec<PackageUpdate>> {
        let out = self.runner.run(
            "flatpak",
            &[
                "remote-ls",
                self.scope_flag(),
                "--updates",
                "--columns=application,version",
            ],
            &[],
        )?;
        let mut items = Vec::new();
        for line in out.stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("Application") {
                continue;
            }
            let mut cols = trimmed.split('\t');
            let app = cols.next().unwrap_or("").trim();
            if app.is_empty() {
                continue;
            }
            let ver = cols.next().unwrap_or("latest").trim();
            items.push(PackageUpdate {
                backend: self.id().into(),
                name: app.to_string(),
                from: "installed".into(),
                to: if ver.is_empty() {
                    "latest".into()
                } else {
                    ver.to_string()
                },
                size_bytes: 0,
                kind: UpdateKind::Flatpak,
            });
        }
        Ok(items)
    }

    fn upgrade(
        &self,
        selection: Option<&[String]>,
        emit: &mut dyn FnMut(ProgressEvent),
    ) -> Result<UpgradeOutcome> {
        let targets: Vec<String> = match selection {
            Some(sel) => {
                for p in sel {
                    validate_pkg_name(p)?;
                }
                sel.to_vec()
            }
            None => self.updates()?.into_iter().map(|u| u.name).collect(),
        };
        if targets.is_empty() {
            return Ok(UpgradeOutcome {
                backend: self.id().into(),
                updated_packages: Vec::new(),
                reboot_hint_packages: Vec::new(),
            });
        }
        emit(ProgressEvent {
            stage: "upgrade".into(),
            percent: Some(50),
            message: format!("Updating {} Flatpak ref(s)", targets.len()),
            backend: Some(self.id().into()),
        });
        let mut args = vec!["update", self.scope_flag(), "-y"];
        let mut refs: Vec<&str> = targets.iter().map(String::as_str).collect();
        if selection.is_some() {
            args.append(&mut refs);
        }
        run_checked(self.runner.as_ref(), "flatpak", &args)?;
        Ok(UpgradeOutcome {
            backend: self.id().into(),
            updated_packages: targets,
            reboot_hint_packages: Vec::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// 6. xbps-src local overrides (conchy-dev integration)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct DevOverrideState {
    #[serde(default)]
    overrides: BTreeMap<String, DevOverrideEntry>,
}

#[derive(Debug, Deserialize)]
struct DevOverrideEntry {
    commit: String,
    #[serde(default)]
    version: String,
}

pub struct XbpsSrcLocalBackend {
    pub runner: Arc<dyn CommandRunner>,
}

impl XbpsSrcLocalBackend {
    const OVERRIDES_FILE: &'static str = "/var/lib/conchy-dev/overrides.json";
}

impl Backend for XbpsSrcLocalBackend {
    fn id(&self) -> &'static str {
        "xbps-src"
    }

    fn available(&self) -> bool {
        self.runner.which("conchy-dev") && self.runner.path_exists(Self::OVERRIDES_FILE)
    }

    fn needs_root(&self) -> bool {
        false
    }

    fn refresh(&self) -> Result<()> {
        Ok(())
    }

    fn updates(&self) -> Result<Vec<PackageUpdate>> {
        let Ok(raw) = self.runner.read_to_string(Self::OVERRIDES_FILE) else {
            return Ok(Vec::new());
        };
        let Ok(parsed) = serde_json::from_str::<DevOverrideState>(&raw) else {
            return Ok(Vec::new());
        };
        let mut items = Vec::new();
        for (name, entry) in parsed.overrides {
            if let Ok(out) = self.runner.run("conchy-dev", &["check", &name], &[])
                && out.status == 0
                && let Some(new_ver) = out.stdout.lines().next().map(str::trim)
                && !new_ver.is_empty()
                && new_ver != entry.commit
            {
                items.push(PackageUpdate {
                    backend: self.id().into(),
                    name,
                    from: if entry.version.is_empty() {
                        entry.commit
                    } else {
                        entry.version
                    },
                    to: new_ver.to_string(),
                    size_bytes: 0,
                    kind: UpdateKind::LocalDev,
                });
            }
        }
        Ok(items)
    }

    fn upgrade(
        &self,
        selection: Option<&[String]>,
        emit: &mut dyn FnMut(ProgressEvent),
    ) -> Result<UpgradeOutcome> {
        let targets: Vec<String> = match selection {
            Some(sel) => {
                for p in sel {
                    validate_pkg_name(p)?;
                }
                sel.to_vec()
            }
            None => self.updates()?.into_iter().map(|u| u.name).collect(),
        };
        let mut updated = Vec::new();
        for pkg in &targets {
            emit(ProgressEvent {
                stage: "upgrade".into(),
                percent: Some(50),
                message: format!("Rebuilding local conchy-dev component '{pkg}'"),
                backend: Some(self.id().into()),
            });
            run_checked(self.runner.as_ref(), "conchy-dev", &["build", pkg])?;
            updated.push(pkg.clone());
        }
        let reboot_hint_packages = updated
            .iter()
            .filter(|p| triggers_reboot_hint(p))
            .cloned()
            .collect();
        Ok(UpgradeOutcome {
            backend: self.id().into(),
            updated_packages: updated,
            reboot_hint_packages,
        })
    }
}

// ---------------------------------------------------------------------------
// 7. fwupd (firmware via D-Bus / fwupdmgr)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct FwupdJson {
    #[serde(rename = "Devices", default)]
    devices: Vec<FwupdDevice>,
}

#[derive(Debug, Deserialize)]
struct FwupdDevice {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Version", default)]
    version: String,
    #[serde(rename = "Releases", default)]
    releases: Vec<FwupdRelease>,
}

#[derive(Debug, Deserialize)]
struct FwupdRelease {
    #[serde(rename = "Version", default)]
    version: String,
}

pub struct FwupdBackend {
    pub runner: Arc<dyn CommandRunner>,
}

impl Backend for FwupdBackend {
    fn id(&self) -> &'static str {
        "fwupd"
    }

    fn available(&self) -> bool {
        self.runner.which("fwupdmgr")
    }

    fn needs_root(&self) -> bool {
        true
    }

    fn refresh(&self) -> Result<()> {
        let _ = self.runner.run("fwupdmgr", &["refresh", "--force"], &[])?;
        Ok(())
    }

    fn updates(&self) -> Result<Vec<PackageUpdate>> {
        let out = self
            .runner
            .run("fwupdmgr", &["get-updates", "--json"], &[])?;
        let Ok(parsed) = serde_json::from_str::<FwupdJson>(&out.stdout) else {
            return Ok(Vec::new());
        };
        let mut items = Vec::new();
        for dev in parsed.devices {
            if let Some(rel) = dev.releases.first()
                && !rel.version.is_empty()
                && rel.version != dev.version
            {
                items.push(PackageUpdate {
                    backend: self.id().into(),
                    name: dev.name,
                    from: dev.version,
                    to: rel.version.clone(),
                    size_bytes: 0,
                    kind: UpdateKind::Firmware,
                });
            }
        }
        Ok(items)
    }

    fn upgrade(
        &self,
        _selection: Option<&[String]>,
        emit: &mut dyn FnMut(ProgressEvent),
    ) -> Result<UpgradeOutcome> {
        let pending = self.updates()?;
        if pending.is_empty() {
            return Ok(UpgradeOutcome {
                backend: self.id().into(),
                updated_packages: Vec::new(),
                reboot_hint_packages: Vec::new(),
            });
        }
        emit(ProgressEvent {
            stage: "upgrade".into(),
            percent: Some(50),
            message: "Applying firmware updates via fwupd".into(),
            backend: Some(self.id().into()),
        });
        run_checked(
            self.runner.as_ref(),
            "fwupdmgr",
            &["update", "-y", "--no-reboot-check"],
        )?;
        let updated: Vec<String> = pending.into_iter().map(|u| u.name).collect();
        Ok(UpgradeOutcome {
            backend: self.id().into(),
            updated_packages: updated.clone(),
            reboot_hint_packages: updated,
        })
    }
}
