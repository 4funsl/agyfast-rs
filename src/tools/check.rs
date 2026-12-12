//! `run_checks`: run shell commands concurrently in their own process groups
//! with timeouts, and compress their output per stack (cargo JSON, test
//! runners, TS linters, generic head-tail). Plain `a && b` chains run step by
//! step so each step gets its own compressor.

use crate::core::{budget, cwd};
use rayon::prelude::*;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

const DEFAULT_TIMEOUT: u64 = 60;
const MAX_TIMEOUT: u64 = 150; // under the reference's per-call MCP budget
const DEFAULT_CONCURRENCY: usize = 4;
const READ_CAP: u64 = 16 << 20;
const OUTPUT_CAP: u64 = 256 << 20; // a command writing more than this is killed

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    cwd: Option<String>,
    commands: Vec<Spec>,
    concurrency: Option<usize>,
    timeout_sec: Option<u64>,
    output_mode: Option<String>,
    max_chars: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Spec {
    name: Option<String>,
    command: String,
    cwd: Option<String>,
    timeout_sec: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Pass,
    Fail(String),
    Timeout,
    Error(String),
    NotRun, // the call's time ran out before it could start
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Cargo,
    Tests,
    Lint,
    Generic,
}

struct Run {
    status: Status,
    ms: u128,
    out: String, // ANSI- and CR-cleaned combined stdout+stderr
    kind: Kind,
    injected: bool,
    timeout: u64,
    allowed: Duration, // the wait it was given: less than `timeout` when earlier commands used part of it
    steps: Vec<(String, Option<Run>)>, // chain steps; `None` = not run after a failure
    command: String, // empty for a chain: its steps carry their own
    dir: PathBuf,
}

pub fn run(args: Value) -> Result<String, String> {
    let a: Args = serde_json::from_value(args).map_err(|e| format!("Error: invalid check arguments: {e}"))?;
    if !(1..=12).contains(&a.commands.len()) {
        return Err(format!("Error: commands must hold 1-12 entries, got {}", a.commands.len()));
    }
    let full = match a.output_mode.as_deref() {
        None | Some("compact") => false,
        Some("full") => true,
        Some(o) => return Err(format!("Error: outputMode must be \"compact\" or \"full\", got `{o}`")),
    };
    let base = cwd::resolve(a.cwd.as_deref())?;
    let jobs = a
        .commands
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let command = c.command.trim();
            if command.is_empty() {
                return Err(format!("Error: commands[{i}].command is empty"));
            }
            let dir = match c.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(d) => base.join(d),
                None => base.clone(),
            };
            if !dir.is_dir() {
                return Err(format!("Error: commands[{i}].cwd does not exist: {}", dir.display()));
            }
            let name = match c.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(n) => n.to_string(),
                None if command.len() <= 80 && !command.contains('\n') => command.to_string(),
                None => format!("check-{}", i + 1),
            };
            let timeout = time_limit(c.timeout_sec.or(a.timeout_sec));
            Ok((name, command, dir, timeout))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let threads = a.concurrency.unwrap_or(DEFAULT_CONCURRENCY).clamp(1, 8).min(jobs.len());
    let start = Instant::now();
    // One deadline for the whole call; queued commands get what is left of it.
    let call_limit = jobs.iter().map(|j| j.3).max().unwrap_or(DEFAULT_TIMEOUT);
    let deadline = start + Duration::from_secs(call_limit);
    let exec = |(_, cmd, dir, t): &(String, &str, std::path::PathBuf, u64)| {
        execute_within(cmd, dir, *t, deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(*t)))
    };
    let runs: Vec<Run> = if threads == 1 {
        jobs.iter().map(exec).collect()
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .map_err(|e| format!("Error: cannot start worker threads: {e}"))?;
        // with_max_len(1): every command is its own stealable job, so a long one never queues others behind it.
        pool.install(|| jobs.par_iter().with_max_len(1).map(exec).collect())
    };

    let passed = runs.iter().filter(|r| r.status == Status::Pass).count();
    let not_run = runs.iter().filter(|r| r.status == Status::NotRun).count();
    let mut head = format!("Checks: {passed}/{} passed", runs.len());
    if passed + not_run < runs.len() {
        head += &format!(", {} failed", runs.len() - passed - not_run);
    }
    if not_run > 0 {
        head += &format!(", {not_run} not run (time limit of {call_limit}s used up; run them in another call)");
    }
    head += &format!(" (wall: {}ms)", start.elapsed().as_millis());
    // Part 0 is the header; each command's part is rendered for the share it is given.
    let part = |i: usize, share: usize| {
        let Some(((name, command, _, _), r)) = i.checked_sub(1).map(|j| (&jobs[j], &runs[j])) else {
            return head.clone();
        };
        let cmd_line = if name.as_str() == *command { String::new() } else { format!("\n$ {command}") };
        if r.status == Status::NotRun {
            format!("## [NOT RUN] {name}{cmd_line}")
        } else if r.status == Status::Pass && !full {
            let cmd = if name.as_str() == *command { String::new() } else { format!(" (`{command}`)") };
            format!("- [PASS {}ms] {name}{cmd}{}", r.ms, pass_tail(r))
        } else {
            let top = format!("## [{} {}ms] {name}{cmd_line}\n", badge(&r.status), r.ms);
            let body = body(r, full, share.saturating_sub(top.len()));
            top + &body
        }
    };
    let mut full_parts: Vec<String> = (0..=runs.len()).map(|i| part(i, usize::MAX)).collect();
    let lens: Vec<usize> = full_parts.iter().map(String::len).collect();
    // At most 13 parts, so the separators always fit the 500-byte minimum.
    let max = budget::limit(a.max_chars, 500) - 2 * runs.len();
    let mut whole = vec![false; lens.len()];
    let mut parts = budget::fair_by(&lens, max, |i, share| {
        if full_parts[i].len() <= share {
            whole[i] = true;
            std::mem::take(&mut full_parts[i])
        } else {
            budget::fold(&part(i, share), share)
        }
    });
    // Source context goes into what the parts left over, never at the cost of a body.
    let failing: Vec<usize> = (1..parts.len()).filter(|&i| whole[i] && !matches!(runs[i - 1].status, Status::Pass | Status::NotRun)).collect();
    let mut rest = max.saturating_sub(parts.iter().map(String::len).sum());
    for (k, &i) in failing.iter().enumerate() {
        let room = (rest / (failing.len() - k)).max(360).min(rest);
        if let Some(ctx) = source_context(&runs[i - 1], &parts[i], room) {
            rest -= ctx.len();
            parts[i] += &ctx;
        }
    }
    Ok(parts.join("\n\n"))
}

/// A command's time limit in seconds: the default when unset, at most `MAX_TIMEOUT`.
fn time_limit(asked: Option<u64>) -> u64 {
    asked.unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT)
}

/// Run one verify command for `apply_edits` and return its compressed report,
/// starting with `Verify [PASS|FAIL|TIMEOUT|ERROR ...]`, at most `max_chars` bytes.
pub fn verify(command: &str, cwd: &Path, timeout_sec: u64, max_chars: usize) -> String {
    let r = execute(command.trim(), cwd, time_limit(Some(timeout_sec).filter(|&t| t > 0)));
    // A chain's body is its step lines, passing or not.
    let top = format!("Verify [{} in {}ms] `{command}`:\n", badge(&r.status), r.ms);
    let body = if r.status == Status::Pass && r.steps.is_empty() { pass_summary(&r) } else { body(&r, false, max_chars.saturating_sub(top.len())) };
    let out = top + &body;
    if out.len() > max_chars {
        return budget::fold(&out, max_chars);
    }
    let ctx = if r.status == Status::Pass { None } else { source_context(&r, &body, max_chars - out.len()) };
    out + ctx.as_deref().unwrap_or("")
}

/// `: summary` for a passing command; a chain gets one indented line per step.
fn pass_tail(r: &Run) -> String {
    if r.steps.is_empty() { format!(": {}", pass_summary(r)) } else { format!(":\n{}", chain_body(r, false, budget::CAP)) }
}

/// Summary of a passing single command, then its marks; after the fold, so they are never cut.
fn pass_summary(r: &Run) -> String {
    let s = summary(&compress(r.kind, &r.out, budget::CAP));
    let m = marks(&r.out, &s);
    s + &m
}

/// One line per step; failing (or, in full mode, every) step output under its line.
fn chain_body(r: &Run, full: bool, max: usize) -> String {
    let (mut out, mut skipped) = (Vec::new(), Vec::new());
    for (cmd, s) in &r.steps {
        match s {
            None => skipped.push(format!("`{cmd}`")),
            Some(s) if s.status == Status::Pass && !full => {
                out.push(format!("  [PASS {}ms] {cmd}: {}", s.ms, pass_summary(s)))
            }
            Some(s) => out.push(format!("  [{} {}ms] {cmd}:\n{}", badge(&s.status), s.ms, body(s, full, max))),
        }
    }
    if !skipped.is_empty() {
        out.push(format!("Not run: {}", skipped.join(", ")));
    }
    out.join("\n")
}

fn badge(s: &Status) -> String {
    match s {
        Status::Pass => "PASS".into(),
        Status::Fail(label) => format!("FAIL ({label})"),
        Status::Timeout => "TIMEOUT".into(),
        Status::Error(_) => "ERROR".into(),
        Status::NotRun => "NOT RUN".into(),
    }
}

/// Body under a `##` header: compressed output, or the cleaned raw output of
/// a passing command in full mode (cargo JSON is never shown raw).
fn body(r: &Run, full: bool, max: usize) -> String {
    if !r.steps.is_empty() {
        return chain_body(r, full, max);
    }
    let text = match &r.status {
        Status::Error(e) => return format!("spawn error: {e}"),
        Status::Pass if full && !r.injected => r.out.clone(),
        Status::Pass => compress(r.kind, &r.out, max),
        _ => compress_failed(r.kind, &r.out, max),
    };
    let text = if text.trim().is_empty() { "(no output)".to_string() } else { text };
    match r.status {
        Status::Timeout => {
            let hint = if watch_mode(&r.command) { "\nHint: this looks like a watch or dev-server command; pass a run-once flag or another command." } else { "" };
            // Slack for the moments between the call's start and this command's spawn.
            let after = if r.allowed + Duration::from_millis(100) < Duration::from_secs(r.timeout) {
                format!("{:.1}s (the rest of the {}s limit was used by earlier commands)", r.allowed.as_secs_f64(), r.timeout)
            } else {
                format!("{}s", r.timeout)
            };
            format!("TIMED OUT after {after}, process {} killed\n{text}{hint}", if cfg!(windows) { "tree" } else { "group" })
        }
        _ => text,
    }
}

fn execute(command: &str, dir: &Path, timeout: u64) -> Run {
    execute_within(command, dir, timeout, Duration::from_secs(timeout))
}

/// `timeout` is the reported limit, `wait` what is left of it.
fn execute_within(command: &str, dir: &Path, timeout: u64, wait: Duration) -> Run {
    if wait.is_zero() {
        let (command, dir) = (command.to_string(), dir.to_path_buf());
        return Run { status: Status::NotRun, ms: 0, out: String::new(), kind: kind(&command), injected: false, timeout, allowed: wait, steps: Vec::new(), command, dir };
    }
    match split_chain(command) {
        Some(steps) => execute_chain(&steps, dir, timeout, wait),
        None => execute_one(command, dir, timeout, wait),
    }
}

/// `timeout` is the reported limit, `wait` what is left of it; nothing left: timed out without starting
/// (a chain step: the chain itself has started).
fn execute_one(command: &str, dir: &Path, timeout: u64, wait: Duration) -> Run {
    let (cmd, path) = (command.to_string(), dir.to_path_buf());
    if wait.is_zero() {
        return Run { status: Status::Timeout, ms: 0, out: String::new(), kind: kind(command), injected: false, timeout, allowed: wait, steps: Vec::new(), command: cmd, dir: path };
    }
    let json = inject_json(command);
    let start = Instant::now();
    let (status, out) = match spawn_and_wait(json.as_deref().unwrap_or(command), dir, wait) {
        Ok(r) => r,
        Err(e) => (Status::Error(e.to_string()), String::new()),
    };
    let (ms, out, kind) = (start.elapsed().as_millis(), clean(&out), kind(command));
    Run { status, ms, out, kind, injected: json.is_some(), timeout, allowed: wait, steps: Vec::new(), command: cmd, dir: path }
}

#[derive(Debug, PartialEq)]
enum Step<'a> {
    Cd(&'a str),
    Run(&'a str),
}

/// Steps of a plain `a && b && ...` chain, or `None` to run the command as one
/// shell: anything but top-level `&&` between simple commands (see `and_parts`),
/// or a step that changes shell state other than a plain `cd DIR`.
fn split_chain(command: &str) -> Option<Vec<Step<'_>>> {
    #[cfg(windows)]
    if command.contains('^') && !(needs_sh(command) && find_sh().is_some()) {
        return None;
    }
    chain_steps(and_parts(command, false).filter(|p| p.len() >= 2)?, cfg!(windows))
}

fn chain_steps(parts: Vec<&str>, win: bool) -> Option<Vec<Step<'_>>> {
    const STATEFUL: &[&str] = &[
        "export", "source", ".", "set", "unset", "alias", "unalias", "shopt", "umask", "pushd", "popd", "eval", "exec",
        "trap", "ulimit", "readonly", "declare", "typeset", "local", "hash", "shift", "exit", "return", "builtin", "command",
    ];
    // cmd.exe state: batch files and `call` can set variables, `activate` changes PATH, `X:` the drive.
    const WIN_STATEFUL: &[&str] = &["call", "chdir", "activate", "conda", "path", "setlocal"];
    let eq = |a: &str, b: &str| if win { a.eq_ignore_ascii_case(b) } else { a == b };
    let drive = |s: &str| s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':';
    parts
        .into_iter()
        .map(|p| {
            let w = words(p);
            let i = program(&w);
            let prog = w.get(i)?.1;
            if eq(prog, "cd") {
                let dir = w.get(1).filter(|_| i == 0 && w.len() == 2)?.1;
                let bare = dir.trim_matches(['\'', '"']); // quotes left inside (`"my dir"/sub`): let the shell parse it
                // shortcut: any `cd X:...` runs as one shell, as the current drive is not known here; pass the cwd in if same-drive chains need splitting.
                (!(dir.starts_with(['-', '~']) || dir.contains(['$', '*', '?']) || (win && (dir.contains('%') || drive(bare))) || bare.contains(['\'', '"'])))
                    .then_some(Step::Cd(bare))
            } else if prog.contains(['\'', '"', '$', '%'])
                || STATEFUL.iter().any(|&s| eq(prog, s))
                || (win
                    && (WIN_STATEFUL.iter().any(|&s| eq(basename(prog), s))
                        || (drive(prog) && prog.len() == 2 && w.len() == 1)
                        || [".bat", ".cmd"].iter().any(|e| prog.to_ascii_lowercase().ends_with(e))))
            {
                None
            } else {
                Some(Step::Run(p))
            }
        })
        .collect()
}

/// The trimmed parts of a command made only of simple commands joined by
/// top-level `&&` (one part when there is no `&&`), or `None` for pipes, `;`,
/// `||`, `&`, redirections, subshells, braces, backslashes, comments or an open quote.
/// With `allow_merge`, a ` 2>&1` ending a part is allowed (and kept in it).
fn and_parts(command: &str, allow_merge: bool) -> Option<Vec<&str>> {
    let b = command.as_bytes();
    let (mut parts, mut start, mut quote, mut i) = (Vec::new(), 0, None, 0);
    let mut merged = false; // set once the current part has had its trailing `2>&1`
    if escapes(command, cfg!(windows)) {
        return None;
    }
    while i < b.len() {
        let c = b[i];
        if merged && quote.is_none() && !c.is_ascii_whitespace() && !command[i..].starts_with("&&") {
            return None; // something after the `2>&1` other than `&&`
        }
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                b'\'' | b'"' => quote = Some(c),
                b'2' if allow_merge
                    && i > 0
                    && b[i - 1].is_ascii_whitespace()
                    && command[i..].starts_with("2>&1")
                    && b.get(i + 4).is_none_or(|n| n.is_ascii_whitespace() || *n == b'&') =>
                {
                    merged = true;
                    i += 4;
                    continue;
                }
                b'&' if b.get(i + 1) == Some(&b'&') => {
                    merged = false;
                    parts.push(command[start..i].trim());
                    i += 2;
                    start = i;
                    continue;
                }
                b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' | b'`' | b'{' | b'}' | b'#' | b'\n' => return None,
                _ => {}
            },
        }
        i += 1;
    }
    parts.push(command[start..].trim());
    quote.is_none().then_some(parts)
}

fn is_win_path_next(b: Option<&u8>) -> bool {
    b.is_some_and(|n| !n.is_ascii() || n.is_ascii_alphanumeric() || b"._-*".contains(n))
}

/// Whether `s` has a backslash that may escape something. With `win`, one before
/// a path character (`crates\foo`, `.\x`, `sub\*.rs`) is a separator instead.
fn escapes(s: &str, win: bool) -> bool {
    let b = s.as_bytes();
    (0..b.len()).any(|i| b[i] == b'\\' && !(win && is_win_path_next(b.get(i + 1))))
}

/// Single-quote `s` for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A step the PreToolUse hook pipes through `cli filter`: a recognised
/// build/test/lint command whose flags don't ask for raw or machine output.
fn filterable(step: &str) -> bool {
    const RAW: &[&str] = &[
        "--message-format", "--nocapture", "--show-output", "--format", "--json", "-json", "--list", "--watch", "--help",
        "-h", "--version", "-V", "--explain", "-s", "--capture",
    ];
    kind(step) != Kind::Generic
        && !words(step).iter().any(|(_, w)| RAW.iter().any(|f| w == f || w.strip_prefix(f).is_some_and(|r| r.starts_with('='))))
}

/// After a filtered step: fails when the step itself exited non-zero. bash sets `PIPESTATUS`, zsh `pipestatus`;
/// a shell with neither gets `[ "" = 0 ]`, which stops the chain.
const STATUS_GUARD: &str = r#" && [ "${PIPESTATUS[0]:-${pipestatus[1]}}" = 0 ]"#;

/// `command` with each filterable step of a plain command or `&&` chain turned
/// into `STEP 2>&1 | EXE cli filter 'STEP' && [ "${PIPESTATUS[0]:-${pipestatus[1]}}" = 0 ]`
/// (cargo builds get JSON diagnostics): the filter judges the output text, and the guard keeps the
/// step's own non-zero exit in bash and zsh; other steps stay as written. A trailing `2>&1` on a step is dropped (the
/// rewrite adds its own); any other redirection or pipe leaves the command alone.
/// `None` when nothing would change.
fn rewrite(command: &str, exe: &str) -> Option<String> {
    let command = command.trim();
    let parts = and_parts(command, true).filter(|_| !command.contains("agyfast-rs"))?;
    if parts.len() > 1 {
        chain_steps(parts.clone(), cfg!(windows))?;
    }
    // Unquoted when it needs no quotes, so the allow rule is the same text however the host tokenises it.
    let exe = if exe.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b)) { exe.to_string() } else { sh_quote(exe) };
    let steps: Vec<String> = parts
        .iter()
        .map(|&p| match filterable(p) {
            true => {
                let p = p.strip_suffix("2>&1").map_or(p, str::trim_end);
                // The original command leads the pipeline, so the host's permission rules for it still match.
                format!("{} 2>&1 | {exe} cli filter {}{STATUS_GUARD}", inject_json(p).as_deref().unwrap_or(p), sh_quote(p))
            }
            false => p.to_string(),
        })
        .collect();
    parts.iter().any(|p| filterable(p)).then(|| steps.join(" && "))
}

/// Claude Code `PreToolUse` response rewriting a Bash call, or `None` to leave
/// it alone (any unexpected shape included). Never sets `permissionDecision`.
fn pre_bash(payload: &str, exe: &str) -> Option<Value> {
    let p: Value = serde_json::from_str(payload.trim_start_matches('\u{feff}')).ok()?;
    if p["tool_name"] != "Bash" {
        return None;
    }
    let mut input = p["tool_input"].as_object()?.clone();
    if !matches!(input.get("run_in_background"), None | Some(Value::Null | Value::Bool(false))) {
        return None;
    }
    let command = rewrite(input.get("command")?.as_str()?, exe)?;
    input.insert("command".into(), command.into());
    Some(serde_json::json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": input}}))
}

/// `agyfast-rs hook pre-bash`: read the hook payload on stdin, print the rewrite or nothing.
pub fn pre_bash_hook() {
    let exe = std::env::current_exe().ok();
    // The bounded reader answers once a complete object arrived, even if the host keeps stdin open.
    if let Some(payload) = crate::tools::snapshot::read_payload().map(|v| v.to_string())
        && let Some(out) = exe.as_deref().and_then(Path::to_str).and_then(|exe| pre_bash(&payload, exe))
    {
        println!("{out}");
    }
}

/// `agyfast-rs cli filter`: compress `raw`, the captured output of `command`, under a
/// status line; pass or fail is judged from the output.
pub fn filter(command: &str, raw: &str) -> (String, bool) {
    let (k, out) = (kind(command), clean(raw));
    // A JSON build with no result line was killed or cut; `-q $X` builds without JSON print nothing on success.
    // Empty output of a quiet build is a text-mode success or a JSON build killed before its first record: no verdict.
    // A test run that printed nothing (a crash, or killed) is no pass either; silent linters keep their PASS.
    let unjudged = out.trim().is_empty()
        && (k == Kind::Tests || k == Kind::Cargo && words(command).iter().any(|(_, w)| matches!(*w, "-q" | "--quiet")));
    let failed = failed(k, &out).filter(|_| !unjudged).map(|f| {
        f || (k == Kind::Cargo && inject_json(command).is_some() && !out.contains("Finished ")
            // a parsed record, not the text: a stream cut inside its last line has no result
            && !out.lines().any(|l| l.contains("\"build-finished\"") && serde_json::from_str::<Value>(l).is_ok()))
    });
    let text = match failed {
        None => format!("[agyfast-rs] {command} (status not judged)\n{}", generic(&out)),
        Some(false) => format!("[agyfast-rs PASS] {command}: {}", summary(&compress(k, &out, budget::CAP))),
        Some(true) => {
            let top = format!("[agyfast-rs FAIL] {command}\n");
            let body = compress_failed(k, &out, budget::CAP.saturating_sub(top.len()));
            top + if body.trim().is_empty() { "(no output)" } else { &body }
        }
    };
    (budget::fold(&text, budget::CAP), failed == Some(true))
}

/// Whether output of this kind shows failure; `None` when the kind gives no verdict.
fn failed(kind: Kind, out: &str) -> Option<bool> {
    let error_line = |l: &str| l.starts_with("error:") || l.starts_with("error[");
    let startup_err = |l: &str| {
        l.contains("command not found")
            || (l.contains("sh: ") && l.ends_with(": not found"))
            || l.contains("is not recognized as an internal or external command")
            || (l.starts_with("ERROR:") && l.contains("not found"))
            || (l.starts_with("go: ") && (l.contains("not found") || l.contains("cannot find")))
            // argparse usage errors (`pytest: error: unrecognized arguments`); a bare program name only, not `file:12: error: ` log text
            || l.split_once(": error: ").is_some_and(|(prog, _)| !prog.is_empty() && !prog.contains([' ', ':']))
            || l.starts_with("ImportError while loading conftest")
            || l.starts_with("Oops! Something went wrong") // eslint crash
            || (l.contains("No test files found") || l.contains("No tests found")) && !l.contains("exiting with code 0") // vitest, jest; `--passWithNoTests` exits 0
            || l.starts_with("ESLint found too many warnings")
            || l.starts_with("INTERNALERROR>")
            || l.starts_with("ERROR: Wrong expression passed to") || l.starts_with("ERROR: Unknown marker") // pytest exit 4
            // pytest's summary only (`no tests ran in 0.01s`, `no tests collected (5 deselected)`), not test output that starts alike
            || { let s = l.trim_matches(['=', ' ']); ["no tests ran", "no tests collected"].iter().filter_map(|p| s.strip_prefix(p)).any(|r| r.is_empty() || r.starts_with(" in ") || r.starts_with(" (")) }
            // pytest summary that is only `N deselected`, optionally `, N warning(s)`, then ` in ...` (also -q)
            || l.trim_matches(['=', ' ']).split_once(" in ").is_some_and(|(c, _)| {
                let mut p = c.split(", ");
                p.next().and_then(|d| d.strip_suffix(" deselected")).is_some_and(|n| n.parse::<u64>().is_ok()) && p.all(|x| x.contains("warning"))
            })
    };
    let passing_line = |l: &str| {
        l.ends_with(" ... ok") || l.ends_with(" PASSED") || ["--- PASS", "=== RUN"].iter().any(|p| l.starts_with(p)) || l.starts_with(['✓', '✔', '√'])
    };
    // `5 failed`, `1 error`, `2 errors`: a non-zero count of failures.
    let counted = |l: &str| {
        let w: Vec<&str> = l.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).collect();
        w.windows(2).any(|p| p[0].parse::<u64>().is_ok_and(|n| n > 0) && matches!(p[1], "failed" | "failures" | "error" | "errors"))
    };
    Some(match kind {
        Kind::Generic => return None,
        // cargo's JSON stream ends with `build-finished`; without it (manifest or startup errors) error/missing-tool lines decide.
        Kind::Cargo => match out.lines().filter(|l| l.contains("\"build-finished\"")).filter_map(|l| serde_json::from_str::<Value>(l).ok()).next_back() {
            Some(v) => v["success"] != true,
            None => out.lines().map(str::trim).any(|t| error_line(t) || startup_err(t)),
        },
        Kind::Tests | Kind::Lint => out.lines().map(str::trim).any(|t| {
            !passing_line(t)
                && (error_line(t)
                    || startup_err(t)
                    || t == "FAIL"
                    || ["test result: FAILED", "FAILED ", "FAIL ", "FAIL\t", "--- FAIL"].iter().any(|p| t.starts_with(p))
                    || t.contains("error TS")
                    || counted(t))
        }),
    })
}

/// Run chain steps in order until one fails, all within `wait` (`timeout` is the reported limit).
fn execute_chain(steps: &[Step], dir: &Path, timeout: u64, wait: Duration) -> Run {
    let (start, base) = (Instant::now(), dir.to_path_buf());
    let deadline = start + wait;
    let (mut dir, mut status, mut done) = (dir.to_path_buf(), Status::Pass, Vec::new());
    for step in steps {
        match step {
            Step::Run(c) if status != Status::Pass => done.push((c.to_string(), None)),
            Step::Run(c) => {
                let r = execute_one(c, &dir, timeout, deadline.saturating_duration_since(Instant::now()));
                status = r.status.clone();
                done.push((c.to_string(), Some(r)));
            }
            Step::Cd(_) if status != Status::Pass => {}
            Step::Cd(d) => {
                dir = dir.join(d);
                if !dir.is_dir() {
                    status = Status::Fail(format!("cd: no such directory: {d}"));
                }
            }
        }
    }
    let ms = start.elapsed().as_millis();
    Run { status, ms, out: String::new(), kind: Kind::Generic, injected: false, timeout, allowed: wait, steps: done, command: String::new(), dir: base }
}

fn spawn_and_wait(command: &str, dir: &Path, timeout: Duration) -> std::io::Result<(Status, String)> {
    #[cfg(windows)]
    if let Some(e) = shell_problem(command, dir, find_sh().is_some()) {
        return Err(std::io::Error::other(e));
    }
    // One temp file for stdout and stderr: interleaved, and no pipe can fill up and deadlock.
    let mut file = tempfile::tempfile()?;
    let mut cmd = shell(command);
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file.try_clone()?);
    // CI=1 keeps test runners out of watch mode; `CI= cmd` clears it for one command.
    for (k, v) in [("GIT_TERMINAL_PROMPT", "0"), ("GCM_INTERACTIVE", "never"), ("CI", "1")] {
        if std::env::var_os(k).is_none() {
            cmd.env(k, v);
        }
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn()?;
    drop(cmd);
    #[cfg(unix)]
    let slot = track(child.id() as i32);
    let status = wait_capped(&mut child, &file, timeout);
    #[cfg(unix)]
    if let Some(s) = slot {
        s.store(0, Ordering::SeqCst);
    }
    Ok((status?, read_capped(&mut file)?))
}

/// Wait for `child` up to `timeout`, killing its group early if `out` grows past `OUTPUT_CAP`.
fn wait_capped(child: &mut Child, out: &File, timeout: Duration) -> std::io::Result<Status> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Some(s) = child.wait_timeout(left.min(Duration::from_millis(250)))? {
            return Ok(exit_status(s));
        }
        let status = if out.metadata()?.len() > OUTPUT_CAP {
            Status::Fail(format!("output over {} MiB, killed", OUTPUT_CAP >> 20))
        } else if Instant::now() >= deadline {
            Status::Timeout
        } else {
            continue;
        };
        kill_group(child);
        child.wait()?;
        return Ok(status);
    }
}

/// Process groups of running commands, killed by `on_signal` so no child outlives us.
#[cfg(unix)]
static LIVE: [AtomicI32; 64] = [const { AtomicI32::new(0) }; 64];

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // Async-signal-safe only: atomic loads, kill, _exit.
    for s in &LIVE {
        let g = s.load(Ordering::SeqCst);
        if g > 0 {
            // SAFETY: plain syscalls.
            unsafe { libc::kill(-g, libc::SIGKILL) };
        }
    }
    unsafe { libc::_exit(128 + sig) };
}

/// Record a live process group (installing the signal handler once); `None` when all slots are taken.
#[cfg(unix)]
fn track(pgid: i32) -> Option<&'static AtomicI32> {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: on_signal is async-signal-safe; a signal the parent ignored (nohup) stays ignored.
            unsafe {
                if libc::signal(sig, on_signal as *const () as libc::sighandler_t) == libc::SIG_IGN {
                    libc::signal(sig, libc::SIG_IGN);
                }
            }
        }
    });
    LIVE.iter().find(|s| s.compare_exchange(0, pgid, Ordering::SeqCst, Ordering::SeqCst).is_ok())
}

#[cfg(not(windows))]
fn shell(command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    cmd
}

#[cfg_attr(not(windows), allow(dead_code))]
fn needs_sh(command: &str) -> bool {
    const POSIX_CMD: &[&str] = &[
        "true", "false", "sleep", "test", "[", "seq", "export", "source", ".", "unset", "if", "for", "while",
        "until", "case", "sh", "bash", "env", "printf", "touch", "rm", "cp", "mv", "ls", "cat", "head", "tail",
        "grep", "sed", "awk", "wc", "which", "pwd", "xargs", "tee", "diff", "chmod",
    ];
    let b = command.as_bytes();
    let (mut segs, mut start, mut in_dq, mut i) = (Vec::new(), 0, false, 0);
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            in_dq = !in_dq;
        } else if !in_dq {
            match c {
                b'\'' | b';' | b'$' | b'`' | b'{' | b'}' | b'\n' => return true,
                b'\\' if !is_win_path_next(b.get(i + 1)) => return true,
                b'/' if command[i..].starts_with("/dev/null") => return true,
                b'|' | b'&' => {
                    segs.push(&command[start..i]);
                    if b.get(i + 1) == Some(&c) {
                        i += 1;
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    segs.push(&command[start..]);
    segs.into_iter().any(|seg| {
        seg.split_whitespace().next().is_some_and(|first| {
            is_env_assign(first) || (!first.starts_with('"') && first.contains('/')) || POSIX_CMD.contains(&first)
        })
    })
}

#[cfg(windows)]
fn find_sh() -> Option<&'static PathBuf> {
    static SH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    SH.get_or_init(|| {
        let var = std::env::var_os;
        let git_exe = |d: &Path| d.join("git.exe").is_file();
        sh_candidates(var("PATH").as_deref(), var("ProgramFiles").as_deref(), var("LOCALAPPDATA").as_deref(), git_exe)
            .into_iter()
            .find(|p| p.is_file())
    })
    .as_ref()
}

/// Where `sh.exe` may be, in search order: each `PATH` dir; `bin` and `usr\bin` beside each `PATH` dir
/// holding `git.exe` (Git's `cmd` dir); `%ProgramFiles%\Git`; `%LOCALAPPDATA%\Programs\Git`.
#[cfg_attr(not(windows), allow(dead_code))]
fn sh_candidates(path: Option<&OsStr>, program_files: Option<&OsStr>, local_app_data: Option<&OsStr>, has_git: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let dirs: Vec<PathBuf> = path.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    let git_root = |root: &Path| [root.join("bin").join("sh.exe"), root.join("usr").join("bin").join("sh.exe")];
    let mut out: Vec<PathBuf> = dirs.iter().map(|d| d.join("sh.exe")).collect();
    out.extend(dirs.iter().filter(|d| has_git(d)).filter_map(|d| d.parent()).flat_map(git_root));
    out.extend(program_files.map(|p| Path::new(p).join("Git")).iter().flat_map(|r| git_root(r)));
    out.extend(local_app_data.map(|p| Path::new(p).join("Programs").join("Git")).iter().flat_map(|r| git_root(r)));
    out
}

/// Why `command` must not run on Windows, or `None`: it needs a POSIX shell and none was found, or
/// it would run under `cmd.exe` in a UNC directory (cmd.exe then falls back to the Windows directory).
#[cfg_attr(not(windows), allow(dead_code))]
fn shell_problem(command: &str, dir: &Path, has_sh: bool) -> Option<String> {
    let sh = needs_sh(command);
    if sh && !has_sh {
        return Some("no sh.exe found, and this command needs a POSIX shell (several lines, POSIX syntax or a POSIX tool); install Git for Windows (https://git-scm.com) or put its sh.exe on PATH, or rewrite it for cmd.exe".into());
    }
    let d = dir.to_string_lossy().replace('/', "\\");
    let unc = d.starts_with(r"\\?\UNC\") || (d.starts_with(r"\\") && !d.starts_with(r"\\?\") && !d.starts_with(r"\\.\"));
    (!sh && unc).then(|| format!("cmd.exe cannot run in the UNC directory {}; map a drive letter to it or install Git for Windows so sh.exe is used", dir.display()))
}

/// Windows runs plain commands directly via `cmd.exe` so `\` paths and NTSTATUS exit
/// codes stay intact; commands using POSIX syntax or utilities use `sh.exe` if installed.
#[cfg(windows)]
fn shell(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    if needs_sh(command)
        && let Some(sh) = find_sh()
    {
        let mut cmd = Command::new(sh);
        cmd.arg("-c").arg(command);
        if let Some(dir) = sh.parent() {
            let cur = std::env::var_os("PATH").unwrap_or_default();
            let mut paths: Vec<_> = std::env::split_paths(&cur).collect();
            if !paths.iter().any(|p| cwd::key(p) == cwd::key(dir)) {
                paths.push(dir.to_path_buf());
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("PATH", joined);
                }
            }
        }
        return cmd;
    }
    let mut cmd = Command::new(std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into()));
    // raw_arg: `/S` strips exactly the outer quotes, so the user's own quotes reach cmd untouched.
    cmd.args(["/D", "/S", "/C"]).raw_arg(format!("\"{command}\""));
    cmd
}

#[cfg(unix)]
fn kill_group(child: &mut Child) {
    // SAFETY: plain syscall; the child leads its own process group (process_group(0)).
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
}

#[cfg(not(unix))]
fn kill_group(child: &mut Child) {
    // shortcut: taskkill walks the live parent chain only, use a Job Object if orphaned grandchildren show up
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &child.id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
}

fn exit_status(s: ExitStatus) -> Status {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&s) {
        return Status::Fail(match sig {
            libc::SIGKILL => "SIGKILL - possible OOM".into(),
            libc::SIGSEGV => "SIGSEGV - segmentation fault".into(),
            libc::SIGABRT => "SIGABRT - process aborted".into(),
            libc::SIGTERM => "SIGTERM".into(),
            n => format!("signal {n}"),
        });
    }
    match s.code() {
        Some(0) => Status::Pass,
        Some(137) => Status::Fail("exit 137 / SIGKILL - possible OOM".into()),
        Some(139) => Status::Fail("exit 139 / SIGSEGV - segmentation fault".into()),
        Some(134) => Status::Fail("exit 134 / SIGABRT - process aborted".into()),
        Some(c) => Status::Fail(ntstatus(c).unwrap_or_else(|| format!("exit {c}"))),
        None => Status::Fail("exit ?".into()),
    }
}

/// `exit 0xC0000005 - access violation` for a Windows crash (NTSTATUS error) code.
fn ntstatus(code: i32) -> Option<String> {
    let n = code as u32;
    if n >> 28 != 0xC {
        return None; // a script's `exit -1` is not a crash
    }
    let name = match n {
        0xC000_0005 => " - access violation",
        0xC000_00FD => " - stack overflow",
        0xC000_0409 => " - stack buffer overrun",
        0xC000_0135 => " - DLL not found",
        0xC000_0142 => " - DLL init failed",
        0xC000_013A => " - interrupted (Ctrl+C)",
        _ => "",
    };
    Some(format!("exit {n:#010X}{name}"))
}

fn read_capped(f: &mut File) -> std::io::Result<String> {
    let len = f.seek(SeekFrom::End(0))?;
    f.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    if len <= READ_CAP {
        f.by_ref().take(READ_CAP).read_to_end(&mut buf)?;
    } else {
        // shortcut: runaway output keeps its first 1 MiB and last 15 MiB only; enough for any summary.
        f.by_ref().take(1 << 20).read_to_end(&mut buf)?;
        buf.extend_from_slice(format!("\n... [{} bytes of output omitted] ...\n", len - READ_CAP).as_bytes());
        f.seek(SeekFrom::Start(len - (READ_CAP - (1 << 20))))?;
        f.by_ref().take(READ_CAP - (1 << 20)).read_to_end(&mut buf)?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Strip ANSI escapes, keep only the last frame of `\r` progress redraws,
/// trim line ends and collapse blank-line runs.
fn clean(s: &str) -> String {
    // `blank`: nothing kept yet, or the last kept line is empty (so the output then ends with its `\n`).
    let (mut out, mut blank) = (String::with_capacity(s.len()), true);
    for line in s.trim_start_matches('\u{feff}').split('\n') {
        let frame = line.rsplit('\r').map(strip_ansi).find(|f| !f.trim().is_empty()).unwrap_or_default();
        let frame = frame.trim_end();
        if !(frame.is_empty() && blank) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(frame);
            blank = frame.is_empty();
        }
    }
    if blank {
        out.pop(); // the separator before a trailing empty line
    }
    out
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => while it.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
            Some('(' | ')' | '*' | '+') => {
                it.next(); // charset designator, e.g. `ESC ( B`
            }
            Some(']') => {
                while let Some(c) = it.next() {
                    if c == '\x07' || (c == '\x1b' && it.next().is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Shell-ish words with their byte offsets; quotes group but are kept.
fn words(s: &str) -> Vec<(usize, &str)> {
    let (mut out, mut start, mut quote) = (Vec::new(), None, None);
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c.is_whitespace() => {
                if let Some(st) = start.take() {
                    out.push((st, &s[st..i]));
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
                start.get_or_insert(i);
            }
        }
    }
    if let Some(st) = start {
        out.push((st, &s[st..]));
    }
    out
}

fn is_env_assign(w: &str) -> bool {
    w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// Index of the real program word, past `VAR=value`, `env` and runner wrappers.
fn program(w: &[(usize, &str)]) -> usize {
    let word = |i: usize| w.get(i).map_or("", |x| x.1);
    let mut i = 0;
    loop {
        let cur = word(i);
        i += match (basename(cur).to_ascii_lowercase().as_str(), word(i + 1)) {
            _ if is_env_assign(cur) => 1,
            _ if cur.starts_with('-') && i > 0 => 1, // wrapper flags such as `npx --yes`; raw word, as basename cuts `--prefix=./a/b`
            ("env" | "npx" | "bunx" | "pnpx" | "yarn", _) => 1,
            ("pnpm" | "bun", "exec" | "dlx" | "x") | ("uv" | "poetry" | "pipenv" | "hatch", "run") => 2,
            (p, "-m") if p.starts_with("python") => 2,
            _ => return i,
        };
    }
}

/// Program name of a path word: `"C:\x\cargo.exe"` and `.\bin\eslint.cmd` give `cargo` and `eslint`.
fn basename(word: &str) -> &str {
    let w = word.trim_matches(['\'', '"']);
    let w = w.rsplit(['/', '\\']).next().unwrap_or(w);
    w.rsplit_once('.').filter(|(_, e)| ["exe", "cmd", "bat"].iter().any(|x| e.eq_ignore_ascii_case(x))).map_or(w, |(s, _)| s)
}

/// Index of the cargo subcommand word when `w[i]` is `cargo`.
fn cargo_sub(w: &[(usize, &str)], i: usize) -> Option<usize> {
    basename(w.get(i)?.1).eq_ignore_ascii_case("cargo").then_some(())?;
    let mut j = i + 1;
    while let Some(&(_, arg)) = w.get(j) {
        if matches!(arg, "-C" | "--config" | "--color" | "-Z" | "--explain") {
            j += 2;
        } else if arg.starts_with(['+', '-']) {
            j += 1;
        } else {
            return Some(j);
        }
    }
    None
}

/// Slice of `command` after the last unquoted `&&` and before the first unquoted `|`.
fn last_step(command: &str) -> &str {
    let b = command.as_bytes();
    let (mut start, mut pipe, mut quote, mut i) = (0, None, None, 0);
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(b'"') if c == b'\\' && matches!(b.get(i + 1), Some(b'"' | b'\\')) => {
                i += 2;
                continue;
            }
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                b'\'' | b'"' => quote = Some(c),
                b'&' if b.get(i + 1) == Some(&b'&') => {
                    i += 2;
                    start = i;
                    pipe = None;
                    continue;
                }
                b'|' => {
                    pipe.get_or_insert(i);
                }
                _ => {}
            },
        }
        i += 1;
    }
    &command[start..pipe.unwrap_or(command.len())]
}

/// Compressor for a command, judged by its last `&&` step before any pipe.
fn kind(command: &str) -> Kind {
    let w = words(last_step(command));
    let i = program(&w);
    let word = |j: usize| w.get(j).map_or("", |x| x.1);
    if let Some(j) = cargo_sub(&w, i) {
        return match word(j) {
            "check" | "clippy" | "build" | "c" | "b" => Kind::Cargo,
            "test" | "t" | "nextest" => Kind::Tests,
            _ => Kind::Generic,
        };
    }
    match (basename(word(i)).to_ascii_lowercase().as_str(), word(i + 1)) {
        ("pytest" | "py.test" | "vitest" | "jest", _) | ("go", "test") => Kind::Tests,
        ("tsc" | "vue-tsc" | "eslint" | "biome", _) => Kind::Lint,
        _ => Kind::Generic,
    }
}

/// `cargo check|clippy|build ...` with `--message-format=json` right after the
/// subcommand (so before any `--`), only for a single plain invocation.
fn inject_json(command: &str) -> Option<String> {
    if command.contains(|c| "|&;<>`$(){}\n".contains(c)) || escapes(command, cfg!(windows)) || command.contains("--message-format") {
        return None;
    }
    let w = words(command);
    let (at, sub) = w[cargo_sub(&w, program(&w))?];
    if !matches!(sub, "check" | "clippy" | "build" | "c" | "b") {
        return None;
    }
    let end = at + sub.len();
    Some(format!("{} --message-format=json{}", &command[..end], &command[end..]))
}

/// `max` is the space the result should fit; only cargo diagnostics adapt to it.
fn compress(kind: Kind, out: &str, max: usize) -> String {
    match kind {
        Kind::Cargo => compress_cargo(out, max),
        Kind::Tests => compress_tests(out),
        Kind::Lint => compress_lint(out),
        Kind::Generic => generic(out),
    }
}

/// Keep `head` and `tail` lines around an omission marker; blank runs collapse.
fn fold_lines(mut lines: Vec<&str>, head: usize, tail: usize) -> String {
    lines.dedup_by(|a, b| a.trim().is_empty() && b.trim().is_empty());
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    if lines.len() <= head + tail + 1 {
        return lines.join("\n");
    }
    let omitted = lines.len() - head - tail;
    format!("{}\n... [{omitted} lines omitted] ...\n{}", lines[..head].join("\n"), lines[lines.len() - tail..].join("\n"))
}

/// Head-tail fold favouring the tail, where summaries and final errors live.
fn generic(out: &str) -> String {
    fold_lines(out.lines().collect(), 15, 60)
}

fn cargo_noise(line: &str) -> bool {
    const STATUS: &[&str] = &[
        "Compiling ", "Checking ", "Finished ", "Fresh ", "Blocking ", "Downloading ", "Downloaded ", "Updating ",
        "Locking ", "Adding ", "Building ", "Documenting ", "Doc-tests ", "Waiting ", "Packaging ", "Running ",
    ];
    let t = line.trim_start();
    STATUS.iter().any(|p| t.starts_with(p))
        || t.starts_with("error: could not compile")
        || t.starts_with("warning: build failed")
        || (t.starts_with("warning: `") && t.contains(" generated "))
}

/// Cargo with `--message-format=json`: one line per diagnostic, errors first,
/// deduplicated, plus counts. Without JSON diagnostics, falls back to the text.
/// Each distinct location gets its source line underneath while the result fits `max`.
fn compress_cargo(out: &str, max: usize) -> String {
    let (mut errors, mut warnings, mut text) = (Vec::new(), Vec::new(), Vec::new());
    for line in out.lines() {
        if let Some(v) = line.starts_with('{').then(|| serde_json::from_str::<Value>(line).ok()).flatten() {
            if v["reason"] == "compiler-message" {
                let m = &v["message"];
                let level = m["level"].as_str().unwrap_or("");
                let bucket = if level.starts_with("error") {
                    &mut errors
                } else if level == "warning" {
                    &mut warnings
                } else {
                    continue;
                };
                let msg = m["message"].as_str().unwrap_or("");
                if !msg.starts_with("aborting due to") && !msg.ends_with(" emitted") {
                    bucket.push(diagnostic(m));
                }
            }
        } else if !cargo_noise(line) {
            text.push(line);
        }
    }
    let mut seen = HashSet::new();
    errors.retain(|d| seen.insert(d.0.clone()));
    warnings.retain(|d| seen.insert(d.0.clone()));
    let mut at = HashSet::new(); // one source line per file:line, errors claim it first
    for d in errors.iter_mut().chain(warnings.iter_mut()) {
        if d.1.as_ref().is_some_and(|(key, _)| !at.insert(key.clone())) {
            d.1 = None;
        }
    }
    let (e, w) = (errors.len(), warnings.len());
    // Without compiler errors, other text (build-script or manifest failures) explains the outcome.
    let rest = if e == 0 { generic(&text.join("\n")) } else { String::new() };
    let render = |error_src: bool, warning_src: bool| {
        let mut lines = Vec::new();
        for (diags, src) in [(&errors, error_src), (&warnings, warning_src)] {
            for (line, source, notes) in diags {
                lines.push(line.clone());
                if src && !notes.is_empty() {
                    lines.push(notes.clone());
                }
                if let Some((_, code)) = source.as_ref().filter(|_| src) {
                    lines.push(format!("  > {code}"));
                }
            }
        }
        if !rest.trim().is_empty() {
            lines.push(rest.clone());
        }
        if e + w > 0 || lines.is_empty() {
            let s = |n: usize| if n == 1 { "" } else { "s" };
            lines.push(format!("{e} error{}, {w} warning{}", s(e), s(w)));
        }
        lines.join("\n")
    };
    // Source text goes first when space is short (warnings' before errors'), never a location.
    [(true, true), (true, false)].into_iter().map(|(a, b)| render(a, b)).find(|s| s.len() <= max).unwrap_or_else(|| render(false, false))
}

/// `file:line:col [code] message: label | suggested_fix`, plus the primary
/// span's `file:line` and trimmed source line (none for a warning whose
/// machine-applicable fix already says what to change).
fn diagnostic(m: &Value) -> (String, Option<(String, String)>, String) {
    let one_line = |s: &str| s.replace('\n', "\\n");
    let span = m["spans"].as_array().and_then(|s| s.iter().find(|s| s["is_primary"] == true));
    let mut line = span.map_or(String::new(), |s| {
        format!("{}:{}:{} ", s["file_name"].as_str().unwrap_or("?"), s["line_start"], s["column_start"])
    });
    if let Some(code) = m["code"]["code"].as_str() {
        line += &format!("[{code}] ");
    }
    line += &one_line(m["message"].as_str().unwrap_or(""));
    if let Some(label) = span.and_then(|s| s["label"].as_str()) {
        line += &format!(": {}", one_line(label));
    }
    let fix = m["children"].as_array().into_iter().flatten().find_map(|c| {
        let repl: Vec<&str> = c["spans"]
            .as_array()?
            .iter()
            .filter(|s| s["suggestion_applicability"] == "MachineApplicable")
            .filter_map(|s| s["suggested_replacement"].as_str())
            .collect();
        if repl.is_empty() {
            return None;
        }
        let shown: Vec<String> = repl.iter().filter(|r| !r.is_empty()).map(|r| format!("`{}`", one_line(r))).collect();
        let msg = one_line(c["message"].as_str().unwrap_or("fix"));
        Some(if shown.is_empty() { msg } else { format!("{msg}: {}", shown.join(", ")) })
    });
    let source = span.filter(|_| fix.is_none() || m["level"] != "warning").and_then(|s| {
        Some((format!("{}:{}", s["file_name"].as_str()?, s["line_start"]), source_line(&s["text"][0])?))
    });
    if let Some(fix) = fix {
        line += &format!(" | {fix}");
    }
    // A spanless error (a linker failure) says what went wrong only in its notes; the linker
    // command line (`"cc" "-arch" ...`) and its "arguments are omitted" hint are noise.
    let mut notes = String::new();
    if span.is_none() && m["level"].as_str().is_some_and(|l| l.starts_with("error")) {
        for c in m["children"].as_array().into_iter().flatten().filter(|c| c["level"] == "note") {
            let note = c["message"].as_str().unwrap_or("").replace("\r\n", "\n");
            let argv = note.lines().next().is_some_and(|l| l.contains("\" \""));
            if !argv && !note.starts_with("some arguments are omitted") && !note.trim().is_empty() {
                notes += &format!("{}  {}", if notes.is_empty() { "" } else { "\n" }, fold_lines(note.trim_end().lines().collect(), 15, 5).replace('\n', "\n  "));
            }
        }
    }
    (line, source, notes)
}

/// A span's source line without indentation, cut to 100 chars around the highlight.
fn source_line(t: &Value) -> Option<String> {
    const MAX: usize = 100;
    let raw = t["text"].as_str()?;
    let lead = raw.chars().take_while(|c| c.is_whitespace()).count();
    let chars: Vec<char> = raw.trim().chars().collect();
    if chars.is_empty() {
        return None;
    }
    if chars.len() <= MAX {
        return Some(chars.into_iter().collect());
    }
    // highlight_start is a 1-based char column of the untrimmed line.
    let hl = (t["highlight_start"].as_u64().unwrap_or(1) as usize).saturating_sub(1 + lead);
    let start = hl.saturating_sub(MAX / 4).min(chars.len() - MAX);
    let cut: String = chars[start..start + MAX].iter().collect();
    Some(format!("{}{cut}{}", if start > 0 { "…" } else { "" }, if start + MAX < chars.len() { "…" } else { "" }))
}

/// cargo test / pytest / go test / vitest / jest: drop passing tests and
/// progress, keep failures, traces and the summary.
fn compress_tests(out: &str) -> String {
    fold_lines(out.lines().filter(|l| !test_noise(l)).collect(), 30, 50)
}

fn test_noise(line: &str) -> bool {
    let t = line.trim();
    let frame = t.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start();
    let labelled_caret = frame.contains('^') && !frame.rsplit('^').next().unwrap_or("").trim().is_empty();
    cargo_noise(line)
        || (t.starts_with("test ") && (t.ends_with(" ... ok") || t.ends_with(" ... ignored")))
        || (t.starts_with("running ") && (t.ends_with(" tests") || t.ends_with(" test")))
        || ["=== RUN", "=== PAUSE", "=== CONT", "--- PASS", "PASS ", "✓", "✔", "√", "= note:"].iter().any(|p| t.starts_with(p))
        // rustc code frames go, except caret lines carrying a label; the `-->` location stays
        || (frame.starts_with('|') && !labelled_caret)
        || t.starts_with("For more information about this error")
        || t.ends_with(" PASSED")
        || t.ends_with("[no test files]")
        || (t.ends_with("%]") && !t.contains("FAIL") && !t.contains("ERROR"))
        || (t.starts_with("at ") && (t.contains("node_modules") || t.contains("node:internal")))
}

/// tsc / eslint / biome: keep diagnostic lines, file headers and summaries.
fn compress_lint(out: &str) -> String {
    let keep = |line: &str| {
        let t = line.trim();
        let lower = t.to_lowercase();
        let first = t.split_whitespace().next().unwrap_or("");
        let located = first.contains('.')
            && first.split([':', '(']).skip(1).any(|n| n.starts_with(|c: char| c.is_ascii_digit()));
        // A path may hold spaces in its folders, not in its file name: `/Users/Jane Doe/app/a.ts`.
        let path = |p: &str| !p.contains("://") && p.rsplit(['/', '\\']).next().is_some_and(|n| n.contains('.') && !n.contains(char::is_whitespace));
        let absolute = t.starts_with(['/', '\\']) || t.get(1..3).is_some_and(|s| s == ":\\" || s == ":/");
        let file_header =
            !line.starts_with(char::is_whitespace) && t.contains(['/', '\\']) && t.contains('.') && (!t.contains(' ') || (absolute && path(t)));
        !t.contains('│')
            && (located
                || file_header
                || t.contains('━') // Biome header bars, incl. format and organizeImports headers
                || ["error", "warning", "problem"].iter().any(|w| lower.contains(w))
                || t.starts_with(['×', '✖'])
                || t.starts_with("Found ")
                || t.starts_with("Checked "))
    };
    let kept: Vec<&str> = out.lines().filter(|l| keep(l)).collect();
    if kept.is_empty() { generic(out) } else { fold_lines(kept, 40, 40) }
}

/// `compress` for a command that did not pass: per-test pass lines and runtime frames go, and long
/// test or generic output keeps windows around its error lines.
fn compress_failed(kind: Kind, out: &str, max: usize) -> String {
    let (head, tail) = match kind {
        Kind::Tests => (30, 50),
        Kind::Generic => (15, 60),
        _ => return compress(kind, out, max),
    };
    let lines = out.lines().filter(|l| !(test_pass_line(l.trim()) || runtime_frame(l) || (kind == Kind::Tests && test_noise(l))));
    failure_fold(lines.collect(), head, tail, max)
}

/// A line that only reports one passing test: node (`✔ name`, `ok N - name`), Go, unittest -v, pytest -v.
fn test_pass_line(t: &str) -> bool {
    let checked = t.strip_prefix(['✔', '✓']).is_some_and(|r| {
        let r = r.trim_start();
        !r.is_empty() && !r.starts_with(|c: char| c.is_ascii_digit()) && !r.starts_with("built") && !r.starts_with("done")
    });
    let tap = t.strip_prefix("ok ").and_then(|r| r.split_once(" - ")).is_some_and(|(n, _)| n.parse::<u64>().is_ok());
    checked || tap || t.starts_with("--- PASS:") || t.starts_with("=== RUN") || t.ends_with(" ... ok") || t.ends_with(" PASSED") || t.contains(" PASSED ")
}

fn runtime_frame(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("at ") && t.contains("node:internal")
}

/// Fold of failure output: over `head + tail + 1` lines, each error line with the line before and
/// three after, each root-cause line with the line before and eight after, and the last 15 lines;
/// the plain head-tail fold when no line matches. A windowed result fits `max`.
fn failure_fold(mut lines: Vec<&str>, head: usize, tail: usize, max: usize) -> String {
    lines.dedup_by(|a, b| a.trim().is_empty() && b.trim().is_empty());
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    let n = lines.len();
    if n <= head + tail + 1 {
        return lines.join("\n");
    }
    let mut keep = vec![false; n];
    let mut first = None;
    for (i, l) in lines.iter().enumerate() {
        let after = if root_cause(l) {
            8
        } else if error_line(l) {
            3
        } else {
            continue;
        };
        keep[i.saturating_sub(1)..=(i + after).min(n - 1)].fill(true);
        first.get_or_insert(i.saturating_sub(1));
    }
    let Some(first) = first else { return fold_lines(lines, head, tail) };
    keep[n - 15..].fill(true);
    let marker = |k: usize| format!("... [{k} lines omitted] ...");
    let mut out: Vec<String> = Vec::new();
    let mut gap = 0;
    for (l, k) in lines.iter().zip(&keep) {
        if !k {
            gap += 1;
            continue;
        }
        if gap > 0 {
            out.push(marker(gap));
            gap = 0;
        }
        out.push(l.to_string());
    }
    let out = out.join("\n");
    if out.len() <= max {
        return out;
    }
    if first >= n - 15 {
        return budget::fold(&out, max); // the only errors are in the kept tail
    }
    // Over its share: the first error cluster (28%) and the tail (72%), as upstream does.
    let end = (first..n - 15).find(|&i| !keep[i]).unwrap_or(n - 15);
    let lead = if first > 0 { format!("{}\n", marker(first)) } else { String::new() };
    let mid = if end < n - 15 { format!("\n{}\n", marker(n - 15 - end)) } else { "\n".to_string() };
    let room = max.saturating_sub(lead.len() + mid.len());
    let cluster = budget::fold(&lines[first..end].join("\n"), room * 28 / 100);
    let last = budget::fold(&lines[n - 15..].join("\n"), room - cluster.len());
    budget::fold(&format!("{lead}{cluster}{mid}{last}"), max)
}

/// Lowercased words: runs of letters, digits and `_`.
fn tokens(lower: &str) -> Vec<&str> {
    lower.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).collect()
}

fn positive(w: &str) -> bool {
    w.parse::<u64>().is_ok_and(|n| n > 0)
}

/// A line that names an error or failure, not counting `0 errors`, `no failures` or `Errors: 0`.
fn error_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    let t = lower.trim_start();
    let marked = |m: &[char]| t.strip_prefix(m).is_some_and(|r| r.starts_with(char::is_whitespace) && !r.trim().is_empty());
    if (t.starts_with("not ok") && !t[6..].starts_with(|c: char| c.is_alphanumeric()))
        || marked(&['✖', '✕', '✘', '✗', '×'])
        || (marked(&['●']) && t.trim_start_matches('●').trim() != "console")
        || ["caused by:", "application failed to start", "compilation error", "<<< failure", "<<< error"].iter().any(|p| lower.contains(p))
        || lower.match_indices("err!").any(|(i, _)| !lower[..i].ends_with(|c: char| c.is_alphanumeric()))
    {
        return true;
    }
    let w = tokens(&lower);
    (0..w.len()).any(|i| {
        let x = w[i];
        let next = w.get(i + 1).copied();
        let code = |p: char| x.strip_prefix(p).is_some_and(|d| d.len() == 4 && d.bytes().all(|b| b.is_ascii_digit()));
        let hit = matches!(x, "fail" | "failed" | "failing" | "failure" | "failures" | "traceback" | "panic" | "fatal" | "assertion" | "unexpected" | "undefined")
            || ["error", "errors", "exception"].iter().any(|s| x.ends_with(s))
            || code('e')
            || x.strip_prefix("ts").is_some_and(|d| d.len() == 4 && d.bytes().all(|b| b.is_ascii_digit()))
            || (x == "cannot" && next == Some("find"))
            || (x == "not" && next == Some("found"));
        hit && !(i > 0 && matches!(w[i - 1], "0" | "no")) && next != Some("0")
    })
}

/// A pytest `E` line with an assertion or an exception, `Caused by:`, a FAILURES/ERRORS banner, a compilation error.
fn root_cause(line: &str) -> bool {
    let lower = line.to_lowercase();
    let banner = line.trim().starts_with("===") && matches!(line.trim().trim_matches('=').trim(), "FAILURES" | "ERRORS");
    let pytest = line.strip_prefix('E').filter(|r| r.starts_with("  ")).map(str::trim_start).is_some_and(|r| {
        let word = r.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.')).next().unwrap_or("");
        (word == "assert")
            || (word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && ["Error", "Exception", "ErrorGroup", "ExceptionGroup"].iter().any(|s| word.ends_with(s)))
    });
    banner || pytest || ["caused by:", "compilation error", "application failed to start"].iter().any(|p| lower.contains(p))
}

/// ` [WARNING: 0 tests ran; N skipped; N warnings]` for a passing command's output, or nothing;
/// a count the shown summary already gives is left out.
fn marks(out: &str, shown: &str) -> String {
    let (mut zero, mut passed, mut skipped, mut warnings) = (false, false, 0u64, 0usize);
    for line in out.lines() {
        let t = line.trim();
        let header = ["# Subtest:", "▶ ", "=== RUN", "=== PAUSE", "=== CONT"].iter().any(|p| t.starts_with(p));
        if header || test_pass_line(t) {
            continue;
        }
        let lower = t.to_lowercase();
        // node's `ℹ tests 0` and TAP's `# pass 3` summary lines
        if let Some((key, n)) = lower.strip_prefix("ℹ ").or(lower.strip_prefix("# ")).and_then(|r| r.split_once(' ')).and_then(|(k, v)| Some((k, v.trim().parse::<u64>().ok()?))) {
            match key {
                "tests" => zero |= n == 0,
                "pass" => passed |= n > 0,
                "skipped" | "todo" => skipped = skipped.max(n),
                _ => {}
            }
        }
        let w = tokens(&lower);
        for p in w.windows(3) {
            let test = matches!(p[2], "test" | "tests");
            zero |= (matches!(p[0], "ran" | "running") && p[1] == "0" && test)
                || (p[0] == "collected" && p[1] == "0" && matches!(p[2], "item" | "items"))
                || (p[0] == "no" && matches!(p[1], "test" | "tests") && matches!(p[2], "ran" | "found" | "executed"))
                || (p[0] == "0" && matches!(p[1], "test" | "tests") && p[2] == "ran")
                || (p[0] == "test" && matches!(p[1], "file" | "files") && p[2] == "0");
            passed |= positive(p[0]) && matches!(p[1], "test" | "tests") && p[2] == "passed";
        }
        for p in w.windows(2) {
            passed |= positive(p[0]) && matches!(p[1], "passed" | "passing");
            if positive(p[0]) && matches!(p[1], "skipped" | "xfailed" | "todo") {
                skipped = skipped.max(p[0].parse().unwrap_or(0));
            }
        }
        let zero_warnings = w.windows(2).any(|p| matches!(p[0], "0" | "no") && matches!(p[1], "warning" | "warnings"));
        if warn_line(&lower) && !zero_warnings {
            warnings += 1;
        }
    }
    let shown_lower = shown.to_lowercase();
    let sw = tokens(&shown_lower);
    let mut notes = Vec::new();
    if zero && !passed {
        notes.push("WARNING: 0 tests ran".to_string());
    }
    if skipped > 0 && !sw.iter().any(|w| matches!(*w, "skipped" | "xfailed" | "todo")) {
        notes.push(format!("{skipped} skipped"));
    }
    // `2 warnings`, not `(9,1): warning`
    let counted = shown_lower.match_indices("warning").any(|(i, _)| {
        let b = shown_lower[..i].trim_end();
        let n = b.rsplit(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
        b.len() < i && positive(n) && !b[..b.len() - n.len()].ends_with(':')
    });
    if warnings > 0 && !counted && !(warnings == 1 && warn_line(&shown_lower)) {
        notes.push(format!("{warnings} warning{}", if warnings == 1 { "" } else { "s" }));
    }
    if notes.is_empty() { String::new() } else { format!(" [{}]", notes.join("; ")) }
}

/// A lowercased diagnostic warning line: `warning:`, `warning TS6133`, `warning[...]`, `warn:`, `DeprecationWarning:`.
fn warn_line(lower: &str) -> bool {
    let after = |p: &'static str| {
        lower.match_indices(p).filter(|(i, _)| lower[..*i].chars().next_back().is_none_or(char::is_whitespace)).map(move |(i, _)| &lower[i + p.len()..])
    };
    after("warning").any(|r| {
        let s = r.trim_start();
        s.starts_with(':') || (s.starts_with('[') && s.contains(']')) || (r.starts_with(char::is_whitespace) && s.strip_prefix("ts").is_some_and(|d| d.starts_with(|c: char| c.is_ascii_digit())))
    }) || after("warn").any(|r| r.trim_start().starts_with([':', '[']))
        || after("deprecationwarning").any(|r| r.trim_start().starts_with(':'))
        || after("circular").any(|r| r.starts_with(char::is_whitespace) && r.trim_start().starts_with("dependency"))
}

/// Whether a command line starts a process meant to keep running: a watch flag, a watcher, a framework's `dev`.
fn watch_mode(command: &str) -> bool {
    const OFF: &[&str] = &["", "false", "0", "no", "off"];
    const SHORT_W: &[&str] = &["tsc", "webpack", "rollup", "esbuild", "vite", "swc", "nodemon", "mocha", "parcel", "sass", "tailwindcss", "babel"];
    const VALUE_FLAGS: &[&str] = &[ // vitest's
        "-c", "--config", "-r", "--root", "--dir", "-t", "--testnamepattern", "--reporter", "--environment", "--pool", "--project", "--mode"];
    let w = words(last_step(command));
    let i = program(&w);
    let head = basename(w.get(i).map_or("", |x| x.1)).to_ascii_lowercase();
    let args: Vec<String> = w.iter().skip(i + 1).map(|x| x.1.to_ascii_lowercase()).take_while(|a| a != "--").collect();
    let (mut state, mut run, mut positional, mut k) = (None, false, None, 0);
    while k < args.len() {
        let a = args[k].as_str();
        let (flag, val) = a.split_once('=').map_or((a, None), |(f, v)| (f, Some(v)));
        let next_off = val.is_none() && args.get(k + 1).is_some_and(|n| OFF.contains(&n.as_str()));
        if matches!(a, "--help" | "-h" | "--version") {
            return false;
        } else if flag == "--run" {
            run = val.is_none_or(|v| !OFF.contains(&v));
        } else if matches!(flag, "--no-watch" | "--no-watchall" | "--no-watch-all" | "--no-watch-files") {
            state = Some(false);
        } else if matches!(flag, "--watch" | "--watchall" | "--watch-all" | "--watch-files") || (flag == "-w" && SHORT_W.contains(&head.as_str())) {
            state = Some(val.map_or(!next_off, |v| !OFF.contains(&v)));
            k += usize::from(next_off);
        } else if head == "vitest" && VALUE_FLAGS.contains(&a) {
            k += 1;
        } else if !a.starts_with('-') {
            positional.get_or_insert(a);
        }
        k += 1;
    }
    if head == "vitest" && run {
        return false;
    }
    if let Some(on) = state {
        return on;
    }
    match head.as_str() {
        "nodemon" | "ptw" | "pytest-watch" => true,
        "vitest" => !positional.is_some_and(|p| matches!(p, "run" | "bench" | "typecheck" | "list" | "related")),
        "vite" | "next" | "nuxt" | "astro" | "remix" => positional == Some("dev"),
        "tsx" | "parcel" => positional == Some("watch"),
        _ => cargo_sub(&w, i).and_then(|j| w.get(j)).is_some_and(|x| x.1 == "watch"),
    }
}

/// `\nSource context:` with up to three named source locations (innermost Python frame first), each
/// two lines either side, in at most `room` bytes; `None` for cargo, for output that already shows
/// code (`N | code`), or with less than 140 bytes of room.
fn source_context(r: &Run, body: &str, room: usize) -> Option<String> {
    let r = if r.steps.is_empty() { r } else { r.steps.iter().rev().find_map(|(_, s)| s.as_ref())? };
    let gutter = |l: &str| {
        let t = l.trim_start().trim_start_matches('>').trim_start();
        let rest = t.trim_start_matches(|c: char| c.is_ascii_digit());
        rest.len() < t.len() && rest.trim_start().starts_with(['|', '│'])
    };
    if room < 140 || r.kind == Kind::Cargo || body.lines().any(gutter) {
        return None;
    }
    let root = r.dir.canonicalize().ok()?;
    let mut out = String::from("\nSource context:");
    let mut shown = 0;
    for (paths, line) in locations(&r.out) {
        // The longest candidate that is a file wins: `my proj/a.py`, not a decoy `proj/a.py`.
        if let Some(s) = paths.iter().find_map(|p| snippet(&root, p, line)).filter(|s| out.len() + s.len() <= room) {
            out += &s;
            shown += 1;
            if shown == 3 {
                break;
            }
        }
    }
    (shown > 0).then_some(out)
}

/// Locations named by `File "p", line N` (innermost first), `p:N[:C]: msg` and `p(N[,C]): msg`: candidate
/// paths longest first (a path may hold spaces, so each tail after a space is a shorter guess) and the line.
fn locations(out: &str) -> Vec<(Vec<String>, usize)> {
    let (mut py, mut other) = (Vec::new(), Vec::new());
    for l in out.lines() {
        let t = l.trim_start();
        if let Some((p, rest)) = t.strip_prefix("File \"").and_then(|r| r.split_once("\", line ")) {
            let n = rest.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
            py.extend(n.parse().ok().map(|n| (vec![p.to_string()], n)));
            continue;
        }
        let b = t.as_bytes();
        let digits = |from: usize| from + b[from.min(b.len())..].iter().take_while(|c| c.is_ascii_digit()).count();
        let (mut i, mut from) = (0, 0);
        while i < b.len() {
            // The location suffix at `i`: `:N:`, `:N:C:` or `(N):` / `(N,C):` ending a word, and the byte after it.
            let end = digits(i + 1);
            let word_end = |at: usize| b.get(at).is_none_or(|c| c.is_ascii_whitespace());
            let found = match b[i] {
                b':' if end > i + 1 && b.get(end) == Some(&b':') => {
                    let col = digits(end + 1);
                    if word_end(end + 1) { Some(end + 1) } else { (col > end + 1 && b.get(col) == Some(&b':') && word_end(col + 1)).then_some(col + 1) }
                }
                b'(' if end > i + 1 => {
                    let close = if b.get(end) == Some(&b',') && digits(end + 1) > end + 1 { digits(end + 1) } else { end };
                    (t[close..].starts_with("):") && word_end(close + 2)).then_some(close + 2)
                }
                _ => None,
            };
            let Some(next) = found else {
                i += 1;
                continue;
            };
            let n = t[i + 1..end].parse().ok();
            // The path starts after the last opening quote or `: ` before it, else at the line start.
            let seg = &t[from..i];
            let start = [seg.rfind(['"', '\'', '`']).map(|q| q + 1), seg.rfind(": ").map(|c| c + 2)].into_iter().flatten().max().unwrap_or(0);
            let seg = seg[start..].trim();
            let tails = std::iter::once(seg).chain(seg.match_indices(' ').map(|(s, _)| seg[s + 1..].trim_start()));
            let paths: Vec<String> = tails.filter(|p| !p.is_empty()).map(String::from).collect();
            if let (Some(n), false) = (n, paths.is_empty()) {
                other.push((paths, n));
            }
            (i, from) = (next, next);
        }
    }
    py.reverse();
    let mut seen = HashSet::new();
    py.into_iter().chain(other).filter(|l| seen.insert(l.clone())).collect()
}

/// `\n@ path:a-b` and the numbered lines around `line`, the named one marked `>`; only for a text
/// regular file (a FIFO would block the read) under 512 KiB inside `root` whose name is not a secret.
fn snippet(root: &Path, path: &str, line: usize) -> Option<String> {
    let secret = |name: &str| {
        let n = name.to_ascii_lowercase();
        n.starts_with(".env") || matches!(n.as_str(), ".npmrc" | ".netrc") || n.starts_with("id_rsa") || n.starts_with("id_ed25519")
            || [".pem", ".key", ".p12", ".pfx"].iter().any(|e| n.ends_with(e))
    };
    let named = Path::new(path);
    let file = root.join(named).canonicalize().ok()?;
    let names = [named.file_name(), file.file_name()];
    if !file.starts_with(root) || names.iter().any(|n| n.and_then(|n| n.to_str()).is_none_or(secret)) || !file.metadata().is_ok_and(|m| m.is_file() && m.len() < 512 << 10) {
        return None;
    }
    let bytes = std::fs::read(&file).ok()?;
    let text = String::from_utf8(bytes).ok().filter(|t| !t.contains('\0'))?;
    let lines: Vec<&str> = text.lines().collect();
    if line == 0 || line > lines.len() {
        return None;
    }
    let (a, b) = (line.saturating_sub(2).max(1), (line + 2).min(lines.len()));
    let width = b.to_string().len();
    let shown = file.strip_prefix(root).unwrap_or(&file).display().to_string().replace('\\', "/");
    let mut s = format!("\n@ {shown}:{a}-{b}");
    for n in a..=b {
        let code: String = lines[n - 1].chars().take(160).collect();
        s += &format!("\n{} {n:>width$} | {}", if n == line { '>' } else { ' ' }, code.trim_end());
    }
    Some(s)
}

/// One or two summary lines for a passing command.
fn summary(body: &str) -> String {
    const WORDS: &[&str] = &[
        "passed", "test", "tests", "spec", "specs", "suite", "suites", "ok", "warning", "warnings", "error", "errors",
        "compiled", "finished",
    ];
    let is_summary = |l: &str| {
        let lower = l.to_lowercase();
        lower.contains("built in") || lower.contains("done in") || lower.split(|c: char| !c.is_alphanumeric()).any(|w| WORDS.contains(&w))
    };
    let lines: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("... [")).collect();
    let results: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with("test result:")).collect();
    if results.len() > 1 {
        return test_totals(&results);
    }
    let hits: Vec<&str> = lines.iter().copied().filter(|l| is_summary(l)).collect();
    let picked = match (hits.len(), lines.len()) {
        (_, 0) => return "OK".into(),
        (h, _) if h > 0 => &hits[h.saturating_sub(2)..],
        (_, n) if n <= 2 => &lines[..],
        (_, n) => &lines[n - 1..],
    };
    budget::fold(&picked.join(" | "), 300)
}

/// One line summing cargo's per-binary `test result:` lines.
fn test_totals(results: &[&str]) -> String {
    const LABELS: [&str; 4] = ["passed", "failed", "ignored", "filtered out"];
    let mut n = [0u64; 4];
    for seg in results.iter().flat_map(|l| l.split([';', '.'])) {
        if let Some((num, label)) = seg.trim().split_once(' ')
            && let (Ok(num), Some(k)) = (num.parse::<u64>(), LABELS.iter().position(|l| *l == label))
        {
            n[k] += num;
        }
    }
    let ok = if results.iter().all(|l| l.starts_with("test result: ok")) { "ok" } else { "FAILED" };
    let filtered = if n[3] > 0 { format!("; {} filtered out", n[3]) } else { String::new() };
    format!("test result: {ok}. {} passed; {} failed; {} ignored{filtered} ({} suites)", n[0], n[1], n[2], results.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Real `cargo check --message-format=json 2>&1` on a crate with a type error and an unused
    // import (`rendered`, `explanation` and artifact details trimmed for size).
    const CARGO_CHECK: &str = r##"    Checking demo v0.1.0 (/work/demo)
{"reason":"compiler-message","message":{"$message_type":"diagnostic","children":[{"children":[],"code":null,"level":"note","message":"`#[warn(unused_imports)]` (part of `#[warn(unused)]`) on by default","spans":[]},{"children":[],"code":null,"level":"help","message":"remove the whole `use` item","spans":[{"byte_end":31,"byte_start":0,"column_end":1,"column_start":1,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":2,"line_start":1,"suggested_replacement":"","suggestion_applicability":"MachineApplicable","text":[{"highlight_end":31,"highlight_start":1,"text":"use std::collections::HashMap;"},{"highlight_end":1,"highlight_start":1,"text":""}]}]}],"level":"warning","message":"unused import: `std::collections::HashMap`","spans":[{"byte_end":29,"byte_start":4,"column_end":30,"column_start":5,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":1,"line_start":1,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":30,"highlight_start":5,"text":"use std::collections::HashMap;"}]}],"code":{"code":"unused_imports"}}}
{"reason":"compiler-message","message":{"$message_type":"diagnostic","children":[],"level":"error","message":"mismatched types","spans":[{"byte_end":108,"byte_start":102,"column_end":24,"column_start":18,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":"expected `i32`, found `&str`","line_end":6,"line_start":6,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":24,"highlight_start":18,"text":"    let x: i32 = \"five\";"}]},{"byte_end":99,"byte_start":96,"column_end":15,"column_start":12,"expansion":null,"file_name":"src/main.rs","is_primary":false,"label":"expected due to this","line_end":6,"line_start":6,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":15,"highlight_start":12,"text":"    let x: i32 = \"five\";"}]}],"code":{"code":"E0308"}}}
{"reason":"compiler-message","message":{"$message_type":"diagnostic","children":[],"level":"failure-note","message":"For more information about this error, try `rustc --explain E0308`.","spans":[],"code":null}}
error: could not compile `demo` (bin "demo") due to 1 previous error; 1 warning emitted
{"reason":"build-finished","success":false}"##;
    // Real `cargo check --message-format=json 2>&1` on a type error in a multibyte line
    // (`rendered`, `explanation`, package and target details trimmed for size).
    const CARGO_CHECK_UTF8: &str = r##"    Checking demo v0.1.0 (/work/demo)
{"reason":"compiler-message","message":{"$message_type":"diagnostic","children":[],"level":"error","message":"mismatched types","spans":[{"byte_end":55,"byte_start":36,"column_end":35,"column_start":25,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":"expected `i32`, found `&str`","line_end":2,"line_start":2,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":35,"highlight_start":25,"text":"    let greeting: i32 = \"привіт 🌍\";"}]},{"byte_end":33,"byte_start":30,"column_end":22,"column_start":19,"expansion":null,"file_name":"src/main.rs","is_primary":false,"label":"expected due to this","line_end":2,"line_start":2,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":22,"highlight_start":19,"text":"    let greeting: i32 = \"привіт 🌍\";"}]}],"code":{"code":"E0308"}}}
{"reason":"compiler-message","message":{"$message_type":"diagnostic","children":[],"level":"failure-note","message":"For more information about this error, try `rustc --explain E0308`.","spans":[],"code":null}}
error: could not compile `demo` (bin "demo") due to 1 previous error
{"reason":"build-finished","success":false}"##;
    // Real `cargo clippy --message-format=json 2>&1` (passing, two warnings with fixes).
    const CARGO_CLIPPY: &str = r##"    Checking demo v0.1.0 (/work/demo)
{"reason":"compiler-message","message":{"$message_type":"diagnostic","children":[{"children":[],"code":null,"level":"note","message":"`#[warn(unused_variables)]` (part of `#[warn(unused)]`) on by default","spans":[]},{"children":[],"code":null,"level":"help","message":"if this is intentional, prefix it with an underscore","spans":[{"byte_end":75,"byte_start":69,"column_end":15,"column_start":9,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":4,"line_start":4,"suggested_replacement":"_unused","suggestion_applicability":"MachineApplicable","text":[{"highlight_end":15,"highlight_start":9,"text":"    let unused = 3;"}]}]}],"level":"warning","message":"unused variable: `unused`","spans":[{"byte_end":75,"byte_start":69,"column_end":15,"column_start":9,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":4,"line_start":4,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":15,"highlight_start":9,"text":"    let unused = 3;"}]}],"code":{"code":"unused_variables"}}}
{"reason":"compiler-message","message":{"$message_type":"diagnostic","children":[{"children":[],"code":null,"level":"help","message":"for further information visit https://rust-lang.github.io/rust-clippy/rust-1.100.0/index.html#needless_return","spans":[]},{"children":[],"code":null,"level":"note","message":"`#[warn(clippy::needless_return)]` on by default","spans":[]},{"children":[],"code":null,"level":"help","message":"remove `return`","spans":[{"byte_end":44,"byte_start":32,"column_end":45,"column_start":33,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":1,"line_start":1,"suggested_replacement":"a + b","suggestion_applicability":"MachineApplicable","text":[{"highlight_end":45,"highlight_start":33,"text":"fn add(a: i32, b: i32) -> i32 { return a + b; }"}]},{"byte_end":46,"byte_start":44,"column_end":47,"column_start":45,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":1,"line_start":1,"suggested_replacement":"","suggestion_applicability":"MachineApplicable","text":[{"highlight_end":47,"highlight_start":45,"text":"fn add(a: i32, b: i32) -> i32 { return a + b; }"}]}]}],"level":"warning","message":"unneeded `return` statement","spans":[{"byte_end":44,"byte_start":32,"column_end":45,"column_start":33,"expansion":null,"file_name":"src/main.rs","is_primary":true,"label":null,"line_end":1,"line_start":1,"suggested_replacement":null,"suggestion_applicability":null,"text":[{"highlight_end":45,"highlight_start":33,"text":"fn add(a: i32, b: i32) -> i32 { return a + b; }"}]}],"code":{"code":"clippy::needless_return"}}}
{"reason":"compiler-artifact"}
{"reason":"build-finished","success":true}
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s"##;
    // Real `cargo test 2>&1` with one failing test.
    const CARGO_TEST: &str = r##"   Compiling demo v0.1.0 (/work/demo)
warning: unused variable: `unused`
 --> src/main.rs:4:9
  |
4 |     let unused = 3;
  |         ^^^^^^ help: if this is intentional, prefix it with an underscore: `_unused`
  |
  = note: `#[warn(unused_variables)]` (part of `#[warn(unused)]`) on by default

warning: `demo` (bin "demo" test) generated 1 warning (run `cargo fix --bin "demo" -p demo --tests` to apply 1 suggestion)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.13s
     Running unittests src/main.rs (target/debug/build/demo/51a431faf31de935/out/demo-51a431faf31de935)

running 2 tests
test tests::ok_one ... ok
test tests::bad_one ... FAILED

failures:

---- tests::bad_one stdout ----

thread 'tests::bad_one' (15164704) panicked at src/main.rs:13:20:
assertion `left == right` failed: math is broken
  left: 4
 right: 5
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    tests::bad_one

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `--bin demo`"##;
    // Real `go test -v ./...` with one failing test.
    const GO_TEST: &str = "=== RUN   TestOk\n--- PASS: TestOk (0.00s)\n=== RUN   TestBad\n    m_test.go:9: add: got 4, want 5\n--- FAIL: TestBad (0.00s)\n=== RUN   TestSub\n=== RUN   TestSub/inner_ok\n--- PASS: TestSub (0.00s)\n    --- PASS: TestSub/inner_ok (0.00s)\nFAIL\nFAIL\texample.com/gt\t0.317s\nFAIL";

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn injects_message_format_only_into_plain_cargo_invocations() {
        let j = |c: &str| inject_json(c);
        assert_eq!(j("cargo check").as_deref(), Some("cargo check --message-format=json"));
        assert_eq!(
            j("cargo +nightly clippy --all-targets -- -D warnings").as_deref(),
            Some("cargo +nightly clippy --message-format=json --all-targets -- -D warnings")
        );
        assert_eq!(
            j("RUSTFLAGS=\"-D warnings\" CARGO_TARGET_DIR=/tmp/t cargo build --release").as_deref(),
            Some("RUSTFLAGS=\"-D warnings\" CARGO_TARGET_DIR=/tmp/t cargo build --message-format=json --release")
        );
        assert_eq!(j("cargo --locked c -p x").as_deref(), Some("cargo --locked c --message-format=json -p x"));
        for c in [
            "cargo test",
            "cargo check --message-format short",
            "cargo check 2>&1 | head",
            "cargo check && cargo test",
            "cd sub; cargo check",
            "echo cargo check",
            "cargo run -- check",
            "cargo check $FLAGS",
        ] {
            assert_eq!(j(c), None, "{c}");
        }
    }

    #[test]
    fn dispatches_through_assignments_and_wrappers() {
        for (c, k) in [
            ("cargo check", Kind::Cargo),
            ("cd a && cargo clippy 2>&1 | tail", Kind::Cargo),
            ("FOO=1 cargo test -p x", Kind::Tests),
            ("uv run pytest -q", Kind::Tests),
            ("python3 -m pytest tests", Kind::Tests),
            ("pnpm exec vitest run", Kind::Tests),
            ("npx --yes jest", Kind::Tests),
            ("go test ./...", Kind::Tests),
            ("npx tsc --noEmit", Kind::Lint),
            ("./node_modules/.bin/eslint src", Kind::Lint),
            ("biome check .", Kind::Lint),
            ("go build ./...", Kind::Generic),
            ("ls -la", Kind::Generic),
        ] {
            assert_eq!(kind(c), k, "{c}");
        }
    }

    #[test]
    fn cargo_json_becomes_one_line_per_diagnostic() {
        // The error gets its source line; the warning's fix already says what to change.
        let out = compress_cargo(CARGO_CHECK, budget::CAP);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "src/main.rs:6:18 [E0308] mismatched types: expected `i32`, found `&str`");
        assert_eq!(lines[1], "  > let x: i32 = \"five\";");
        assert_eq!(
            lines[2],
            "src/main.rs:1:5 [unused_imports] unused import: `std::collections::HashMap` | remove the whole `use` item"
        );
        assert_eq!(lines[3], "1 error, 1 warning");
        assert_eq!(lines.len(), 4, "{out}");
        // Too tight for source text: every location and the count line stay.
        let tight = compress_cargo(CARGO_CHECK, out.len() - 1);
        assert_eq!(tight, [lines[0], lines[2], lines[3]].join("\n"));

        let out = compress_cargo(CARGO_CLIPPY, budget::CAP);
        assert!(out.contains("[clippy::needless_return] unneeded `return` statement | remove `return`: `a + b`"), "{out}");
        assert!(out.contains("| if this is intentional, prefix it with an underscore: `_unused`"), "{out}");
        assert!(out.ends_with("0 errors, 2 warnings") && !out.contains("Finished"), "{out}");
        assert_eq!(summary(&out), "0 errors, 2 warnings");

        // Real manifest error: no JSON diagnostics, so the text is kept.
        let manifest = "error: invalid type: integer `1`, expected SemVer version\n --> Cargo.toml:3:11\n  |\n3 | version = 1\n  |           ^";
        assert_eq!(compress_cargo(manifest, budget::CAP), manifest);
        assert_eq!(compress_cargo("    Finished `dev` profile [unoptimized] target(s) in 0.05s", budget::CAP), "0 errors, 0 warnings");
    }

    #[test]
    fn source_lines_are_multibyte_safe_and_go_first_under_a_tight_budget() {
        let out = compress_cargo(CARGO_CHECK_UTF8, budget::CAP);
        assert_eq!(
            out,
            "src/main.rs:2:25 [E0308] mismatched types: expected `i32`, found `&str`\n  > let greeting: i32 = \"привіт 🌍\";\n1 error, 0 warnings"
        );
        assert_eq!(compress_cargo(CARGO_CHECK_UTF8, 60).lines().count(), 2);

        // A warning without a fix keeps its source unless space is short; the error's goes last.
        let warn = r#"{"reason":"compiler-message","message":{"children":[],"level":"warning","message":"function `helper` is never used","spans":[{"column_start":4,"file_name":"src/main.rs","is_primary":true,"label":null,"line_start":5,"text":[{"highlight_end":10,"highlight_start":4,"text":"fn helper() {}"}]}],"code":{"code":"dead_code"}}}"#;
        let both = format!("{CARGO_CHECK_UTF8}\n{warn}");
        let full = compress_cargo(&both, budget::CAP);
        assert!(full.contains("\n  > fn helper() {}\n1 error, 1 warning"), "{full}");
        let errors_only = compress_cargo(&both, full.len() - 1);
        assert!(errors_only.contains("  > let greeting") && !errors_only.contains("  > fn helper"), "{errors_only}");
        assert_eq!(compress_cargo(&both, 10).lines().count(), 3);

        // Long lines are cut around the highlight on char boundaries.
        let long = format!("    {}let bad: i32 = \"€\";{}", "é".repeat(150), "ü".repeat(150));
        let cut = source_line(&json!({"text": long, "highlight_start": 155})).unwrap();
        assert!(cut.starts_with('…') && cut.ends_with('…') && cut.contains("let bad") && cut.chars().count() == 102, "{cut}");
    }

    #[test]
    fn test_runners_keep_failures_and_summary() {
        let out = compress_tests(CARGO_TEST);
        assert!(out.contains("|         ^^^^^^ help: if this is intentional, prefix it with an underscore: `_unused`"), "{out}");
        for want in ["test tests::bad_one ... FAILED", "math is broken", "left: 4", "test result: FAILED. 1 passed; 1 failed", "error: test failed"] {
            assert!(out.contains(want), "missing {want}: {out}");
        }
        for gone in ["tests::ok_one ... ok", "Compiling", "Running unittests", "running 2 tests", "4 |     let unused"] {
            assert!(!out.contains(gone), "kept {gone}: {out}");
        }

        let out = compress_tests(GO_TEST);
        assert!(out.contains("m_test.go:9: add: got 4, want 5") && out.contains("--- FAIL: TestBad") && out.contains("FAIL\texample.com/gt"));
        assert!(!out.contains("=== RUN") && !out.contains("--- PASS"), "{out}");

        // Hand-written (pytest not installed here).
        let pytest = "============ test session starts ============\nplatform darwin -- Python 3.12.1, pytest-8.3.2\ncollected 3 items\n\ntests/test_a.py ..F                                   [100%]\n\n================= FAILURES =================\n___________________ test_bad ___________________\n\n    def test_bad():\n>       assert add(2, 2) == 5\nE       assert 4 == 5\n\ntests/test_a.py:9: AssertionError\n========= short test summary info =========\nFAILED tests/test_a.py::test_bad - assert 4 == 5\n========= 1 failed, 2 passed in 0.03s =========";
        let out = compress_tests(pytest);
        assert!(out.contains("E       assert 4 == 5") && out.contains("FAILED tests/test_a.py::test_bad") && out.ends_with("1 failed, 2 passed in 0.03s ========="));
        assert!(!out.contains("..F"), "{out}");

        // Hand-written (vitest / jest not installed here).
        let vitest = " ✓ src/math.test.ts (2 tests) 3ms\n ❯ src/api.test.ts (2 tests | 1 failed) 8ms\n   ✓ api > lists\n   × api > creates 5ms\n     → expected 201 to be 200\n\n FAIL  src/api.test.ts > api > creates\nAssertionError: expected 201 to be 200\n ❯ src/api.test.ts:14:22\n\n Test Files  1 failed | 1 passed (2)\n      Tests  1 failed | 3 passed (4)";
        let out = compress_tests(vitest);
        assert!(out.contains("× api > creates") && out.contains("src/api.test.ts:14:22") && out.contains("Tests  1 failed | 3 passed (4)"));
        assert!(!out.contains("✓"), "{out}");
        let jest = "PASS src/a.test.js\nFAIL src/b.test.js\n  ● b › adds\n\n    expect(received).toBe(expected)\n\n    Expected: 5\n    Received: 4\n\n      at Object.<anonymous> (src/b.test.js:3:17)\n      at Promise.then.completed (node_modules/jest-circus/build/utils.js:298:28)\n\nTests:       1 failed, 3 passed, 4 total";
        let out = compress_tests(jest);
        assert!(out.contains("● b › adds") && out.contains("src/b.test.js:3:17") && out.ends_with("Tests:       1 failed, 3 passed, 4 total"));
        assert!(!out.contains("PASS src/a") && !out.contains("jest-circus"), "{out}");
    }

    #[test]
    fn linters_keep_diagnostics_and_summaries() {
        // Hand-written (tsc / eslint / biome not installed here).
        let tsc = "src/a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\nsrc/b.ts:3:1 - error TS2304: Cannot find name 'foo'.\n\n3 foo();\n  ~~~\n\nFound 2 errors in 2 files.";
        assert_eq!(
            compress_lint(tsc),
            "src/a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\nsrc/b.ts:3:1 - error TS2304: Cannot find name 'foo'.\nFound 2 errors in 2 files."
        );
        let eslint = "\n/repo/src/a.ts\n  3:7   error    'x' is assigned a value but never used  no-unused-vars\n  9:1   warning  Unexpected console statement            no-console\n\n✖ 2 problems (1 error, 1 warning)\n";
        assert_eq!(
            compress_lint(eslint),
            "/repo/src/a.ts\n  3:7   error    'x' is assigned a value but never used  no-unused-vars\n  9:1   warning  Unexpected console statement            no-console\n✖ 2 problems (1 error, 1 warning)"
        );
        let biome = "src/a.ts:1:1 lint/style/useConst  FIXABLE  ━━━━━━━━━━\n\n  × This let declares a variable that is only assigned once.\n\n  > 1 │ let a = 1;\n      │ ^^^\n\n  i Safe fix: Use const instead.\n\nChecked 4 files in 3ms. No fixes applied.\nFound 1 error.";
        let out = compress_lint(biome);
        assert!(out.starts_with("src/a.ts:1:1 lint/style/useConst") && out.contains("× This let") && out.ends_with("Found 1 error."));
        assert!(!out.contains('│') && !out.contains("Safe fix"), "{out}");

        // Absolute headers may have spaces in their folders; Biome's `━` header lines stay, also without a location.
        let headers = [
            "/Users/Jane Doe/app/src/a.ts",
            r"C:\Users\Jane Doe\app\a.ts",
            r"D:\my repo\src\a.ts",
            "C:/Program Files/app/d.ts",
            r"\\srv\share\Jane Doe\a.ts",
            "src/a.ts format ━━━━",
            r"C:\my repo\src\c.ts organizeImports ━━━",
            "src/my dir/b.ts:1:1 lint/style/useConst  FIXABLE  ━━━",
        ];
        let prose = ["12 // see src/a.ts", "See https://example.com/rule.md", "Check src/a.ts.", "/tmp is full. Try again", "/Users/Jane Doe/app/My File.js"];
        let out = compress_lint(&[&headers[..], &prose[..], &["Found 2 errors."]].concat().join("\n"));
        assert_eq!(out, format!("{}\nFound 2 errors.", headers.join("\n")));
    }

    #[test]
    fn spanless_cargo_error_keeps_linker_notes_without_the_command_line() {
        let note = |m: &str| json!({"children": [], "level": "note", "message": m, "spans": []});
        let msg = |text: &str, level: &str, notes: Vec<Value>| {
            json!({"reason": "compiler-message", "message": {"children": notes, "code": null, "level": level, "message": text, "spans": []}}).to_string()
        };
        let mac = msg(
            "linking with `cc` failed: exit status: 1",
            "error",
            vec![
                note(r#" "cc" "-arch" "arm64" "/tmp/x/symbols.o" "<8 object files omitted>""#),
                note("some arguments are omitted. use `--verbose` to show all linker arguments"),
                note("Undefined symbols for architecture arm64:\n  \"_agy_missing_symbol\", referenced from:\nld: symbol(s) not found for architecture arm64\n"),
            ],
        );
        let lnk = msg(
            "linking with `link.exe` failed: exit code: 1120",
            "error",
            vec![note("main.o : error LNK2019: unresolved external symbol foo referenced in function main\r\nmain.exe : fatal error LNK1120: 1 unresolved externals\r\n")],
        );
        let (out, failed) = filter("cargo build", &format!("{mac}\n{lnk}\n{{\"reason\":\"build-finished\",\"success\":false}}"));
        assert!(failed, "{out}");
        assert_eq!(
            out,
            "[agyfast-rs FAIL] cargo build\nlinking with `cc` failed: exit status: 1\n  Undefined symbols for architecture arm64:\n    \"_agy_missing_symbol\", referenced from:\n  ld: symbol(s) not found for architecture arm64\nlinking with `link.exe` failed: exit code: 1120\n  main.o : error LNK2019: unresolved external symbol foo referenced in function main\n  main.exe : fatal error LNK1120: 1 unresolved externals\n2 errors, 0 warnings"
        );
        // Quotes on a later line keep the note; a long note folds; a spanless warning shows no notes.
        let gnu = "/usr/bin/ld: a.o: in function main:\nundefined reference to `foo`\n/usr/bin/ld: warning: \"x\" \"y\" odd\ncollect2: error: ld returned 1 exit status";
        let long: Vec<String> = (1..=40).map(|i| format!("l{i}")).collect();
        let out = compress_cargo(&msg("linking failed", "error", vec![note(gnu), note(&long.join("\n"))]), budget::CAP);
        assert!(out.contains(&format!("  {}", gnu.replace('\n', "\n  "))), "{out}");
        assert!(out.contains("  l15\n  ... [20 lines omitted] ...\n  l36\n") && !out.contains("l16"), "{out}");
        assert_eq!(compress_cargo(&msg("odd", "warning", vec![note("hidden")]), budget::CAP), "odd\n0 errors, 1 warning");
        let out = compress_cargo(&msg("linker `cc` not found", "error", vec![note("No such file or directory (os error 2)")]), budget::CAP);
        assert_eq!(out, "linker `cc` not found\n  No such file or directory (os error 2)\n1 error, 0 warnings");
        // Several binaries failing to link stay one error, and the notes are dropped before any location is.
        let two = format!("{}\n{}", msg("linking with `cc` failed", "error", vec![note("ld: a")]), msg("linking with `cc` failed", "error", vec![note("ld: b")]));
        assert_eq!(compress_cargo(&two, budget::CAP), "linking with `cc` failed\n  ld: a\n1 error, 0 warnings");
        assert_eq!(compress_cargo(&two, 45), "linking with `cc` failed\n1 error, 0 warnings");
    }

    #[test]
    fn clean_strips_ansi_and_progress_redraws() {
        let raw = "\x1b[31mError: bad\x1b[0m\r\nprogress 10%\rprogress 100%\n\x1b]8;;http://x\x07link\x1b]8;;\x07\n\n\n\x1b[2Kdone   \n\n";
        assert_eq!(clean(raw), "Error: bad\nprogress 100%\nlink\n\ndone");
        assert_eq!(clean("\u{feff}error: x"), "error: x");
    }

    #[test]
    fn generic_folds_favouring_the_tail() {
        let text: Vec<String> = (1..=200).map(|i| format!("line {i}")).collect();
        let out = generic(&text.join("\n"));
        assert!(out.starts_with("line 1\n") && out.ends_with("line 200") && out.contains("[125 lines omitted]"));
        assert!(out.contains("line 141") && !out.contains("line 140\n"));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_the_whole_process_group() {
        let dir = tmp();
        let r = execute("sleep 30 & echo $! > pid; echo started; wait", dir.path(), 1);
        assert_eq!(r.status, Status::Timeout);
        assert!(r.ms < 5000, "took {}ms", r.ms);
        assert!(body(&r, false, budget::CAP).contains("TIMED OUT after 1s") && r.out.contains("started"));
        let pid: i32 = std::fs::read_to_string(dir.path().join("pid")).unwrap().trim().parse().unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: signal 0 only probes whether the pid exists.
            unsafe { libc::kill(pid, 0) != 0 }
        });
        assert!(gone, "grandchild {pid} survived the timeout");
    }

    #[cfg(unix)]
    #[test]
    fn large_output_does_not_deadlock() {
        let r = execute("seq 1 300000; seq 1 300000 >&2", tmp().path(), 30);
        assert_eq!(r.status, Status::Pass);
        assert!(r.out.len() > 3_000_000);
        assert!(generic(&r.out).ends_with("299999\n300000"));
    }

    #[cfg(unix)]
    #[test]
    fn run_reports_in_order_within_a_multibyte_budget() {
        let dir = tmp();
        let cwd = dir.path().to_str().unwrap();
        let out = run(json!({
            "cwd": cwd, "maxChars": 600, "concurrency": 3, "toolSummary": "x",
            "commands": [
                {"command": "sleep 0.5; echo 'All 3 tests passed'"},
                {"name": "utf8", "command": "sleep 0.5; for i in $(seq 1 300); do echo 'привіт 🌍 помилка'; done; exit 3"},
                {"command": "sleep 0.5; exit 137"},
            ]
        }))
        .unwrap();
        assert!(out.len() <= 600, "{} bytes", out.len());
        assert!(out.starts_with("Checks: 1/3 passed, 2 failed (wall: "), "{out}");
        let wall: u64 = out.split("wall: ").nth(1).unwrap().split("ms").next().unwrap().parse().unwrap();
        assert!(wall < 1400, "not concurrent: {wall}ms");
        let pass = out.find("- [PASS ").unwrap();
        let utf8 = out.find("## [FAIL (exit 3) ").unwrap();
        assert!(pass < utf8 && out[utf8..].contains("] utf8\n$ sleep 0.5;"), "{out}");
        assert!(out.contains("All 3 tests passed") && out.contains("FAIL (exit 137 / SIGKILL - possible OOM)"), "{out}");

        let full = run(json!({"cwd": cwd, "outputMode": "full", "commands": [{"command": "printf 'alpha\\nbeta\\n'"}]})).unwrap();
        assert!(full.contains("## [PASS ") && full.ends_with("printf 'alpha\\nbeta\\n'\nalpha\nbeta"), "{full}");
    }

    #[test]
    fn bad_input_is_an_error() {
        let cwd = tmp();
        let cwd = cwd.path().to_str().unwrap();
        for args in [
            json!({"cwd": cwd, "commands": []}),
            json!({"cwd": cwd, "commands": [{"command": "  "}]}),
            json!({"cwd": cwd, "commands": [{"command": "true", "cwd": "missing"}]}),
            json!({"cwd": cwd, "commands": [{"command": "true"}], "outputMode": "loud"}),
            json!({"cwd": cwd, "commands": "true"}),
        ] {
            assert!(run(args.clone()).unwrap_err().starts_with("Error: "), "{args}");
        }
    }

    #[test]
    fn splits_only_plain_and_chains() {
        use Step::{Cd, Run};
        let split = split_chain;
        assert_eq!(split("cargo check --all-targets && cargo test"), Some(vec![Run("cargo check --all-targets"), Run("cargo test")]));
        assert_eq!(split("cd crates/x && cargo test"), Some(vec![Cd("crates/x"), Run("cargo test")]));
        assert_eq!(split("cd 'a b'&&RUSTFLAGS=-Dwarnings cargo check"), Some(vec![Cd("a b"), Run("RUSTFLAGS=-Dwarnings cargo check")]));
        assert_eq!(split("echo 'x && y; z' && echo \"$(date) | ok\""), Some(vec![Run("echo 'x && y; z'"), Run("echo \"$(date) | ok\"")]));
        for c in [
            "cargo check",
            "cargo test -- \"a && b\"",
            "cargo check 2>&1 | tail && cargo test",
            "cargo check; cargo test && true",
            "cargo check || true && cargo test",
            "(cd x && cargo test)",
            "cargo test && cat log > out",
            "sleep 1 & cargo check && cargo test",
            "cargo check && $(echo cargo) test",
            "true && { cargo test; }",
            "export RUST_LOG=1 && cargo test",
            "exit 0 && cargo test",
            "'exit' 0 && cargo test",
            "source env.sh && cargo test",
            ". env.sh && cargo test",
            "set -e && cargo test",
            "X=1 && cargo test",
            "FOO=1 cd x && cargo test",
            "cd && cargo test",
            "cd - && cargo test",
            "cd $HOME && cargo test",
            "cd a b && cargo test",
            "cargo check &&",
            "cargo check && 'unterminated",
            "cargo check && cargo test \\\n --all",
        ] {
            assert_eq!(split(c), None, "{c}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn chain_stops_at_first_failure_and_names_the_rest() {
        let dir = tmp();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/marker"), "").unwrap();
        let r = execute("cd sub && test -f marker && echo 'All 3 tests passed'", dir.path(), 10);
        assert_eq!(r.status, Status::Pass);
        assert_eq!(chain_body(&r, false, budget::CAP).lines().count(), 2, "{}", chain_body(&r, false, budget::CAP));

        let r = execute("true && sh -c 'echo boom; exit 4' && touch ran && cd nowhere && echo never", dir.path(), 10);
        assert_eq!(r.status, Status::Fail("exit 4".into()));
        let b = body(&r, false, budget::CAP);
        assert!(b.contains("  [PASS ") && b.contains("  [FAIL (exit 4) ") && b.contains("\nboom\n"), "{b}");
        assert!(b.ends_with("Not run: `touch ran`, `echo never`"), "{b}");
        assert!(!dir.path().join("ran").exists());

        let r = execute("cd missing && true", dir.path(), 10);
        assert_eq!(r.status, Status::Fail("cd: no such directory: missing".into()));
        assert!(body(&r, false, budget::CAP).ends_with("Not run: `true`"));

        // The timeout covers the whole chain, not each step.
        let r = execute("sleep 0.7 && sleep 0.7 && sleep 0.7", dir.path(), 1);
        assert_eq!(r.status, Status::Timeout);
        assert!(r.ms < 1800, "took {}ms", r.ms);
        let b = body(&r, false, budget::CAP);
        assert!(b.contains("TIMED OUT after 0.") && b.contains("(the rest of the 1s limit was used by earlier commands)") && b.ends_with("Not run: `sleep 0.7`"), "{b}");
    }

    #[test]
    fn several_test_results_aggregate_into_one_line() {
        let body = "warning: unused import\ntest result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\ntest result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.20s\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s";
        assert_eq!(summary(body), "test result: ok. 15 passed; 0 failed; 1 ignored; 2 filtered out (3 suites)");
        let one = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
        assert_eq!(summary(one), one);
    }

    #[cfg(unix)] // rustc prints `src\lib.rs` on Windows
    #[test]
    fn real_cargo_chain_passes_then_fails_on_a_type_error() {
        let dir = tmp();
        let p = dir.path();
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::create_dir_all(p.join("tests")).unwrap();
        std::fs::write(p.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(p.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[test]\nfn unit() { assert_eq!(add(1, 2), 3); }\n").unwrap();
        std::fs::write(p.join("tests/it.rs"), "#[test]\nfn it() { assert_eq!(demo::add(2, 2), 4); }\n").unwrap();
        let chain = "cargo check --all-targets && cargo test";
        let v = verify(chain, p, 120, 1000);
        assert!(v.starts_with("Verify [PASS in "), "{v}");
        assert!(v.contains("] cargo check --all-targets: 0 errors, 0 warnings\n"), "{v}");
        assert!(v.contains("] cargo test: test result: ok. 2 passed; 0 failed; 0 ignored (3 suites)"), "{v}");
        assert_eq!(v.lines().count(), 3, "{v}");

        std::fs::write(p.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { let x: i32 = \"five\"; a + b + x }\n").unwrap();
        let v = verify(chain, p, 120, 1000);
        assert!(v.starts_with("Verify [FAIL (exit 101) in "), "{v}");
        assert!(v.contains("src/lib.rs:1:50 [E0308] mismatched types") && v.contains("1 error, 0 warnings"), "{v}");
        assert!(v.ends_with("Not run: `cargo test`"), "{v}");
    }

    #[cfg(unix)]
    #[test]
    fn verify_chain_stays_within_budget() {
        let dir = tmp();
        std::fs::write(dir.path().join("big.sh"), "seq 1 5000; exit 2").unwrap();
        let v = verify("true && sh big.sh && echo never", dir.path(), 10, 400);
        assert!(v.starts_with("Verify [FAIL (exit 2) in ") && v.len() <= 400 && v.ends_with("Not run: `echo never`"), "{v}");
    }

    const EXE: &str = "/opt/agy/agyfast-rs";

    fn rewritten(command: &str) -> Option<String> {
        let payload = json!({"tool_name": "Bash", "tool_input": {"command": command}}).to_string();
        pre_bash(&payload, EXE).map(|v| v["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap().to_string())
    }

    #[test]
    fn hook_rewrites_a_cargo_check_and_copies_the_whole_input() {
        let payload = json!({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": "/w",
            "tool_input": {"command": "cargo check --all-targets", "description": "check", "timeout": 120000,
                           "run_in_background": false, "future_field": {"x": [1]}}
        });
        let out = pre_bash(&payload.to_string(), EXE).unwrap();
        assert_eq!(
            out,
            json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": {
                "command": "cargo check --message-format=json --all-targets 2>&1 | /opt/agy/agyfast-rs cli filter 'cargo check --all-targets'@G".replace("@G", STATUS_GUARD),
                "description": "check", "timeout": 120000, "run_in_background": false, "future_field": {"x": [1]}}}})
        );
        assert!(out["hookSpecificOutput"].get("permissionDecision").is_none());
        // A path that needs quoting gets single quotes.
        let odd = pre_bash(&payload.to_string(), "/My Tools/agyfast-rs").unwrap();
        assert!(odd.to_string().contains("| '/My Tools/agyfast-rs' cli filter"), "{odd}");
    }

    /// `s` with each `@G` replaced by the status guard.
    fn g(s: &str) -> String {
        s.replace("@G", STATUS_GUARD)
    }

    #[test]
    fn rewritten_steps_end_with_the_status_guard() {
        assert_eq!(
            rewritten("pytest && git commit -m x").as_deref(),
            Some(r#"pytest 2>&1 | /opt/agy/agyfast-rs cli filter 'pytest' && [ "${PIPESTATUS[0]:-${pipestatus[1]}}" = 0 ] && git commit -m x"#)
        );
    }

    #[test]
    fn hook_rewrites_each_check_step_of_a_chain() {
        assert_eq!(
            rewritten("cd crates/x && cargo check && cargo test foo").as_deref(),
            Some(g("cd crates/x && cargo check --message-format=json 2>&1 | /opt/agy/agyfast-rs cli filter 'cargo check'@G && cargo test foo 2>&1 | /opt/agy/agyfast-rs cli filter 'cargo test foo'@G").as_str())
        );
        // A trailing 2>&1 is the model's habit, not a wish for raw output; other steps stay as written.
        assert_eq!(
            rewritten("cargo test 2>&1").as_deref(),
            Some(g("cargo test 2>&1 | /opt/agy/agyfast-rs cli filter 'cargo test'@G").as_str())
        );
        assert_eq!(
            rewritten("cargo check --all-targets 2>&1 && echo done 2>&1").as_deref(),
            Some(g("cargo check --message-format=json --all-targets 2>&1 | /opt/agy/agyfast-rs cli filter 'cargo check --all-targets'@G && echo done 2>&1").as_str())
        );
        assert_eq!(
            rewritten("cargo run && cargo clippy").as_deref(),
            Some(g("cargo run && cargo clippy --message-format=json 2>&1 | /opt/agy/agyfast-rs cli filter 'cargo clippy'@G").as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn hook_quotes_the_original_command_for_the_shell() {
        let out = rewritten(r#"cargo test "it's" -- --exact"#).unwrap();
        assert_eq!(out, g(r#"cargo test "it's" -- --exact 2>&1 | /opt/agy/agyfast-rs cli filter 'cargo test "it'\''s" -- --exact'@G"#));
        // The shell hands the filter the original command back byte for byte.
        let echoed = Command::new("sh").arg("-c").arg(format!("printf %s {}", sh_quote(r#"cargo test "it's" $HOME `x`"#))).output().unwrap();
        assert_eq!(String::from_utf8(echoed.stdout).unwrap(), r#"cargo test "it's" $HOME `x`"#);
    }

    #[test]
    fn hook_leaves_raw_output_and_odd_shapes_alone() {
        for c in [
            "cargo check 2>&1 | tail -30",
            "cargo test | grep FAILED",
            "cargo test > log 2>&1",
            "cargo test 2>&1 foo",
            "cargo test 2>&1 &",
            "cargo check; cargo test",
            "(cd x && cargo test)",
            "export X=1 && cargo test",
            "cargo run",
            "cargo test -- --nocapture",
            "cargo test -- --show-output",
            "cargo check --message-format=short",
            "cargo install ripgrep",
            "cargo add serde",
            "cargo fmt",
            "cargo publish",
            "agyfast-rs cli check 'cargo test'",
            "cargo test 2>&1 | /x/agyfast-rs cli filter 'cargo test'",
            "cd x && ls",
            "go build ./...",
            "",
        ] {
            assert_eq!(rewritten(c), None, "{c}");
        }
        let bash = |input: Value| json!({"tool_name": "Bash", "tool_input": input}).to_string();
        for payload in [
            bash(json!({"command": "cargo test", "run_in_background": true})),
            bash(json!({"command": "cargo test", "run_in_background": "yes"})),
            bash(json!({"command": 7})),
            bash(json!({})),
            json!({"tool_name": "Read", "tool_input": {"command": "cargo test"}}).to_string(),
            json!({"tool_name": "Bash", "tool_input": "cargo test"}).to_string(),
            "{not json".to_string(),
            String::new(),
        ] {
            assert_eq!(pre_bash(&payload, EXE), None, "{payload}");
        }
    }

    #[test]
    fn filter_reads_failure_from_the_content() {
        let (out, failed) = filter("cargo check", CARGO_CHECK);
        assert!(failed && out.starts_with("[agyfast-rs FAIL] cargo check\nsrc/main.rs:6:18 [E0308]") && out.ends_with("1 error, 1 warning"), "{out}");
        let (out, failed) = filter("cargo clippy", CARGO_CLIPPY);
        assert!(!failed && out == "[agyfast-rs PASS] cargo clippy: 0 errors, 2 warnings", "{out}");
        let (out, failed) = filter("cargo test", CARGO_TEST);
        assert!(failed && out.contains("test result: FAILED. 1 passed; 1 failed") && !out.contains("ok_one"), "{out}");
        assert!(filter("go test ./...", GO_TEST).1);
        assert!(filter("npx tsc --noEmit", "src/a.ts(12,5): error TS2322: Type 'string' is not assignable.").1);
        assert!(!filter("npx eslint src", "/r/a.ts\n  9:1  warning  x  no-console\n\n✖ 1 problem (0 errors, 1 warning)").1);
        assert!(!filter("pytest", "===== 3 passed in 0.10s =====").1);
        assert!(filter("pytest", "FAILED t.py::bad - assert 1\n===== 1 failed, 2 passed in 0.10s =====").1);
        // Without cargo's JSON (a manifest error), cargo's own error line decides.
        assert!(filter("cargo check", "error: failed to parse manifest at `/w/Cargo.toml`").1);
        let lines: Vec<String> = (1..=500).map(|i| format!("line {i}")).collect();
        let (out, failed) = filter("make all", &lines.join("\n"));
        assert!(!failed && out.starts_with("[agyfast-rs] make all (status not judged)\nline 1\n") && out.ends_with("line 500"), "{out}");
        assert!(filter("cargo test", &"x".repeat(50_000)).0.len() <= budget::CAP);
    }

    #[cfg(unix)] // rustc prints `src\lib.rs` on Windows
    #[test]
    fn filter_judges_real_cargo_output() {
        let dir = tmp();
        let p = dir.path();
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::write(p.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        let sh = |c: &str| String::from_utf8_lossy(&Command::new("sh").arg("-c").arg(c).current_dir(p).output().unwrap().stdout).into_owned();
        let lib = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[test]\nfn good() { assert_eq!(add(1, 2), 3); }\n";
        std::fs::write(p.join("src/lib.rs"), lib).unwrap();
        let (out, failed) = filter("cargo check", &sh("cargo check --message-format=json 2>&1"));
        assert_eq!((out.as_str(), failed), ("[agyfast-rs PASS] cargo check: 0 errors, 0 warnings", false));

        std::fs::write(p.join("src/lib.rs"), format!("{lib}#[test]\nfn bad() {{ assert_eq!(add(2, 2), 5, \"math is broken\"); }}\n")).unwrap();
        let (out, failed) = filter("cargo test", &sh("cargo test 2>&1"));
        assert!(failed && out.starts_with("[agyfast-rs FAIL] cargo test\n") && out.contains("math is broken") && out.contains("test result: FAILED. 1 passed; 1 failed"), "{out}");

        std::fs::write(p.join("src/lib.rs"), "pub fn add(a: i32) -> i32 { let x: i32 = \"five\"; a + x }\n").unwrap();
        let (out, failed) = filter("cargo check", &sh("cargo check --message-format=json 2>&1"));
        assert!(failed && out.contains("src/lib.rs:1:42 [E0308] mismatched types") && out.ends_with("1 error, 0 warnings"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn verify_reports_status_within_budget() {
        let dir = tmp();
        let v = verify("echo '1 passed'", dir.path(), 0, 300);
        assert!(v.starts_with("Verify [PASS in ") && v.ends_with("`echo '1 passed'`:\n1 passed"), "{v}");
        let v = verify("seq 1 5000; exit 2", dir.path(), 5, 400);
        assert!(v.starts_with("Verify [FAIL (exit 2) in ") && v.len() <= 400 && v.ends_with("5000"), "{v}");
        assert!(verify("sleep 5", dir.path(), 1, 300).starts_with("Verify [TIMEOUT in "));
    }

    #[test]
    fn basename_strips_dirs_quotes_and_windows_suffixes() {
        for (w, b) in [
            ("cargo", "cargo"),
            ("/usr/bin/cargo", "cargo"),
            ("cargo.exe", "cargo"),
            (r"C:\x\CARGO.EXE", "CARGO"),
            (r#""C:\Program Files\x\cargo.exe""#, "cargo"),
            (r".\node_modules\.bin\eslint.cmd", "eslint"),
            ("tsc.Bat", "tsc"),
            ("py.test", "py.test"),
        ] {
            assert_eq!(basename(w), b, "{w}");
        }
        assert_eq!(kind("cargo.exe check"), Kind::Cargo);
        assert_eq!(kind(r"C:\x\cargo.exe test"), Kind::Tests);
        assert_eq!(kind(r".\node_modules\.bin\eslint.cmd src"), Kind::Lint);
        // Wrappers are matched by base name too; wrapper flags by their raw text.
        for c in [".venv/bin/python -m pytest", "/usr/bin/env cargo test", r#""/opt/my dir/python" -m pytest"#] {
            assert_eq!(kind(c), Kind::Tests, "{c}");
            assert!(rewritten(c).is_some(), "{c}");
        }
        for c in ["npx.cmd eslint src", "npx --registry=https://r.example/x eslint src", "npx --prefix=./a/b eslint src"] {
            assert_eq!(kind(c), Kind::Lint, "{c}");
            assert!(rewritten(c).is_some(), "{c}");
        }
        assert_eq!(inject_json("/usr/bin/env cargo build").as_deref(), Some("/usr/bin/env cargo build --message-format=json"));
        assert_eq!(rewritten(r".venv\Scripts\python.exe -m pytest").is_some(), cfg!(windows));
        if cfg!(windows) {
            assert_eq!(kind(r".venv\Scripts\python.exe -m pytest"), Kind::Tests);
        }
        // `-V` and `--explain` build nothing, so a JSON build would end without a result line and read as killed.
        for c in ["sudo cargo test", "time cargo test", "./cargo.sh test", "/opt/x/python script.py", "/usr/bin/env export X=1 && cargo test", "cargo clippy -V", "cargo clippy --explain needless_return"] {
            assert!(rewritten(c).is_none(), "{c}");
        }
    }

    #[test]
    fn backslash_is_a_path_separator_only_on_windows() {
        for s in [r"cd crates\foo", r"cargo check --manifest-path sub\Cargo.toml", r".\x", r"a\_b\-c\*.rs", r"cargo check --manifest-path .\папка\Cargo.toml", r"cd .\日本語\proj"] {
            assert!(escapes(s, false) && !escapes(s, true), "{s}");
        }
        for s in [r#"echo \"x\""#, r"a \&& b", r"trailing\", "a\\\nb", r"a\ b", r"a\$b"] {
            assert!(escapes(s, true), "{s}");
        }
        assert!(!escapes("cargo check", false));
        let (cd, check) = (r"cd crates\foo && cargo test", r"cargo check --manifest-path sub\Cargo.toml");
        if cfg!(windows) {
            assert_eq!(split_chain(cd), Some(vec![Step::Cd(r"crates\foo"), Step::Run("cargo test")]));
            assert_eq!(inject_json(check).as_deref(), Some(r"cargo check --message-format=json --manifest-path sub\Cargo.toml"));
        } else {
            assert_eq!((split_chain(cd), inject_json(check)), (None, None));
        }
    }

    #[test]
    fn windows_crash_codes_print_as_hex_with_a_name() {
        assert_eq!(ntstatus(0xC000_0005_u32 as i32).as_deref(), Some("exit 0xC0000005 - access violation"));
        assert_eq!(ntstatus(-1073741502).as_deref(), Some("exit 0xC0000142 - DLL init failed"));
        assert_eq!(ntstatus(0xC000_013A_u32 as i32).as_deref(), Some("exit 0xC000013A - interrupted (Ctrl+C)"));
        assert_eq!(ntstatus(0xC000_0001_u32 as i32).as_deref(), Some("exit 0xC0000001"));
        for c in [0, 1, 101, 255, -1] {
            assert_eq!(ntstatus(c), None, "{c}");
        }
    }

    #[test]
    fn needs_sh_routes_only_posix_commands() {
        for c in [
            "cargo check --all-targets",
            r"cargo check --manifest-path .\Cargo.toml",
            r"cargo check --manifest-path .\папка\Cargo.toml",
            r"cd .\日本語\proj",
            "cargo check --manifest-path ./Cargo.toml",
            r#"powershell -NoProfile -Command "exit -1073741819""#,
            r#"python -c "import sys; sys.exit(1)""#,
            "exit -1073741502",
            r#""C:\Program Files\Git\cmd\git.exe" --version"#,
            "ping -n 30 127.0.0.1",
            "set FOO=1 && echo %FOO%",
            "cargo test | findstr FAIL",
        ] {
            assert!(!needs_sh(c), "unexpected sh route: {c}");
        }
        for c in [
            "echo 'hello'",
            r"cargo check --manifest-path '.\Cargo.toml'",
            "RUST_BACKTRACE=1 cargo test",
            "sleep 1",
            "seq 1 5; exit 2",
            "cargo test | head -n 5",
            "./scripts/test.sh",
            "echo $HOME",
            "echo ok >/dev/null",
            "export FOO=1 && echo $FOO",
        ] {
            assert!(needs_sh(c), "expected sh route: {c}");
        }
        assert!(pre_bash("\u{feff}\u{feff}{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"cargo check\"}}", "agyfast-rs").is_some());
    }

    // Works whether the shell found is Git's sh.exe or cmd.exe.
    #[cfg(windows)]
    #[test]
    fn windows_shell_passes_fails_and_times_out() {
        let dir = tmp();
        let r = execute("echo hello", dir.path(), 10);
        assert_eq!(r.status, Status::Pass);
        assert!(r.out.contains("hello"), "{}", r.out);
        assert_eq!(execute("exit 3", dir.path(), 10).status, Status::Fail("exit 3".into()));
        assert_eq!(execute("exit -1073741819", dir.path(), 10).status, Status::Fail("exit 0xC0000005 - access violation".into()));
        assert_eq!(execute("exit -1073741502", dir.path(), 10).status, Status::Fail("exit 0xC0000142 - DLL init failed".into()));
        assert!(execute(r"echo .\Cargo.toml", dir.path(), 10).out.contains(r".\Cargo.toml"));
        if find_sh().is_some() {
            assert_eq!(execute("sleep 0", dir.path(), 10).status, Status::Pass);
            assert_eq!(execute("echo 'a b'", dir.path(), 10).out.trim(), "a b");
        }
        let r = execute("ping -n 30 127.0.0.1", dir.path(), 1);
        assert_eq!(r.status, Status::Timeout);
        assert!(r.ms < 10_000, "took {}ms", r.ms);
        assert!(body(&r, false, budget::CAP).contains("TIMED OUT after 1s, process tree killed"));
    }

    #[test]
    fn kind_and_hook_respect_quotes_around_and_and_pipe() {
        for c in [
            r#"git commit -m "fix && pytest""#,
            r#"git commit -m "fix \" && pytest""#,
            "git commit -m 'fix && pytest'",
            r#"echo "a && b" | cargo test"#,
        ] {
            assert_eq!(kind(c), Kind::Generic, "{c}");
            assert_eq!(rewritten(c), None, "{c}");
        }
        assert_eq!(kind(r#"cargo test -- "a && b""#), Kind::Tests);
        assert!(rewritten(r#"cargo test -- "a && b""#).is_some());
        assert_eq!(kind(r#"cargo test -- "a | b""#), Kind::Tests);
        assert!(rewritten(r#"cargo test -- "a | b""#).is_some());
        assert_eq!(kind(r#"echo "a | b" && cargo check | head"#), Kind::Cargo);
        assert_eq!(kind("cargo check 2>&1 | tail && cargo test"), Kind::Tests);
    }

    #[test]
    fn filter_catches_startup_errors_and_avoids_false_fails_and_overflow() {
        for (cmd, raw) in [
            ("cargo check", "bash: cargo: command not found"),
            ("cargo check", "sh: 1: cargo: not found"),
            ("cargo check", "'cargo' is not recognized as an internal or external command,\r\noperable program or batch file."),
            ("pytest", "bash: pytest: command not found"),
            ("pytest", "ERROR: file or directory not found: tests/missing.py"),
            ("go test ./...", "go: go.mod file not found in current directory"),
            ("go test ./...", "go: cannot find main module, but found .git"),
            ("vitest", "  ✓ handles 1 error 2ms\nTests  1 failed | 1 passed (2)"),
            // A JSON build with no result line was killed or cut; a result without a boolean `success` is no success.
            ("cargo check", ""),
            ("cargo check", "    Checking demo v0.1.0 (/w)"),
            ("cargo check", r#"{"reason":"build-finished"}"#),
            ("cargo check", r#"{"reason":"build-finished","suc"#),
            ("cargo check", r#"{"reason":"build-finished","success":"true"}"#),
            ("cargo check", "\u{feff}error: could not find Cargo.toml"),
            ("pytest -q -k nope", "3 deselected in 0.01s"),
            ("pytest -k nope", "collected 3 items / 3 deselected / 0 selected\n=== 3 deselected in 0.01s ==="),
            ("pytest -k nope", "=== 1 deselected, 1 warning in 0.02s ==="),
            ("pytest -k nope", "1 deselected, 2 warnings in 0.00s"),
            ("pytest --co -k nope", "no tests collected (5 deselected)"),
            ("pytest --co -k nope", "=== no tests collected (5 deselected) in 0.01s ==="),
            ("pytest -q", "no tests ran in 0.00s"),
            ("pytest", "collected 0 items\n=== no tests ran in 0.00s ==="),
            ("pytest", "INTERNALERROR> ValueError: boom\n=== no tests ran in 0.01s ==="),
            ("npx eslint --max-warnings=0 src", "✖ 1 problem (0 errors, 1 warning)\nESLint found too many warnings (maximum: 0)."),
            ("npx vitest run", "No test files found, exiting with code 1"),
            ("npx jest", "No tests found, exiting with code 1"),
            ("pytest -k 'nope -q'", "ERROR: Wrong expression passed to '-k': nope -q: at column 6: unexpected character\n\n=== 1 warning in 0.01s ==="),
            ("pytest --strict-markers -m x", "ERROR: Unknown marker(s) x\n"),
        ] {
            assert!(filter(cmd, raw).1, "expected fail for `{cmd}` on `{raw}`");
        }
        for (cmd, raw) in [
            ("cargo test", "test tests::test_handles_1_error ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"),
            ("cargo test", "test_handles_1_error"),
            ("vitest", "  ✓ handles 1 error 2ms\n  ✔ handles 2 failures 1ms\n  √ handles 3 errors 1ms\nTests  3 passed (3)"),
            ("go test ./...", "=== RUN   Test_1_error\n--- PASS: Test_1_error (0.00s)\nPASS\nok  \texample.com/x\t0.01s"),
            ("cargo clippy", CARGO_CLIPPY),
            ("pytest", "===== 3 passed in 0.1s =====\nINFO key: not found, using default"),
            ("pytest", "ERROR: this is a log line\n===== 3 passed in 0.1s ====="),
            ("pytest -s", "worker pool: error: retrying\n===== 3 passed in 0.1s ====="),
            // Builds the hook gives no JSON (`$`) print nothing on success; text `Finished` or a JSON result decides otherwise.
            ("cargo check -q $X", ""),
            ("cargo build -q $X", ""),
            ("cargo clippy -q $X", ""),
            ("cargo check", "    Checking demo v0.1.0 (/w)\n    Finished dev profile [unoptimized + debuginfo] target(s) in 0.05s"),
            ("cargo check -q", "{\"reason\":\"compiler-artifact\",\"package_id\":\"demo\"}\n{\"reason\":\"build-finished\",\"success\":true}"),
            ("pytest -k one", "collected 3 items / 2 deselected / 1 selected\n=== 1 passed, 2 deselected in 0.01s ==="),
            ("pytest -k x", "1 skipped, 4 deselected in 0.01s"),
            ("pytest -k x", "4 deselected, 1 xfailed in 0.01s"),
            ("pytest -k x", "1 passed, 5 deselected, 1 warning in 0.01s"),
            ("pytest --co -k one", "1/5 tests collected (4 deselected) in 0.01s"),
            ("pytest -s", "worker: no tests ran yet, retrying\n===== 3 passed in 0.1s ====="),
            ("pytest -s", "no tests ran on this worker\n===== 1 passed in 0.1s ====="),
            ("npx vitest run --passWithNoTests", "No test files found, exiting with code 0"),
            ("npx eslint src", "/r/a.ts\n  9:1  warning  x  no-console\n✖ 1 problem (0 errors, 1 warning)"),
        ] {
            assert!(!filter(cmd, raw).1, "expected pass for `{cmd}` on `{raw}`");
        }
        // A hand-typed quiet text build prints nothing on success, as a killed JSON build does: not judged, never FAIL or PASS.
        for cmd in ["cargo build -q", "cargo check --quiet"] {
            let (out, failed) = filter(cmd, "\n");
            assert!(!failed && out.contains("(status not judged)"), "{out}");
        }
        assert!(filter("cargo build -q", "error: could not compile `demo`").1);
        // A leading BOM is dropped before judging, also before a cargo JSON line.
        assert_eq!(filter("cargo build", "\u{feff}error: could not find Cargo.toml"), ("[agyfast-rs FAIL] cargo build\nerror: could not find Cargo.toml".into(), true));
        let json_first = CARGO_CHECK.split_once('\n').unwrap().1;
        let out = filter("cargo check", &format!("\u{feff}{json_first}")).0;
        assert!(out.contains("\nsrc/main.rs:1:5 [unused_imports]") && !out.contains("{\"reason\""), "{out}");
        let long_cmd = format!("cargo check {}", "a".repeat(9000));
        let (out, failed) = filter(&long_cmd, CARGO_CHECK);
        assert!(failed && out.len() <= budget::CAP, "len={}", out.len());
    }

    #[test]
    fn cargo_global_value_flags_and_case_insensitive_basenames() {
        assert_eq!(kind("cargo -C build test"), Kind::Tests);
        assert_eq!(inject_json("cargo -C build test"), None);
        assert_eq!(kind("cargo -C crates/foo check"), Kind::Cargo);
        assert_eq!(
            inject_json("cargo -C crates/foo check").as_deref(),
            Some("cargo -C crates/foo check --message-format=json")
        );
        assert_eq!(kind("cargo --color always check"), Kind::Cargo);
        assert_eq!(
            inject_json("cargo --color always clippy --all-targets").as_deref(),
            Some("cargo --color always clippy --message-format=json --all-targets")
        );
        assert_eq!(kind("cargo --config net.offline=true -Z unstable-options build"), Kind::Cargo);
        assert_eq!(kind("cargo --explain E0308"), Kind::Generic);
        assert_eq!(kind("cargo -C"), Kind::Generic);
        assert_eq!(basename(r"C:\x\CARGO.EXE"), "CARGO");
        assert_eq!(kind(r"C:\x\CARGO.EXE check"), Kind::Cargo);
        assert_eq!(kind(r"C:\x\CARGO.EXE test"), Kind::Tests);
        assert_eq!(kind(r"C:\x\PYTEST.EXE tests"), Kind::Tests);
        assert_eq!(kind(r".\bin\ESLINT.CMD src"), Kind::Lint);
        assert_eq!(inject_json("CARGO.EXE check").as_deref(), Some("CARGO.EXE check --message-format=json"));
        if cfg!(windows) {
            assert_eq!(inject_json(r"C:\x\CARGO.EXE check").as_deref(), Some(r"C:\x\CARGO.EXE check --message-format=json"));
        }
    }

    #[test]
    fn windows_chain_steps_handles_case_env_and_globs() {
        use Step::{Cd, Run};
        assert_eq!(chain_steps(vec!["CD sub", "cargo test"], true), Some(vec![Cd("sub"), Run("cargo test")]));
        for parts in [
            ["SET FOO=1", "echo %FOO%"],
            ["PUSHD sub", "cargo test"],
            ["cd %TEMP%", "dir"],
            [r#"CD "%TEMP%""#, "dir"],
            ["cd sub*", "cargo test"],
            ["cd sub?", "cargo test"],
        ] {
            assert_eq!(chain_steps(parts.to_vec(), true), None, "{parts:?}");
        }
        assert_eq!(chain_steps(vec!["cd sub*", "cargo test"], false), None);
        if cfg!(windows) {
            assert_eq!(split_chain("CD sub && cargo test"), Some(vec![Cd("sub"), Run("cargo test")]));
            assert_eq!(split_chain("SET FOO=1 && echo %FOO%"), None);
            assert_eq!(split_chain("cd %TEMP% && dir"), None);
        }
    }

    #[test]
    fn windows_compress_lint_keeps_backslash_paths_and_drive_letters() {
        let eslint = "\nD:\\repo\\src\\a.ts\n  3:7   error    'x' is assigned a value but never used  no-unused-vars\n  9:1   warning  Unexpected console statement            no-console\n\n✖ 2 problems (1 error, 1 warning)\n";
        assert_eq!(
            compress_lint(eslint),
            "D:\\repo\\src\\a.ts\n  3:7   error    'x' is assigned a value but never used  no-unused-vars\n  9:1   warning  Unexpected console statement            no-console\n✖ 2 problems (1 error, 1 warning)"
        );
        let biome = "C:\\repo\\src\\a.ts:1:1 lint/style/useConst  FIXABLE  ━━━━━━━━━━\n\n  × This let declares a variable that is only assigned once.\n\n  > 1 │ let a = 1;\n      │ ^^^\n\n  i Safe fix: Use const instead.\n\nChecked 4 files in 3ms. No fixes applied.\nFound 1 error.";
        let out = compress_lint(biome);
        assert!(out.starts_with("C:\\repo\\src\\a.ts:1:1 lint/style/useConst") && out.contains("× This let") && out.ends_with("Found 1 error."), "{out}");
        assert!(!out.contains('│') && !out.contains("Safe fix"), "{out}");
        let tsc = "D:\\repo\\src\\a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\n\n12 const n: number = 'x';\nFound 1 error.";
        assert_eq!(
            compress_lint(tsc),
            "D:\\repo\\src\\a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\nFound 1 error."
        );
    }

    #[cfg(unix)]
    #[test]
    fn commands_see_ci_unless_it_is_already_set() {
        // CI runners set CI themselves; then the inherited value must pass through.
        let want = std::env::var("CI").unwrap_or_else(|_| "1".into());
        let dir = tmp();
        assert!(execute(r#"echo "CI=[$CI]""#, dir.path(), 10).out.contains(&format!("CI=[{want}]")));
        assert!(execute(r#"CI= sh -c 'echo "CI=[$CI]"'"#, dir.path(), 10).out.contains("CI=[]"));
        assert!(verify(r#"test "$CI" = "$WANT""#.replace("$WANT", &want).as_str(), dir.path(), 10, 500).contains("PASS"));
    }

    #[test]
    fn execute_chain_and_run_work_cross_platform_including_expired_deadline() {
        let dir = tmp();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let pass = execute_chain(&[Step::Cd("sub"), Step::Run("echo chain_ok")], dir.path(), 10, Duration::from_secs(10));
        assert_eq!(pass.status, Status::Pass);
        assert_eq!(pass.steps.len(), 1);
        assert!(pass.steps[0].1.as_ref().unwrap().out.contains("chain_ok"));

        let missing = execute_chain(&[Step::Cd("missing"), Step::Run("echo never")], dir.path(), 10, Duration::from_secs(10));
        assert_eq!(missing.status, Status::Fail("cd: no such directory: missing".into()));
        assert!(body(&missing, false, budget::CAP).ends_with("Not run: `echo never`"));

        let fail = execute_chain(&[Step::Run("echo one"), Step::Run("exit 4"), Step::Run("echo never")], dir.path(), 10, Duration::from_secs(10));
        assert_eq!(fail.status, Status::Fail("exit 4".into()));
        assert!(body(&fail, false, budget::CAP).ends_with("Not run: `echo never`"));

        // An already-expired deadline records Timeout without spawning the step.
        let marker = dir.path().join("should_not_exist");
        let cmd = if cfg!(windows) { "echo x > should_not_exist" } else { "touch should_not_exist" };
        let expired = execute_chain(&[Step::Run(cmd), Step::Run("echo skipped")], dir.path(), 0, Duration::ZERO);
        assert_eq!(expired.status, Status::Timeout);
        assert_eq!(expired.steps.len(), 2);
        let first = expired.steps[0].1.as_ref().unwrap();
        assert_eq!(first.status, Status::Timeout);
        assert_eq!(first.ms, 0);
        assert!(expired.steps[1].1.is_none());
        assert!(!marker.exists(), "step should not have spawned after expired deadline");

        let cwd = dir.path().to_str().unwrap();
        let one = run(json!({"cwd": cwd, "commands": [{"command": "echo single_ok"}]})).unwrap();
        assert!(one.starts_with("Checks: 1/1 passed") && one.contains("single_ok"), "{one}");
        let two = run(json!({"cwd": cwd, "commands": [{"command": "echo a"}, {"command": "exit 2"}]})).unwrap();
        assert!(two.starts_with("Checks: 1/2 passed, 1 failed") && two.contains("FAIL (exit 2)"), "{two}");
    }

    #[test]
    fn filter_fails_on_usage_conftest_eslint_crash_and_no_tests() {
        for (cmd, raw) in [
            ("pytest --nope", "ERROR: usage: pytest [options]\npytest: error: unrecognized arguments: --nope"),
            ("pytest", "ImportError while loading conftest '/w/tests/conftest.py'.\nE   ModuleNotFoundError: No module named 'x'"),
            ("npx eslint src", "Oops! Something went wrong! :(\n\nESLint: 9.0.0"),
            ("npx jest", "No tests found, exiting with code 1\nRun with `--passWithNoTests` to exit with code 0"),
        ] {
            assert!(filter(cmd, raw).1, "expected fail for `{cmd}` on `{raw}`");
        }
        assert!(!filter("npx jest --passWithNoTests", "No tests found, exiting with code 0").1);
    }

    #[test]
    fn verbose_pytest_passed_lines_are_passing() {
        assert!(!filter("pytest -v", "tests/t.py::test_parse[1-error] PASSED\n===== 2 passed in 0.01s =====").1);
    }

    #[test]
    fn charset_designator_escape_is_stripped() {
        assert_eq!(strip_ansi("\x1b(BFAIL a \x1b)0x\x1b*Ay\x1b+Bz"), "FAIL a xyz");
        assert!(filter("npx jest", "\x1b(BFAIL src/a.test.js").1);
    }

    #[cfg(unix)]
    #[test]
    fn runaway_output_is_killed_at_the_cap() {
        let r = execute("yes", tmp().path(), 60);
        assert_eq!(r.status, Status::Fail(format!("output over {} MiB, killed", OUTPUT_CAP >> 20)));
        assert!(r.ms < 30_000, "took {}ms", r.ms);
    }

    #[test]
    fn clean_keeps_one_buffer_and_collapses_like_before() {
        assert_eq!(clean(""), "");
        assert_eq!(clean("\n\n\na\n\n\nb\r\n\n"), "a\n\nb");
        let big = "x\n".repeat(1 << 20);
        assert_eq!(clean(&big).len(), big.len() - 1);
    }

    #[cfg(unix)]
    #[test]
    fn live_process_groups_are_tracked_for_the_signal_handler() {
        let dir = tmp();
        let p = dir.path().to_path_buf();
        let t = std::thread::spawn(move || execute("echo $$ > pid; sleep 1", &p, 10));
        let pid = (0..100)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(20));
                std::fs::read_to_string(dir.path().join("pid")).ok().and_then(|s| s.trim().parse::<i32>().ok())
            })
            .unwrap();
        assert!(LIVE.iter().any(|s| s.load(Ordering::SeqCst) == pid), "pgid {pid} not tracked");
        assert_eq!(t.join().unwrap().status, Status::Pass);
        assert!(!LIVE.iter().any(|s| s.load(Ordering::SeqCst) == pid), "pgid {pid} not cleared");
    }

    #[cfg(unix)]
    #[test]
    fn one_deadline_covers_queued_commands() {
        let dir = tmp();
        let started = Instant::now();
        let out = run(json!({
            "cwd": dir.path().to_str().unwrap(), "concurrency": 1, "timeoutSec": 1,
            "commands": [{"command": "sleep 2"}, {"command": "sleep 2"}, {"command": "sleep 2"}]
        }))
        .unwrap();
        assert!(started.elapsed() < Duration::from_millis(1800), "took {:?}", started.elapsed());
        assert!(out.starts_with("Checks: 0/3 passed, 1 failed, 2 not run (time limit of 1s used up; run them in another call) (wall: "), "{out}");
        assert!(out.matches("## [TIMEOUT ").count() == 1 && out.matches("## [NOT RUN] sleep 2").count() == 2, "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_never_started_is_not_run() {
        let dir = tmp();
        let out = run(json!({
            "cwd": dir.path().to_str().unwrap(), "concurrency": 1, "timeoutSec": 1,
            "commands": [{"command": "sleep 5"}, {"name": "later", "command": "echo x"}]
        }))
        .unwrap();
        assert!(out.starts_with("Checks: 0/2 passed, 1 failed, 1 not run (time limit of 1s used up; run them in another call) (wall: "), "{out}");
        assert!(out.contains("\n\n## [TIMEOUT ") && out.ends_with("\n\n## [NOT RUN] later\n$ echo x"), "{out}");
        assert_eq!(out.matches("TIMED OUT").count(), 1, "{out}");
    }

    #[test]
    fn time_limit_is_clamped_to_150_seconds() {
        assert_eq!(MAX_TIMEOUT, 150);
        assert_eq!(time_limit(Some(170)), 150);
        assert_eq!(time_limit(Some(150)), 150);
        assert_eq!(time_limit(None), DEFAULT_TIMEOUT);
        assert_eq!(time_limit(Some(0)), 1);
    }

    fn ran(status: Status, command: &str, out: &str, dir: &Path) -> Run {
        let (kind, out) = (kind(command), out.to_string());
        Run { status, ms: 0, out, kind, injected: false, timeout: 1, allowed: Duration::from_secs(1), steps: Vec::new(), command: command.into(), dir: dir.to_path_buf() }
    }

    #[test]
    fn passing_lines_mark_zero_tests_skips_and_warnings() {
        let mark = |command: &str, out: &str| pass_summary(&ran(Status::Pass, command, out, Path::new(".")));
        let zero = " [WARNING: 0 tests ran]";
        assert!(mark("node --test", "ℹ tests 0\nℹ suites 0\nℹ pass 0\nℹ fail 0\nℹ duration_ms 4.2").ends_with(zero));
        assert!(mark("python3 -m unittest", "\n----------------------------------------------------------------------\nRan 0 tests in 0.000s\n\nOK").ends_with(zero));
        assert!(mark("pytest", "collected 0 items\n\n====== no tests ran in 0.01s ======").ends_with(zero));
        let mixed = "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\nrunning 12 tests\ntest result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
        assert_eq!(mark("cargo test", mixed), "test result: ok. 12 passed; 0 failed; 0 ignored (2 suites)");
        assert_eq!(mark("pytest", "a.py ..s\n3 skipped\n===== 5 passed in 0.10s ====="), "===== 5 passed in 0.10s ===== [3 skipped]");
        assert_eq!(mark("pytest", "===== 5 passed, 3 skipped in 0.10s ====="), "===== 5 passed, 3 skipped in 0.10s =====");
        let vite = "src/a.ts(3,7): warning TS6133: 'x' is declared but its value is never read.\nsrc/b.ts(9,1): warning TS6133: 'y' is declared but its value is never read.\nBuilt in 0.8s";
        assert!(mark("vite build", vite).ends_with("Built in 0.8s [2 warnings]"), "{}", mark("vite build", vite));
        assert_eq!(marks("warning: a\nwarning: b\n0 errors, 2 warnings", "0 errors, 2 warnings"), "");
        assert_eq!(marks("ℹ tests 0\nℹ skipped 2\nwarning: odd", "ℹ tests 0"), " [WARNING: 0 tests ran; 2 skipped; 1 warning]");
        // Per-test lines are not counts; a clean output gets no mark.
        assert_eq!(marks("✔ handles 3 skipped tasks\n✔ emits warning: x\nℹ tests 2\nℹ pass 2", "ℹ tests 2"), "");
        assert_eq!(marks("All 3 tests passed", "All 3 tests passed"), "");
        let skipped = "collected 0 items\n===== 2 skipped in 0.01s =====";
        assert!(mark("pytest", skipped).ends_with(zero));
        assert_eq!(filter("pytest", skipped), ("[agyfast-rs PASS] pytest: collected 0 items | ===== 2 skipped in 0.01s =====".to_string(), false), "cli filter gets no marks");
    }

    #[cfg(unix)]
    #[test]
    fn pass_marks_reach_check_lines_chains_and_verify() {
        let dir = tmp();
        let node = "printf 'ℹ tests 0\\nℹ pass 0\\n'";
        let out = run(json!({"cwd": dir.path().to_str().unwrap(), "commands": [{"command": node}, {"command": "true && printf 'ℹ tests 0'"}]})).unwrap();
        assert!(out.starts_with("Checks: 2/2 passed (wall: "), "{out}");
        let line = out.lines().find(|l| l.starts_with("- [PASS ")).unwrap();
        assert!(line.ends_with("ℹ tests 0 [WARNING: 0 tests ran]"), "{out}");
        assert!(out.lines().any(|l| l.starts_with("  [PASS ") && l.ends_with(" [WARNING: 0 tests ran]")), "{out}");
        let v = verify(node, dir.path(), 10, 500);
        assert!(v.starts_with("Verify [PASS in ") && v.ends_with(" [WARNING: 0 tests ran]"), "{v}");
    }

    #[test]
    fn watch_commands_are_recognised() {
        for c in [
            "npx tsc --watch", "jest --watchAll", "jest --watch-all", "tsc -w", "npx webpack -w", "rollup -c -w", "esbuild app.js -w",
            "vite build -w", "nodemon -w src app.js", "mocha -w", "sass -w in:out", "tailwindcss -i a.css -w", "nodemon app.js",
            "pytest-watch", "cargo watch -x test", "vite dev", "npx next dev", "nuxt dev", "astro dev", "remix dev", "npx vitest",
            "CI=1 npx vitest --watch", "cd web && npx vitest",
        ] {
            assert!(watch_mode(c), "{c}");
        }
        for c in [
            "jest --watch=false", "jest --no-watch", "tsc --watch false", "npx vitest run", "vitest --run", "cargo test", "jest -w 4",
            "grep -w x f", "tsc -w --version", "vite build", "next build", "make test", "npx vitest --watch=false",
        ] {
            assert!(!watch_mode(c), "{c}");
        }
        let hint = "\nHint: this looks like a watch or dev-server command; pass a run-once flag or another command.";
        let timed_out = |c: &str| body(&ran(Status::Timeout, c, "ready", Path::new(".")), false, budget::CAP);
        assert!(timed_out("npx vitest").ends_with(&format!("ready{hint}")), "{}", timed_out("npx vitest"));
        assert!(!timed_out("cargo test").contains("Hint:") && !timed_out("npx vitest run").contains("Hint:"));
        assert!(!body(&ran(Status::Fail("exit 1".into()), "npx vitest", "x", Path::new(".")), false, budget::CAP).contains("Hint:"));
    }

    // `node --test` failing under `make test-web`, as in the 14test hard-benchmark run (paths shortened).
    const MAKE_TEST_WEB: &str = "node --test web/test/\n✔ formats money (0.61ms)\n✔ formats dates (0.22ms)\n✔ pads ids (0.1ms)\n✔ renders rows (0.4ms)\n✔ sorts parcels (0.3ms)\n✔ groups by zone (0.2ms)\n✔ escapes html (0.1ms)\n✖ formats tier price (1.12ms)\n  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n\n  790 !== 420\n\n      at TestContext.<anonymous> (file:///w/web/test/format.test.js:14:10)\n      at Test.run (node:internal/test_runner/test:979:25)\n      at Test.processPendingSubtests (node:internal/test_runner/test:677:18)\n      at Test.postRun (node:internal/test_runner/test:1090:19)\n      at Test.run (node:internal/test_runner/test:1018:12) {\n    generatedMessage: true,\n    code: 'ERR_ASSERTION',\n    actual: 790,\n    expected: 420,\n    operator: 'strictEqual'\n  }\n\nℹ tests 8\nℹ suites 0\nℹ pass 7\nℹ fail 1\nℹ duration_ms 52.1\nmake: *** [test-web] Error 1";

    #[test]
    fn failed_bodies_drop_passing_tests_and_runtime_frames() {
        for command in ["make test-web", "node --test web/test/"] {
            let out = compress_failed(kind(command), MAKE_TEST_WEB, budget::CAP);
            assert!(!out.contains('✔') && !out.contains("node:internal"), "{out}");
            for want in ["✖ formats tier price", "AssertionError [ERR_ASSERTION]", "790 !== 420", "web/test/format.test.js:14:10", "ℹ fail 1", "Error 1"] {
                assert!(out.contains(want), "missing {want}: {out}");
            }
        }
        let verbose = "test_a (t.T.test_a) ... ok\nok 1 - adds\n--- PASS: TestOk (0.00s)\n=== RUN   TestBad\nt.py::test_b PASSED  [ 50%]\nFAIL: test_c\n--- FAIL: TestBad";
        assert_eq!(compress_failed(Kind::Generic, verbose, budget::CAP), "FAIL: test_c\n--- FAIL: TestBad");
        // A passing body is untouched.
        assert!(compress(Kind::Generic, MAKE_TEST_WEB, budget::CAP).contains("✔ formats money"));
    }

    fn numbered(n: usize, at: &[(usize, &str)]) -> String {
        (1..=n).map(|i| at.iter().find(|a| a.0 == i).map_or(format!("log {i}"), |a| a.1.to_string())).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn long_failures_keep_windows_around_errors() {
        let has = |out: &str, i: usize| out.lines().any(|l| l == format!("log {i}"));
        let out = compress_failed(Kind::Tests, &numbered(400, &[(180, "E       assert 790 == 420")]), budget::CAP);
        assert!(out.contains("\nE       assert 790 == 420\n") && has(&out, 179) && has(&out, 188) && !has(&out, 189) && !has(&out, 178), "{out}");
        assert!((386..=400).all(|i| has(&out, i)) && !has(&out, 385), "{out}");
        assert!(out.starts_with("... [178 lines omitted] ...\nlog 179") && out.contains("log 188\n... [197 lines omitted] ...\nlog 386"), "{out}");

        let out = compress_failed(kind("python3 -m unittest"), &numbered(300, &[(150, "AssertionError: 790 != 420")]), budget::CAP);
        assert!(has(&out, 149) && has(&out, 153) && !has(&out, 154) && !has(&out, 148), "{out}");

        let plain = numbered(300, &[]);
        assert_eq!(compress_failed(Kind::Generic, &plain, budget::CAP), generic(&plain));
        // The only error is in the kept tail and the tail is over its share: folded, not a panic.
        let late = compress_failed(Kind::Generic, &numbered(300, &[(295, &format!("error: {}", "x".repeat(900)))]), 400);
        assert!(late.len() <= 400 && late.contains("error: xxx"), "{late}");
        let short = numbered(40, &[(20, "error: boom")]);
        assert_eq!(compress_failed(Kind::Generic, &short, budget::CAP), short);

        assert!(root_cause("E   FileNotFoundError: data.csv") && root_cause("E       assert 790 == 420") && root_cause("Caused by: x"));
        assert!(root_cause("=================== FAILURES ===================") && root_cause("[ERROR] COMPILATION ERROR :"));
        assert!(!root_cause("E   error = 1") && error_line("E   error = 1"));
        for benign in ["0 errors, 2 warnings", "Tests run: 5, Failures: 0, Errors: 0", "no errors found", "log 12"] {
            assert!(!error_line(benign), "{benign}");
        }
        for e in ["Traceback (most recent call last):", "src/a.ts(3,1): error TS2322: x", "not ok 3 - adds", "✖ formats", "npm ERR! code 1", "ValueError: x"] {
            assert!(error_line(e), "{e}");
        }
    }

    #[test]
    fn windowed_failures_fit_their_share() {
        let mut at: Vec<(usize, String)> = (1..=600).filter(|i| i % 7 == 0).map(|i| (i, format!("error {i}: {}", "x".repeat(i % 90)))).collect();
        at.push((300, "E   ValueError: deep".into()));
        let at: Vec<(usize, &str)> = at.iter().map(|(i, s)| (*i, s.as_str())).collect();
        let text = numbered(600, &at);
        for kind in [Kind::Tests, Kind::Generic] {
            for max in [0, 50, 100, 140, 361, 1000, 2500, 8000] {
                let out = compress_failed(kind, &text, max);
                assert!(out.len() <= max, "{kind:?} {max}: {} bytes", out.len());
            }
        }
        let out = compress_failed(Kind::Generic, &text, 2500);
        assert!(out.contains("error 7:") && out.ends_with("log 600"), "{out}");
    }

    #[test]
    fn source_context_shows_named_lines_inside_the_cwd() {
        let dir = tmp();
        let p = dir.path();
        let lines = |n: usize| (1..=n).map(|i| format!("code {i}")).collect::<Vec<_>>().join("\n");
        for f in ["api/rates.py", "agent/summary.go", "a.py", "b.py", "c.py", "d.py", ".env"] {
            std::fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
            std::fs::write(p.join(f), lines(60)).unwrap();
        }
        let ctx = |command: &str, out: &str, room: usize| source_context(&ran(Status::Fail("exit 1".into()), command, out, p), "body", room);
        let py = "Traceback (most recent call last):\n  File \"api/rates.py\", line 52, in tier_price\n    raise ValueError\nValueError: bad";
        assert_eq!(ctx("python3 app.py", py, 1000).unwrap(), "\nSource context:\n@ api/rates.py:50-54\n  50 | code 50\n  51 | code 51\n> 52 | code 52\n  53 | code 53\n  54 | code 54");
        let go = ctx("go vet ./...", "# x\nagent/summary.go:17:6: undefined: x", 1000).unwrap();
        assert!(go.starts_with("\nSource context:\n@ agent/summary.go:15-19\n  15 | code 15") && go.contains("\n> 17 | code 17\n"), "{go}");
        let tsc = ctx("npx tsc", "agent/summary.go(9,2): error TS1: x", 1000).unwrap();
        #[cfg(unix)]
        {
            // A FIFO named by a diagnostic is never opened: reading it would block past the timeout.
            let fifo = std::ffi::CString::new(p.join("pipe.go").to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            assert!(ctx("go vet ./...", "pipe.go:1:1: undefined: x", 1000).is_none());
        }
        assert!(tsc.contains("@ agent/summary.go:7-11"), "{tsc}");

        let frames: String = ["a.py", "b.py", "c.py", "d.py"].iter().map(|f| format!("  File \"{}\", line 5, in f\n", p.join(f).display())).collect();
        let four = ctx("pytest", &frames, 2000).unwrap();
        let order: Vec<&str> = four.lines().filter(|l| l.starts_with("@ ")).collect();
        assert_eq!(order, ["@ d.py:3-7", "@ c.py:3-7", "@ b.py:3-7"]);

        let outside = tmp();
        std::fs::write(outside.path().join("case.py"), lines(500)).unwrap();
        let far = format!("  File \"{}\", line 400, in run", outside.path().join("case.py").display());
        assert_eq!(ctx("pytest", &far, 1000), None);
        assert_eq!(ctx("pytest", "  File \"../x/case.py\", line 4, in run\n  File \"/usr/lib/python3/unittest/case.py\", line 400", 1000), None);
        assert_eq!(ctx("make", ".env:3: error", 1000), None);
        assert_eq!(ctx("python3 app.py", py, 139), None);
        assert_eq!(ctx("cargo build", "agent/summary.go:17:6: undefined: x", 1000), None);
        let shown = source_context(&ran(Status::Fail("exit 1".into()), "go vet", "agent/summary.go:17:6: x", p), "  17 | x := 1", 1000);
        assert_eq!(shown, None);
    }

    #[cfg(unix)]
    #[test]
    fn run_adds_source_context_only_with_room() {
        let dir = tmp();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        std::fs::write(dir.path().join("api/rates.py"), (1..=60).map(|i| format!("v{i} = {i}\n")).collect::<String>()).unwrap();
        let cwd = dir.path().to_str().unwrap();
        let cmd = "echo '  File \"api/rates.py\", line 52, in tier_price'; exit 1";
        let out = run(json!({"cwd": cwd, "commands": [{"name": "py", "command": cmd}]})).unwrap();
        assert!(out.ends_with("Source context:\n@ api/rates.py:50-54\n  50 | v50 = 50\n  51 | v51 = 51\n> 52 | v52 = 52\n  53 | v53 = 53\n  54 | v54 = 54"), "{out}");
        let v = verify(cmd, dir.path(), 10, 1000);
        assert!(v.contains("\nSource context:\n@ api/rates.py:50-54\n"), "{v}");

        let big = format!("seq 1 400; {cmd}");
        let out = run(json!({"cwd": cwd, "maxChars": 600, "commands": [{"name": "py", "command": big}]})).unwrap();
        assert!(out.len() <= 600 && !out.contains("Source context:"), "{out}");
    }

    #[test]
    fn cd_with_inner_quotes_runs_through_the_shell() {
        assert_eq!(split_chain("cd \"my dir\"/sub && pwd"), None);
        assert_eq!(split_chain("cd 'a b' && pwd"), Some(vec![Step::Cd("a b"), Step::Run("pwd")]));
    }

    #[test]
    fn silent_test_runs_are_not_judged_but_silent_linters_pass() {
        let (out, failed) = filter("pytest", "");
        assert!(!failed && out.lines().next() == Some("[agyfast-rs] pytest (status not judged)") && !out.contains("PASS"), "{out}");
        assert!(filter("pytest", "\n\n").0.contains("(status not judged)"));
        assert!(filter("pytest", "===== 3 passed in 0.10s =====").0.starts_with("[agyfast-rs PASS]"));
        for lint in ["npx tsc --noEmit", "npx eslint src"] {
            let (out, failed) = filter(lint, "");
            assert!(!failed && out.starts_with("[agyfast-rs PASS]"), "{out}");
        }
    }

    #[test]
    fn sh_candidates_follow_path_git_and_install_roots_in_order() {
        let p = |parts: &[&str]| parts.iter().fold(PathBuf::from("/"), |acc, s| acc.join(s));
        let path = std::env::join_paths([p(&["t", "Git", "cmd"]), p(&["usr", "bin"])]).unwrap();
        let (pf, la) = (p(&["pf"]), p(&["la"]));
        let got = sh_candidates(Some(&path), Some(pf.as_os_str()), Some(la.as_os_str()), |d| d.ends_with("cmd"));
        let want = [
            p(&["t", "Git", "cmd", "sh.exe"]),
            p(&["usr", "bin", "sh.exe"]),
            p(&["t", "Git", "bin", "sh.exe"]),
            p(&["t", "Git", "usr", "bin", "sh.exe"]),
            p(&["pf", "Git", "bin", "sh.exe"]),
            p(&["pf", "Git", "usr", "bin", "sh.exe"]),
            p(&["la", "Programs", "Git", "bin", "sh.exe"]),
            p(&["la", "Programs", "Git", "usr", "bin", "sh.exe"]),
        ];
        assert_eq!(got, want);
        assert!(sh_candidates(None, None, None, |_| true).is_empty());
    }

    #[test]
    fn shell_problem_stops_posix_without_sh_and_cmd_in_unc_dirs() {
        let here = Path::new(".");
        let unc = Path::new(r"\\server\share\repo");
        for c in ["cargo test\ncargo build", "cargo test | tee out.log", "ls"] {
            assert!(shell_problem(c, here, false).is_some_and(|e| e.contains("no sh.exe found")), "{c}");
            assert_eq!(shell_problem(c, here, true), None, "{c}");
        }
        assert_eq!(shell_problem("cargo test", here, false), None);
        assert!(shell_problem("cargo test", unc, false).is_some_and(|e| e.contains(r"UNC directory \\server\share\repo")));
        // With sh found, a plain command still goes to cmd.exe; a POSIX one runs under sh as before.
        assert!(shell_problem("cargo test", unc, true).is_some());
        assert_eq!(shell_problem("ls", unc, true), None);
        assert!(shell_problem("cargo test", Path::new(r"\\?\UNC\server\share"), false).is_some());
        assert!(shell_problem("cargo test", Path::new("//wsl.localhost/Ubuntu/home"), false).is_some());
        assert_eq!(shell_problem("cargo test", Path::new(r"\\?\C:\repo"), false), None);
        assert_eq!(shell_problem("cargo test", Path::new(r"C:\repo"), false), None);
    }

    #[test]
    fn windows_stateful_steps_run_the_chain_as_one_shell() {
        use Step::Run;
        for parts in [
            [r".venv\Scripts\activate", "pytest"],
            ["conda activate x", "pytest"],
            ["call x.bat", "cargo build"],
            ["CALL env", "cargo build"],
            ["chdir sub", "cargo test"],
            ["D:", "cargo test"],
            ["build.cmd", "cargo test"],
            [r".\scripts\env.BAT", "cargo test"],
            ["setlocal", "cargo test"],
            ["path C:\\x", "cargo test"],
            [r"cd D:\work", "cargo test"],
        ] {
            assert_eq!(chain_steps(parts.to_vec(), true), None, "{parts:?}");
        }
        assert_eq!(chain_steps(vec!["cargo check", "cargo test"], true), Some(vec![Run("cargo check"), Run("cargo test")]));
        assert_eq!(chain_steps(vec!["cd sub", "cargo test"], true), Some(vec![Step::Cd("sub"), Run("cargo test")]));
        // Only cmd.exe has this state.
        assert_eq!(chain_steps(vec!["build.cmd", "cargo test"], false), Some(vec![Run("build.cmd"), Run("cargo test")]));
    }

    #[test]
    fn needs_sh_routes_posix_tools_but_not_cmd_namesakes() {
        for c in ["cargo test | tee out.log", "git ls-files | xargs wc -l", "diff a b", "chmod +x run"] {
            assert!(needs_sh(c), "expected sh route: {c}");
        }
        for c in [r#"find "x" f"#, "mkdir a", "sort x", "timeout /t 5"] {
            assert!(!needs_sh(c), "unexpected sh route: {c}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn timeout_report_states_the_time_given() {
        let dir = tmp();
        let cwd = dir.path().to_str().unwrap().to_string();
        let c = cwd.clone();
        let single = std::thread::spawn(move || run(json!({"cwd": c, "timeoutSec": 3, "commands": [{"command": "sleep 5"}]})).unwrap());
        let out = run(json!({"cwd": cwd, "concurrency": 1, "timeoutSec": 3, "commands": [{"command": "sleep 2"}, {"command": "sleep 5"}]})).unwrap();
        let late = out.split("## [TIMEOUT").nth(1).unwrap_or_default();
        assert!(!late.contains("after 3s") && (late.contains("TIMED OUT after 1.") || late.contains("TIMED OUT after 0.9")), "{out}");
        assert!(late.contains("(the rest of the 3s limit was used by earlier commands)"), "{out}");
        let single = single.join().unwrap();
        assert!(single.contains("TIMED OUT after 3s, process group killed") && !single.contains("the rest of"), "{single}");
    }

    #[test]
    fn locations_keep_paths_with_spaces_longest_first() {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(locations("my proj/a.py:2: error: boom"), [(owned(&["my proj/a.py", "proj/a.py"]), 2)]);
        assert_eq!(locations(r"C:\My Project\src\a.ts(12,4): error TS2322"), [(owned(&[r"C:\My Project\src\a.ts", r"Project\src\a.ts"]), 12)]);
        assert_eq!(locations("ERROR: lint 'x y/b.py:3:1: bad'"), [(owned(&["x y/b.py", "y/b.py"]), 3)]);
        assert_eq!(locations("a.go:5:2: x\nC:\\r\\a.ts:7: y\nb.ts(9): z"), [(owned(&["a.go"]), 5), (owned(&[r"C:\r\a.ts"]), 7), (owned(&["b.ts"]), 9)]);
        assert!(locations("  --> src/main.rs:6:18\n  3:7  error  x\na.py:12:grep hit").is_empty());

        let dir = tmp();
        let p = dir.path();
        for (f, word) in [("my proj/a.py", "real"), ("proj/a.py", "decoy")] {
            std::fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
            std::fs::write(p.join(f), (1..=5).map(|i| format!("{word} {i}\n")).collect::<String>()).unwrap();
        }
        let ctx = source_context(&ran(Status::Fail("exit 1".into()), "mypy .", "my proj/a.py:2: error: boom", p), "body", 1000).unwrap();
        assert!(ctx.contains("@ my proj/a.py:1-4") && ctx.contains("> 2 | real 2") && !ctx.contains("decoy"), "{ctx}");
    }

    #[test]
    fn read_capped_omits_middle_past_cap() {
        use std::io::Write;
        let mut small = tempfile::tempfile().unwrap();
        small.write_all(b"small output").unwrap();
        assert_eq!(read_capped(&mut small).unwrap(), "small output");

        let mut big = tempfile::tempfile().unwrap();
        let total = READ_CAP + 1234;
        big.set_len(total).unwrap();
        big.seek(SeekFrom::Start(0)).unwrap();
        big.write_all(b"HEAD").unwrap();
        big.seek(SeekFrom::Start(total - 4)).unwrap();
        big.write_all(b"TAIL").unwrap();
        let out = read_capped(&mut big).unwrap();
        let marker = "\n... [1234 bytes of output omitted] ...\n";
        assert!(out.starts_with("HEAD") && out.ends_with("TAIL") && out.contains(marker));
        assert_eq!(out.len(), READ_CAP as usize + marker.len());
    }
}
