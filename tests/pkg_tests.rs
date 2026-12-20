use std::fs;
use std::process::Command;
use std::sync::Arc;

use conchy_pkg::backends::all_backends;
use conchy_pkg::runner::{CmdOutput, MockRunner};
use conchy_pkg::snapshot::SnapperManager;
use conchy_pkg::{
    UpdateKind, triggers_reboot_hint, validate_pkg_name, validate_snapshot_restore_path,
};
use tempfile::TempDir;

#[test]
fn parses_void_xbps_flatpak_and_fwupd_updates_cleanly() {
    let mut mock = MockRunner {
        bins: vec![
            "xbps-install".into(),
            "xbps-query".into(),
            "flatpak".into(),
            "fwupdmgr".into(),
        ],
        ..Default::default()
    };
    mock.responses.insert(
        "xbps-query -l".into(),
        CmdOutput {
            status: 0,
            stdout: "ii linux6.18-6.18.67_1 Linux kernel\nii conchy-shell-20261207.1_1 Shell\n"
                .into(),
            stderr: String::new(),
        },
    );
    mock.responses.insert(
        xbps_query_command().into(),
        CmdOutput {
            status: 0,
            stdout: "linux6.18-6.18.68_1 update x86_64 https://repo-default.voidlinux.org/current 12000000 1000000\nconchy-shell-20261208.1_1 update x86_64 https://conchy-os.github.io/conchy-packages/x86_64 9000000 500000\n".into(),
            stderr: String::new(),
        },
    );
    mock.responses.insert(
        "flatpak remote-ls --user --updates --columns=application,version".into(),
        CmdOutput {
            status: 0,
            stdout: "Application\tVersion\norg.mozilla.firefox\t134.0\n".into(),
            stderr: String::new(),
        },
    );
    mock.responses.insert(
        "fwupdmgr get-updates --json".into(),
        CmdOutput {
            status: 0,
            stdout: r#"{"Devices":[{"Name":"UEFI BIOS","Version":"1.0.0","Releases":[{"Version":"1.0.1"}]}]}"#.into(),
            stderr: String::new(),
        },
    );

    let arc = Arc::new(mock);
    let active: Vec<_> = all_backends(arc)
        .into_iter()
        .filter(|b| b.available())
        .collect();
    let mut updates = Vec::new();
    for b in active {
        updates.extend(b.updates().unwrap());
    }

    assert!(updates.iter().any(|u| u.backend == "xbps"
        && u.name == "linux6.18"
        && u.from == "6.18.67_1"
        && u.to == "6.18.68_1"));
    assert!(updates.iter().any(|u| u.backend == "flatpak-user"
        && u.name == "org.mozilla.firefox"
        && u.kind == UpdateKind::Flatpak));
    assert!(
        updates.iter().any(|u| u.backend == "fwupd"
            && u.name == "UEFI BIOS"
            && u.kind == UpdateKind::Firmware)
    );
    assert!(triggers_reboot_hint("linux6.18"));
    assert!(triggers_reboot_hint("conchy-wm"));
}

#[test]
fn parses_pacman_and_paru_updates_cleanly() {
    let mut mock = MockRunner {
        bins: vec!["pacman".into(), "checkupdates".into(), "paru".into()],
        ..Default::default()
    };
    mock.responses.insert(
        "checkupdates".into(),
        CmdOutput {
            status: 0,
            stdout: "mesa 24.1-1 -> 24.2-1\n".into(),
            stderr: String::new(),
        },
    );
    mock.responses.insert(
        "paru -Qua".into(),
        CmdOutput {
            status: 0,
            stdout: "yay-bin 12.0-1 -> 12.1-1\n".into(),
            stderr: String::new(),
        },
    );

    let arc = Arc::new(mock);
    let active: Vec<_> = all_backends(arc)
        .into_iter()
        .filter(|b| b.available())
        .collect();
    let mut updates = Vec::new();
    for b in active {
        updates.extend(b.updates().unwrap());
    }
    assert!(
        updates
            .iter()
            .any(|u| u.backend == "pacman" && u.name == "mesa")
    );
    assert!(
        updates
            .iter()
            .any(|u| u.backend == "paru" && u.kind == UpdateKind::Aur)
    );
}

#[test]
fn helper_allowlist_and_path_validation_block_injection() {
    assert!(validate_pkg_name("conchy-shell").is_ok());
    assert!(validate_pkg_name("-Syu").is_err());
    assert!(validate_pkg_name("foo;rm -rf /").is_err());
    assert!(validate_pkg_name("../../etc/passwd").is_err());
    assert!(validate_snapshot_restore_path("/etc/conchy/wm.kdl").is_ok());
    assert!(validate_snapshot_restore_path("../shadow").is_err());

    let bin = env!("CARGO_BIN_EXE_conchy-pkg-helper");
    let out = Command::new(bin).args(["unknown-cmd"]).output().unwrap();
    assert!(!out.status.success());
    let bad_pkg = Command::new(bin)
        .args(["install", "--backend", "xbps", "--", "-evil"])
        .output()
        .unwrap();
    assert!(!bad_pkg.status.success());
}

#[test]
fn snapper_pre_post_and_restore_file_work_against_mock() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let snap_dir = root.join(".snapshots/42/snapshot/etc");
    fs::create_dir_all(&snap_dir).unwrap();
    fs::write(snap_dir.join("test.conf"), "restored=1\n").unwrap();
    fs::create_dir_all(root.join("etc/snapper/configs")).unwrap();
    fs::write(root.join("etc/snapper/configs/root"), "SUBVOLUME=\"/\"\n").unwrap();

    let mut mock = MockRunner {
        bins: vec!["snapper".into()],
        ..Default::default()
    };
    mock.files.insert(
        root.join("etc/snapper/configs/root")
            .to_string_lossy()
            .into_owned(),
        "ok".into(),
    );
    mock.responses.insert(
        "snapper --no-dbus -c root create --print-number --type pre --description test".into(),
        CmdOutput {
            status: 0,
            stdout: "42\n".into(),
            stderr: String::new(),
        },
    );

    let mgr = SnapperManager {
        runner: &mock,
        root: root.to_path_buf(),
    };
    assert!(mgr.is_configured());
    let id = mgr.create("pre", "test", None).unwrap();
    assert_eq!(id, 42);
    let dst = mgr.restore_file(42, "/etc/test.conf").unwrap();
    assert_eq!(fs::read_to_string(dst).unwrap(), "restored=1\n");
}

#[test]
fn rolling_news_parses_persists_and_blocks_conchy_update_until_acknowledged() {
    use conchy_pkg::news::{NewsState, blocking_news, filter_unread, load_news_from_dirs};

    let tmp = TempDir::new().unwrap();
    let news_dir = tmp.path().join("news");
    let state_path = tmp.path().join("state/read-news.json");
    fs::create_dir_all(&news_dir).unwrap();

    fs::write(news_dir.join("README.md"), "# Ignored README\n").unwrap();
    fs::write(
        news_dir.join("2026-12-01-info.md"),
        "---\ntitle: Routine note\ndate: 2026-12-01\nrequires_action: false\n---\n\nJust info.\n",
    )
    .unwrap();
    fs::write(
        news_dir.join("2026-12-09-manual-step.md"),
        "---\ntitle: Manual migration needed\ndate: 2026-12-09\nrequires_action: true\n---\n\nRun `conchy-system migrate` before updating.\n",
    )
    .unwrap();

    let items = load_news_from_dirs(std::slice::from_ref(&news_dir)).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, "2026-12-09-manual-step");
    assert!(items[0].requires_action);
    assert_eq!(items[1].id, "2026-12-01-info");
    assert!(!items[1].requires_action);

    let state = NewsState::load(&state_path).unwrap();
    let unread = filter_unread(&items, &state);
    assert_eq!(unread.len(), 2);
    assert_eq!(blocking_news(&unread).len(), 1);

    let bin = env!("CARGO_BIN_EXE_conchy-update");

    // 1. `--check --json` reports unread news and news_action_required = true.
    let check_out = Command::new(bin)
        .args([
            "--check",
            "--json",
            "--backend",
            "none",
            "--news-dir",
            news_dir.to_str().unwrap(),
            "--news-state",
            state_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(check_out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&check_out.stdout).unwrap();
    assert_eq!(report["news_action_required"], true);
    assert_eq!(report["unread_news"].as_array().unwrap().len(), 2);

    // 2. Non-interactive update MUST stop when requires_action news is unread.
    let blocked_out = Command::new(bin)
        .args([
            "--yes",
            "--backend",
            "none",
            "--news-dir",
            news_dir.to_str().unwrap(),
            "--news-state",
            state_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !blocked_out.status.success(),
        "conchy-update must fail while requires_action news is unread"
    );
    let stderr = String::from_utf8_lossy(&blocked_out.stderr);
    assert!(
        stderr.contains("2026-12-09-manual-step"),
        "stderr should mention blocking news id, got: {stderr}"
    );

    // 3. Acknowledging the blocking item allows update to proceed cleanly.
    let ack_out = Command::new(bin)
        .args([
            "--ack-news",
            "2026-12-09-manual-step",
            "--news-dir",
            news_dir.to_str().unwrap(),
            "--news-state",
            state_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(ack_out.status.success());

    let ok_out = Command::new(bin)
        .args([
            "--yes",
            "--backend",
            "none",
            "--news-dir",
            news_dir.to_str().unwrap(),
            "--news-state",
            state_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "conchy-update should succeed after ack, stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );

    // 4. Informational item was also marked read after the update ran.
    let final_state = NewsState::load(&state_path).unwrap();
    assert!(final_state.is_read("2026-12-09-manual-step"));
    assert!(final_state.is_read("2026-12-01-info"));
}

fn xbps_query_command() -> &'static str {
    if unsafe { libc::geteuid() } == 0 {
        "xbps-install -un"
    } else {
        "xbps-install -Mun"
    }
}

#[test]
fn xbps_failed_check_does_not_report_an_empty_update_list() {
    use conchy_pkg::{Backend, backends::XbpsBackend};
    for status in [0, 1] {
        let mut mock = MockRunner::default();
        mock.responses.insert(
            xbps_query_command().into(),
            CmdOutput {
                status,
                stdout: String::new(),
                stderr: "ERROR: repository unavailable".into(),
            },
        );
        let backend = XbpsBackend {
            runner: Arc::new(mock),
        };
        backend.refresh().unwrap();
        assert!(
            backend
                .updates()
                .unwrap_err()
                .to_string()
                .contains("repository unavailable")
        );
    }
}
