//! Command execution abstraction for testable backends and safe `execvp` invocation.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

/// Captured result from running a subprocess directly (no shell).
#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Abstraction over process lookup and execution for isolated unit tests.
pub trait CommandRunner: Send + Sync {
    fn which(&self, program: &str) -> bool;
    fn run(&self, program: &str, args: &[&str], env: &[(&str, &str)]) -> Result<CmdOutput>;
    fn path_exists(&self, path: &str) -> bool {
        std::path::Path::new(path).exists()
    }
    fn read_to_string(&self, path: &str) -> Result<String> {
        Ok(std::fs::read_to_string(path)?)
    }
}

/// Real OS process runner (`execvp`, never passes through `/bin/sh`).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsCommandRunner;

impl CommandRunner for OsCommandRunner {
    fn which(&self, program: &str) -> bool {
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let candidate = dir.join(program);
                if candidate.is_file() {
                    return true;
                }
            }
        }
        PathBuf::from("/usr/bin").join(program).is_file()
    }

    fn run(&self, program: &str, args: &[&str], env: &[(&str, &str)]) -> Result<CmdOutput> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for &(k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd
            .output()
            .with_context(|| format!("failed to invoke '{program}'"))?;
        Ok(CmdOutput {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Runs a command and requires exit code 0.
pub fn run_checked(runner: &dyn CommandRunner, program: &str, args: &[&str]) -> Result<CmdOutput> {
    let out = runner.run(program, args, &[])?;
    if out.status != 0 {
        bail!(
            "{program} {} exited with {}: {}",
            args.join(" "),
            out.status,
            out.stderr.trim()
        );
    }
    Ok(out)
}

/// Simple deterministic mock runner usable across crate integration & unit tests.
#[derive(Default)]
pub struct MockRunner {
    pub bins: Vec<String>,
    pub files: HashMap<String, String>,
    pub responses: HashMap<String, CmdOutput>,
    pub recorded: std::sync::Mutex<Vec<String>>,
}

impl CommandRunner for MockRunner {
    fn which(&self, program: &str) -> bool {
        self.bins.iter().any(|b| b == program)
    }

    fn run(&self, program: &str, args: &[&str], _env: &[(&str, &str)]) -> Result<CmdOutput> {
        let key = if args.is_empty() {
            program.to_string()
        } else {
            format!("{program} {}", args.join(" "))
        };
        self.recorded.lock().unwrap().push(key.clone());
        if let Some(resp) = self.responses.get(&key) {
            return Ok(resp.clone());
        }
        if let Some(resp) = self.responses.get(program) {
            return Ok(resp.clone());
        }
        Ok(CmdOutput {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn path_exists(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn read_to_string(&self, path: &str) -> Result<String> {
        self.files
            .get(path)
            .cloned()
            .with_context(|| format!("mock file not found: {path}"))
    }
}
