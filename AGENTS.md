# AGENTS.md — `conchy-pkg`

Guidance for AI coding agents and contributors working in `conchy-pkg`.

`conchy-pkg` provides the multi-backend package management crate (`xbps`, `pacman`, `paru`, `flatpak`, `xbps-src`, `fwupd`), the CLI orchestrator `conchy-update`, and the allowlisted `pkexec` privileged helper `conchy-pkg-helper`.

## Rules

- **Rolling release**: No semantic version numbers; date-based packaging only.
- **Security**: `conchy-pkg-helper` MUST only accept allowlisted subcommands and validated package/snapshot identifiers/paths; never spawn `/bin/sh -c` or arbitrary user commands.
- **Snapshots**: `conchy-update` wraps package operations with `pre` and `post` snapper snapshots, runs `conchy-system migrate`, runs `conchy-system apply`, and emits reboot notices when `linux*`, `mesa*`, `conchy-wm`, or `glibc` changed.
- **Language**: English in code, comments, docstrings, and CLI output.
- **Verification**:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
