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
        "xbps-install -un".into(),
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
