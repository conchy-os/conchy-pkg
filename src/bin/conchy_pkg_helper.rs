//! Allowlisted privileged helper executed via `pkexec` under `org.conchy.pkg.upgrade`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use conchy_pkg::backends::all_backends;
use conchy_pkg::runner::{OsCommandRunner, run_checked};
use conchy_pkg::snapshot::SnapperManager;
use conchy_pkg::{ProgressEvent, validate_backend_id, validate_pkg_name};

#[derive(Parser)]
#[command(
    name = "conchy-pkg-helper",
    about = "Privileged allowlisted package & snapshot helper for Conchy OS"
)]
struct Cli {
    #[command(subcommand)]
    cmd: HelperCmd,
}

#[derive(Subcommand)]
enum HelperCmd {
    /// Upgrade all or selected packages for a backend.
    Upgrade {
        #[arg(long)]
        backend: Option<String>,
        #[arg(value_name = "PKG")]
        packages: Vec<String>,
    },
    /// Install specific package(s) on xbps or pacman.
    Install {
        #[arg(long)]
        backend: String,
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Remove specific package(s) on xbps or pacman.
    Remove {
        #[arg(long)]
        backend: String,
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// Create a snapper root snapshot.
    SnapshotCreate {
        #[arg(long, default_value = "single")]
        snap_type: String,
        #[arg(long)]
        pre_number: Option<u64>,
        #[arg(long, default_value = "manual")]
        description: String,
    },
    /// List snapshots as JSON.
    SnapshotList,
    /// Compare two snapshots via snapper status.
    SnapshotDiff { from: u64, to: u64 },
    /// Restore a single relative file path from a snapshot.
    SnapshotRestoreFile { snapshot: u64, path: String },
    /// Rollback @ root subvolume to the chosen snapshot ID.
    SnapshotRollback { snapshot: u64 },
    /// Delete a snapshot by numeric ID.
    SnapshotDelete { snapshot: u64 },
    /// Apply conchy-system migrations and declarative state.
    SystemReconcile,
    /// Reboot the system cleanly via loginctl/reboot.
    Reboot,
}

fn emit_json(ev: ProgressEvent) {
    if let Ok(line) = serde_json::to_string(&ev) {
        println!("{line}");
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            emit_json(ProgressEvent {
                stage: "error".into(),
                percent: None,
                message: format!("{err:#}"),
                backend: None,
            });
            eprintln!("conchy-pkg-helper: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let runner: Arc<dyn conchy_pkg::runner::CommandRunner> = Arc::new(OsCommandRunner);
    let snapper = SnapperManager {
        runner: runner.as_ref(),
        root: PathBuf::from("/"),
    };

    match cli.cmd {
        HelperCmd::Upgrade { backend, packages } => {
            if let Some(ref b) = backend {
                validate_backend_id(b)?;
            }
            for p in &packages {
                validate_pkg_name(p)?;
            }
            let selection = if packages.is_empty() {
                None
            } else {
                Some(packages.as_slice())
            };
            let backends = all_backends(runner.clone());
            for b in backends {
                if !b.available() || !b.needs_root() {
                    continue;
                }
                if let Some(ref filter) = backend
                    && b.id() != filter
                {
                    continue;
                }
                b.refresh()?;
                let outcome = b.upgrade(selection, &mut emit_json)?;
                emit_json(ProgressEvent {
                    stage: "done".into(),
                    percent: Some(100),
                    message: serde_json::to_string(&outcome)?,
                    backend: Some(b.id().into()),
                });
            }
        }
        HelperCmd::Install { backend, packages } => {
            validate_backend_id(&backend)?;
            for p in &packages {
                validate_pkg_name(p)?;
            }
            let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
            match backend.as_str() {
                "xbps" => {
                    let mut args = vec!["-Sy"];
                    args.extend(refs);
                    run_checked(runner.as_ref(), "xbps-install", &args)?;
                }
                "pacman" => {
                    let mut args = vec!["-S", "--noconfirm"];
                    args.extend(refs);
                    run_checked(runner.as_ref(), "pacman", &args)?;
                }
                "flatpak-system" => {
                    let mut args = vec!["install", "--system", "-y"];
                    args.extend(refs);
                    run_checked(runner.as_ref(), "flatpak", &args)?;
                }
                other => anyhow::bail!("install unsupported for root backend '{other}'"),
            }
            emit_json(ProgressEvent {
                stage: "done".into(),
                percent: Some(100),
                message: format!("installed {} package(s)", packages.len()),
                backend: Some(backend),
            });
        }
        HelperCmd::Remove { backend, packages } => {
            validate_backend_id(&backend)?;
            for p in &packages {
                validate_pkg_name(p)?;
            }
            let refs: Vec<&str> = packages.iter().map(String::as_str).collect();
            match backend.as_str() {
                "xbps" => {
                    let mut args = vec!["-Ry"];
                    args.extend(refs);
                    run_checked(runner.as_ref(), "xbps-remove", &args)?;
                }
                "pacman" => {
                    let mut args = vec!["-R", "--noconfirm"];
                    args.extend(refs);
                    run_checked(runner.as_ref(), "pacman", &args)?;
                }
                "flatpak-system" => {
                    let mut args = vec!["uninstall", "--system", "-y"];
                    args.extend(refs);
                    run_checked(runner.as_ref(), "flatpak", &args)?;
                }
                other => anyhow::bail!("remove unsupported for root backend '{other}'"),
            }
            emit_json(ProgressEvent {
                stage: "done".into(),
                percent: Some(100),
                message: format!("removed {} package(s)", packages.len()),
                backend: Some(backend),
            });
        }
        HelperCmd::SnapshotCreate {
            snap_type,
            pre_number,
            description,
        } => {
            anyhow::ensure!(
                matches!(snap_type.as_str(), "single" | "pre" | "post"),
                "invalid snapshot type '{snap_type}'"
            );
            let id = snapper.create(&snap_type, &description, pre_number)?;
            emit_json(ProgressEvent {
                stage: "snapshot".into(),
                percent: Some(100),
                message: id.to_string(),
                backend: None,
            });
        }
        HelperCmd::SnapshotList => {
            let list = snapper.list()?;
            println!("{}", serde_json::to_string(&list)?);
        }
        HelperCmd::SnapshotDiff { from, to } => {
            let diff = snapper.status(from, to)?;
            print!("{diff}");
        }
        HelperCmd::SnapshotRestoreFile { snapshot, path } => {
            let dst = snapper.restore_file(snapshot, &path)?;
            emit_json(ProgressEvent {
                stage: "restore".into(),
                percent: Some(100),
                message: format!("Restored {}", dst.display()),
                backend: None,
            });
        }
        HelperCmd::SnapshotRollback { snapshot } => {
            let msg = snapper.rollback_to(snapshot)?;
            emit_json(ProgressEvent {
                stage: "rollback".into(),
                percent: Some(100),
                message: msg,
                backend: None,
            });
        }
        HelperCmd::SnapshotDelete { snapshot } => {
            snapper.delete(snapshot)?;
            emit_json(ProgressEvent {
                stage: "delete".into(),
                percent: Some(100),
                message: format!("Deleted snapshot #{snapshot}"),
                backend: None,
            });
        }
        HelperCmd::SystemReconcile => {
            if runner.which("conchy-system") {
                run_checked(runner.as_ref(), "conchy-system", &["migrate"])?;
                run_checked(runner.as_ref(), "conchy-system", &["apply"])?;
            }
        }
        HelperCmd::Reboot => {
            run_checked(runner.as_ref(), "loginctl", &["reboot"])
                .context("failed to trigger reboot via loginctl")?;
        }
    }
    Ok(())
}
