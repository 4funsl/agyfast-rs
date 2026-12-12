//! `hook pre-bash` end to end: the rewrite keeps a failed step's exit status in bash and zsh,
//! and the hook answers while the host still holds stdin open.
#![cfg(unix)]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const EXE: &str = env!("CARGO_BIN_EXE_agyfast-rs");

/// The command `hook pre-bash` rewrites `command` into.
fn rewritten(command: &str) -> String {
    let mut child = Command::new(EXE).args(["hook", "pre-bash"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let payload = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": command}});
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
    v["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap().to_string()
}

/// A `pytest` on PATH that prints `out` and exits with `code`.
fn fake_pytest(dir: &Path, out: &str, code: i32) {
    use std::os::unix::fs::PermissionsExt;
    let f = dir.join("pytest");
    std::fs::write(&f, format!("#!/bin/sh\nprintf '{out}'\nexit {code}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Run `command` under `shell` with `dir` first on PATH: (stdout, success).
fn run_in(shell: &str, dir: &Path, command: &str) -> (String, bool) {
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
    let out = Command::new(shell).arg("-c").arg(command).env("PATH", path).output().unwrap();
    (String::from_utf8_lossy(&out.stdout).into_owned(), out.status.success())
}

fn has(shell: &str) -> bool {
    Command::new(shell).args(["-c", "true"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

#[test]
fn a_failed_step_stops_the_chain_in_bash_and_zsh() {
    let command = rewritten("pytest && echo next");
    assert!(command.starts_with("pytest 2>&1 | ") && command.ends_with(r#" && [ "${PIPESTATUS[0]:-${pipestatus[1]}}" = 0 ] && echo next"#), "{command}");
    let (fails, passes) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fake_pytest(fails.path(), "", 1); // crashes without output: the filter cannot judge it
    fake_pytest(passes.path(), "===== 3 passed in 0.10s =====\\n", 0);
    let shells: Vec<&str> = ["bash", "zsh"].into_iter().filter(|s| has(s)).collect();
    assert!(shells.contains(&"bash"), "bash is required for this test");
    for shell in shells {
        let (out, ok) = run_in(shell, fails.path(), &command);
        assert!(!ok && !out.contains("next") && out.contains("(status not judged)"), "{shell}: {out}");
        let (out, ok) = run_in(shell, passes.path(), &command);
        assert!(ok && out.contains("[agyfast-rs PASS] pytest") && out.ends_with("next\n"), "{shell}: {out}");
    }
    // A shell with neither status array stops the chain too (the safe direction).
    let (out, ok) = run_in("sh", fails.path(), &command);
    assert!(!ok && !out.contains("next"), "sh: {out}");
}

#[test]
fn the_hook_answers_while_stdin_stays_open() {
    let mut child = Command::new(EXE).args(["hook", "pre-bash"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let payload = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "cargo test"}});
    stdin.write_all(payload.to_string().as_bytes()).unwrap();
    stdin.flush().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(Duration::from_secs(1));
    let _ = child.kill();
    let _ = child.wait();
    drop(stdin);
    let line = line.expect("no answer within one second while stdin was open");
    assert!(line.contains("cli filter 'cargo test'"), "{line}");
}
