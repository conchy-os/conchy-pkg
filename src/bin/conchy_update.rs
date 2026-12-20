//! Unified rolling-release updater CLI (`conchy-update`) with Btrfs snapshots and migrations.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;

use conchy_pkg::backends::all_backends;
use conchy_pkg::news::{
    NewsItem, NewsState, blocking_news, default_news_dirs, default_state_path, filter_unread,
    load_news_from_dirs,
};
use conchy_pkg::runner::{CommandRunner, OsCommandRunner};
use conchy_pkg::snapshot::SnapperManager;
use conchy_pkg::{ProgressEvent, UpdateRunReport, UpgradeOutcome, triggers_reboot_hint};

#[derive(Parser)]
#[command(
    name = "conchy-update",
    about = "Check or perform a full Conchy OS rolling system update"
)]
struct Cli {
    /// Only refresh/query available updates across enabled backends without applying them.
    #[arg(long)]
    check: bool,

    /// Assume yes without interactive confirmation prompt.
    #[arg(short = 'y', long)]
    yes: bool,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    json: bool,

    /// Restrict operation to specific backend id(s).
    #[arg(long)]
    backend: Vec<String>,

    /// Skip taking pre/post snapper snapshots.
    #[arg(long)]
    no_snapshots: bool,

    /// Show unread rolling-release news and exit.
    #[arg(long)]
    news: bool,

    /// Mark rolling-release news ID(s) as read (use 'all' to acknowledge all unread items).
    #[arg(long, value_name = "ID")]
    ack_news: Vec<String>,

    /// Override directory containing rolling-release news Markdown files.
    #[arg(long, value_name = "DIR")]
    news_dir: Option<PathBuf>,

    /// Override JSON file storing acknowledged news IDs.
    #[arg(long, value_name = "FILE")]
    news_state: Option<PathBuf>,

    /// Only update selected packages (passed cleanly without shell interpolation).
    #[arg(value_name = "PKG")]
    packages: Vec<String>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("conchy-update: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    for p in &cli.packages {
        conchy_pkg::validate_pkg_name(p)?;
    }

    let privileged = is_root();
    let news_dirs = match &cli.news_dir {
        Some(dir) => vec![dir.clone()],
        None => default_news_dirs(),
    };
    let news_state_path = cli
        .news_state
        .clone()
        .unwrap_or_else(|| default_state_path(privileged));

    let all_news = load_news_from_dirs(&news_dirs)?;
    let mut news_state = NewsState::load(&news_state_path)?;

    if !cli.ack_news.is_empty() {
        let unread_before = filter_unread(&all_news, &news_state);
        if cli.ack_news.iter().any(|id| id.eq_ignore_ascii_case("all")) {
            news_state.mark_read(unread_before.iter().map(|n| n.id.clone()));
        } else {
            for id in &cli.ack_news {
                if !all_news.iter().any(|n| &n.id == id) {
                    bail!("unknown news item '{id}'");
                }
                news_state.mark_read([id.clone()]);
            }
        }
        news_state.save(&news_state_path)?;
        if !cli.json {
            println!("Acknowledged rolling-release news.");
        }
        if !cli.check && !cli.news && cli.packages.is_empty() {
            if cli.json {
                let remaining = filter_unread(&all_news, &news_state);
                println!("{}", serde_json::to_string_pretty(&remaining)?);
            }
            return Ok(());
        }
    }

    let unread_news = filter_unread(&all_news, &news_state);
    if cli.news {
        if cli.json {
            println!("{}", serde_json::to_string_pretty(&unread_news)?);
        } else if unread_news.is_empty() {
            println!("No unread rolling-release news.");
        } else {
            print_news_items(&unread_news);
        }
        return Ok(());
    }

    let runner: Arc<dyn CommandRunner> = Arc::new(OsCommandRunner);
    let backends: Vec<_> = all_backends(runner.clone())
        .into_iter()
        .filter(|b| b.available())
        .filter(|b| cli.backend.is_empty() || cli.backend.iter().any(|f| f == b.id()))
        .collect();

    let news_action_required = !blocking_news(&unread_news).is_empty();
    let mut report = UpdateRunReport {
        check_only: cli.check,
        active_backends: backends.iter().map(|b| b.id().to_string()).collect(),
        unread_news: unread_news.clone(),
        news_action_required,
        ..Default::default()
    };

    for b in &backends {
        if let Err(err) = b.refresh() {
            if b.id() == "xbps" {
                return Err(err.context("XBPS repository refresh failed"));
            }
            eprintln!("conchy-update: warn: refresh '{}' failed: {err:#}", b.id());
        }
        match b.updates() {
            Ok(mut ups) => report.updates.append(&mut ups),
            Err(err) if b.id() == "xbps" => return Err(err.context("XBPS update check failed")),
            Err(err) => eprintln!("conchy-update: warn: query '{}' failed: {err:#}", b.id()),
        }
    }

    for u in &report.updates {
        if triggers_reboot_hint(&u.name) && !report.reboot_reasons.contains(&u.name) {
            report.reboot_reasons.push(u.name.clone());
        }
    }
    report.reboot_recommended = !report.reboot_reasons.is_empty();

    if cli.check {
        print_report(&report, cli.json)?;
        return Ok(());
    }

    // Enforce rolling-release news review before applying any system update.
    if !unread_news.is_empty() {
        let blocking = blocking_news(&unread_news);
        if !blocking.is_empty() {
            if cli.yes || cli.json {
                let ids: Vec<&str> = blocking.iter().map(|n| n.id.as_str()).collect();
                bail!(
                    "update blocked by unread action-required rolling-release news ({}). Review with `conchy-update --news` and confirm with `conchy-update --ack-news all`.",
                    ids.join(", ")
                );
            }
            print_news_items(&unread_news);
            print!("Have you read and completed the required actions above? [y/N]: ");
            io::stdout().flush()?;
            let mut ans = String::new();
            io::stdin().read_line(&mut ans)?;
            if !matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                bail!("update aborted: action-required rolling-release news was not acknowledged.");
            }
        } else if !cli.json {
            print_news_items(&unread_news);
        }
        news_state.mark_read(unread_news.iter().map(|n| n.id.clone()));
        news_state.save(&news_state_path)?;
        report.unread_news.clear();
        report.news_action_required = false;
    }

    if report.updates.is_empty() && cli.packages.is_empty() {
        if cli.json {
            print_report(&report, true)?;
        } else {
            println!("System is already up to date.");
        }
        return Ok(());
    }

    if !cli.yes && !cli.json {
        println!("Pending updates ({}):", report.updates.len());
        for u in &report.updates {
            println!("  [{}] {}: {} -> {}", u.backend, u.name, u.from, u.to);
        }
        print!("Proceed with update? [y/N]: ");
        io::stdout().flush()?;
        let mut ans = String::new();
        io::stdin().read_line(&mut ans)?;
        if !matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(());
        }
    }

    let snapper = SnapperManager {
        runner: runner.as_ref(),
        root: PathBuf::from("/"),
    };
    let take_snapshots = !cli.no_snapshots && snapper.is_configured();
    let pkg_names: Vec<String> = if cli.packages.is_empty() {
        report.updates.iter().map(|u| u.name.clone()).collect()
    } else {
        cli.packages.clone()
    };
    let desc = format!("conchy-update: {}", pkg_names.join(", "));

    // 1. Pre-snapshot
    if take_snapshots {
        report.pre_snapshot = Some(if privileged {
            snapper.create("pre", &desc, None)?
        } else {
            invoke_helper_snapshot_create("pre", None, &desc)?
        });
    }

    // 2. Run upgrades across enabled backends
    let selection = if cli.packages.is_empty() {
        None
    } else {
        Some(cli.packages.as_slice())
    };
    let mut emit = |ev: ProgressEvent| {
        if !cli.json {
            println!(
                "==> [{}] {}",
                ev.backend.as_deref().unwrap_or("system"),
                ev.message
            );
        }
    };

    for b in &backends {
        let outcome = if b.needs_root() && !privileged {
            invoke_helper_upgrade(b.id(), selection)?
        } else {
            b.upgrade(selection, &mut emit)?
        };
        for p in &outcome.reboot_hint_packages {
            if !report.reboot_reasons.contains(p) {
                report.reboot_reasons.push(p.clone());
            }
        }
        report.upgraded.push(outcome);
    }
    report.reboot_recommended = !report.reboot_reasons.is_empty();

    // 3. Post-snapshot
    if let Some(pre) = report.pre_snapshot {
        report.post_snapshot = Some(if privileged {
            snapper.create("post", &desc, Some(pre))?
        } else {
            invoke_helper_snapshot_create("post", Some(pre), &desc)?
        });
    }

    // 4 & 5. Migrations + declarative system state
    if runner.which("conchy-system") {
        if privileged {
            conchy_pkg::runner::run_checked(runner.as_ref(), "conchy-system", &["migrate"])?;
            conchy_pkg::runner::run_checked(runner.as_ref(), "conchy-system", &["apply"])?;
        } else {
            invoke_helper_reconcile()?;
        }
        report.migrations_run = true;
        report.system_applied = true;
    }

    print_report(&report, cli.json)?;
    Ok(())
}

fn invoke_helper_snapshot_create(snap_type: &str, pre: Option<u64>, desc: &str) -> Result<u64> {
    let mut cmd = Command::new("pkexec");
    cmd.arg("conchy-pkg-helper")
        .arg("snapshot-create")
        .arg("--snap-type")
        .arg(snap_type)
        .arg("--description")
        .arg(desc);
    if let Some(n) = pre {
        cmd.arg("--pre-number").arg(n.to_string());
    }
    let out = cmd
        .output()
        .context("failed to invoke pkexec conchy-pkg-helper")?;
    if !out.status.success() {
        bail!(
            "helper snapshot-create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<ProgressEvent>(l).ok())
        .next_back()
        .context("helper returned no snapshot id")?;
    last.message
        .trim()
        .parse()
        .context("invalid helper snapshot id")
}

fn invoke_helper_upgrade(backend: &str, selection: Option<&[String]>) -> Result<UpgradeOutcome> {
    let mut cmd = Command::new("pkexec");
    cmd.arg("conchy-pkg-helper")
        .arg("upgrade")
        .arg("--backend")
        .arg(backend);
    if let Some(pkgs) = selection {
        cmd.args(pkgs);
    }
    let out = cmd
        .output()
        .context("failed to invoke pkexec conchy-pkg-helper")?;
    if !out.status.success() {
        bail!(
            "helper upgrade failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let done_ev = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<ProgressEvent>(l).ok())
        .find(|e| e.stage == "done")
        .context("missing upgrade outcome from helper")?;
    Ok(serde_json::from_str(&done_ev.message)?)
}

fn invoke_helper_reconcile() -> Result<()> {
    let status = Command::new("pkexec")
        .args(["conchy-pkg-helper", "system-reconcile"])
        .status()
        .context("failed to invoke pkexec conchy-pkg-helper system-reconcile")?;
    if !status.success() {
        bail!("helper system-reconcile exited with {status}");
    }
    Ok(())
}

fn print_news_items(items: &[NewsItem]) {
    println!("Unread rolling-release news ({}):", items.len());
    for item in items {
        let tag = if item.requires_action {
            "[ACTION REQUIRED]"
        } else {
            "[INFO]"
        };
        if item.date.is_empty() {
            println!("  {tag} {} ({})", item.title, item.id);
        } else {
            println!("  {tag} [{}] {} ({})", item.date, item.title, item.id);
        }
        if !item.body.is_empty() {
            for line in item.body.lines() {
                println!("    {line}");
            }
        }
    }
}

fn print_report(report: &UpdateRunReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!("Backends: {}", report.active_backends.join(", "));
    if !report.unread_news.is_empty() {
        print_news_items(&report.unread_news);
    }
    if report.check_only {
        println!("Available updates: {}", report.updates.len());
        for u in &report.updates {
            println!("  [{}] {}: {} -> {}", u.backend, u.name, u.from, u.to);
        }
    } else {
        if let (Some(pre), Some(post)) = (report.pre_snapshot, report.post_snapshot) {
            println!("Snapshots: pre #{pre} -> post #{post}");
        }
        println!(
            "Migrations: {} | conchy-system apply: {}",
            report.migrations_run, report.system_applied
        );
    }
    if report.reboot_recommended {
        println!(
            "REBOOT RECOMMENDED (critical packages updated: {})",
            report.reboot_reasons.join(", ")
        );
    }
    Ok(())
}
