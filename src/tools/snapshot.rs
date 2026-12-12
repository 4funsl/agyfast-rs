use crate::core::budget::fold;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

const MAX_BYTES: usize = 1500;
const MAX_STDIN: usize = 256 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_millis(800);
const GIT_CAP: usize = 64 * 1024;
const SKIP_DIRS: &[&str] = &["node_modules", "target", "dist", "build", "out", "venv", "__pycache__", "vendor"];

/// `name` is in the skip list `list`; `win` (pass `cfg!(windows)`) ignores ASCII case,
/// as the file system there does.
pub(crate) fn skipped(name: &str, list: &[&str], win: bool) -> bool {
    list.iter().any(|d| if win { d.eq_ignore_ascii_case(name) } else { *d == name })
}

/// `git` with the programs a repository can configure (pager, fsmonitor, external diff, signing, hooks,
/// and the clean/smudge drivers named in `filters`, from `git_filters`) switched off. Submodule worktrees
/// are not inspected, so their own filters never run: a submodule whose only change is in its worktree is
/// not listed as modified; a changed submodule commit still is.
pub(crate) fn git_command(cwd: &Path, filters: &[String]) -> Command {
    let mut c = Command::new("git");
    c.args(["--no-pager", "--no-optional-locks"])
        .args(
            ["core.fsmonitor=false", "core.quotePath=false", "core.pager=cat", "diff.external=", "gpg.program=false",
             "gpg.openpgp.program=false", "gpg.ssh.program=false", "gpg.x509.program=false", "core.hooksPath=/dev/null", "diff.ignoreSubmodules=dirty", "diff.submodule=short"]
                .iter()
                .flat_map(|c| ["-c", c]),
        )
        .args(filters.iter().flat_map(|n| {
            ["clean=", "smudge=", "process=", "required=false"].map(|k| format!("filter.{n}.{k}")).into_iter().flat_map(|o| ["-c".to_string(), o])
        }))
        .current_dir(cwd)
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_OPTIONAL_LOCKS", "0")
        // No lazy fetch (and no transport program) in a partial clone; git before 2.44 ignores this and still fetches.
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_EXTERNAL_DIFF")
        .stdin(Stdio::null());
    c
}

/// Names of the configured filter drivers; an error when git cannot be started ("cannot run git: ...")
/// or the drivers cannot all be read or overridden.
pub(crate) fn git_filters(cwd: &Path, deadline: Instant) -> Result<Vec<String>, String> {
    const UNREADABLE: &str = "cannot read git filter config";
    let child = git_command(cwd, &[])
        .args(["config", "-z", "--name-only", "--get-regexp", r"^filter\."])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let (out, truncated) = git_finish(git_start(Some(child)), deadline).ok_or(UNREADABLE)?;
    let mut names: Vec<String> = Vec::new();
    for key in out.split('\0').filter(|k| !k.is_empty()) {
        let name = key.strip_prefix("filter.").and_then(|k| k.rsplit_once('.')).map(|(n, _)| n).ok_or(UNREADABLE)?;
        // `-c` splits at the first '='; a lossy-decoded name would not match the driver.
        if name.contains(['=', '\u{FFFD}']) {
            return Err(UNREADABLE.into());
        }
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    if truncated { Err(UNREADABLE.into()) } else { Ok(names) }
}

fn git_child(cwd: &Path, filters: &[String], args: &[&str]) -> Option<std::process::Child> {
    git_command(cwd, filters).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()
}

struct RunningGit {
    child: std::process::Child,
    reader: std::thread::JoinHandle<Vec<u8>>,
}

fn git_start(child: Option<std::process::Child>) -> Option<RunningGit> {
    let mut child = child?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.by_ref().take(GIT_CAP as u64 + 1).read_to_end(&mut buf);
        buf
    });
    Some(RunningGit { child, reader })
}

fn git_finish(running: Option<RunningGit>, deadline: Instant) -> Option<(String, bool)> {
    let RunningGit { mut child, reader } = running?;
    let rem = deadline.saturating_duration_since(Instant::now());
    match child.wait_timeout(rem) {
        Ok(Some(st)) => {
            let mut buf = reader.join().ok()?;
            let truncated = buf.len() > GIT_CAP;
            if truncated {
                let complete = buf[..GIT_CAP].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
                buf.truncate(complete);
            }
            // Exit 1 with no output is `git config --get-regexp` finding nothing; status and log
            // treat empty output as unavailable anyway.
            if st.success() || truncated || (st.code() == Some(1) && buf.is_empty()) {
                Some((String::from_utf8_lossy(&buf).into_owned(), truncated))
            } else {
                None
            }
        }
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// Branch, dirty/untracked counts and the last commit subjects; `None` outside a repo.
fn git_section(cwd: &Path) -> Option<String> {
    cwd.ancestors().find(|d| d.join(".git").exists())?;
    // All git processes and their stdout readers run under one deadline; status waits for the
    // filter list (it may run clean filters), log runs alongside.
    let deadline = Instant::now() + GIT_TIMEOUT;
    let log = git_start(git_child(cwd, &[], &["log", "--no-show-signature", "-n", "3", "--format=%h %s"]));
    let status = git_filters(cwd, deadline).ok().and_then(|f|git_start(git_child(cwd, &f, &["status", "--ignore-submodules=dirty", "--porcelain=v1", "--branch"])));
    let status = git_finish(status, deadline);
    let log = git_finish(log, deadline);
    let mut text = String::from("Git: ");
    match status {
        Some((s, truncated)) if !s.is_empty() => {
            let mut lines = s.lines();
            let head = lines.next().unwrap_or("").trim_start_matches("## ");
            let branch = head.split("...").next().unwrap_or(head);
            let branch = branch.strip_prefix("No commits yet on ").unwrap_or(branch);
            let (mut dirty, mut untracked) = (0, 0);
            for l in lines {
                if l.starts_with("??") { untracked += 1 } else if !l.trim().is_empty() { dirty += 1 }
            }
            let bound = if truncated { "+" } else { "" };
            text += &format!("branch `{branch}`, {dirty}{bound} dirty, {untracked}{bound} untracked");
        }
        _ => text += "status unavailable",
    }
    for l in log.iter().flat_map(|(text, _)| text.lines()) {
        text += &format!("\n  - {}", fold(l, 72));
    }
    Some(text)
}

fn read(cwd: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(cwd.join(name)).ok()
}

fn stacks(cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(t) = read(cwd, "Cargo.toml").and_then(|t| t.parse::<toml::Table>().ok()) {
        let name = t.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str());
        let mut s = format!("Cargo.toml ({})", name.unwrap_or("workspace"));
        if let Some(m) = t.get("workspace").and_then(|w| w.get("members")).and_then(|m| m.as_array()) {
            let list: Vec<_> = m.iter().filter_map(|v| v.as_str()).take(6).collect();
            s += &format!(" members: {}{}", list.join(", "), if m.len() > 6 { ", ..." } else { "" });
        }
        out.push(s);
    }
    if let Some(Value::Object(p)) = read(cwd, "package.json").and_then(|t| serde_json::from_str(&t).ok()) {
        let mut s = format!("package.json ({})", p.get("name").and_then(Value::as_str).unwrap_or("?"));
        if let Some(Value::Object(sc)) = p.get("scripts") {
            let names: Vec<_> = sc.keys().take(8).map(String::as_str).collect();
            s += &format!(" scripts: {}", names.join(", "));
        }
        out.push(s);
    }
    if let Some(t) = read(cwd, "pyproject.toml").and_then(|t| t.parse::<toml::Table>().ok()) {
        let name = t.get("project").and_then(|p| p.get("name")).or_else(|| t.get("tool")?.get("poetry")?.get("name"));
        out.push(format!("pyproject.toml ({})", name.and_then(|n| n.as_str()).unwrap_or("?")));
    }
    if let Some(m) = read(cwd, "go.mod").and_then(|t| t.lines().find_map(|l| l.strip_prefix("module ").map(|m| m.trim().to_string()))) {
        out.push(format!("go.mod ({m})"));
    }
    out
}

/// Two-level tree honouring .gitignore: `name/ (n): child, child, ...`.
fn tree(cwd: &Path) -> String {
    let walk = ignore::WalkBuilder::new(cwd)
        .max_depth(Some(2))
        .require_git(false)
        .filter_entry(|e| e.depth() == 0 || !(e.file_type().is_some_and(|t| t.is_dir()) && skipped(&e.file_name().to_string_lossy(), SKIP_DIRS, cfg!(windows))))
        .build();
    let mut top: BTreeMap<String, (bool, Vec<String>)> = BTreeMap::new();
    for e in walk.flatten().filter(|e| e.depth() > 0) {
        let Ok(rel) = e.path().strip_prefix(cwd) else { continue };
        let mut parts = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned());
        let (Some(first), second) = (parts.next(), parts.next()) else { continue };
        let entry = top.entry(first).or_insert((false, Vec::new()));
        match second {
            Some(child) => {
                entry.0 = true;
                entry.1.push(child);
            }
            None => entry.0 |= e.file_type().is_some_and(|t| t.is_dir()),
        }
    }
    let mut lines = Vec::new();
    for (i, (name, (dir, kids))) in top.iter_mut().enumerate() {
        kids.sort();
        if i == 30 {
            lines.push(format!("... +{} more", top.len() - 30));
            break;
        }
        lines.push(match dir {
            true => {
                let shown: Vec<_> = kids.iter().take(5).map(String::as_str).collect();
                let more = if kids.len() > 5 { ", ..." } else { "" };
                format!("{name}/ ({}){}{}", kids.len(), if shown.is_empty() { "" } else { ": " }, shown.join(", ") + more)
            }
            false => name.clone(),
        });
    }
    lines.join("\n")
}

/// Workspace snapshot text (git state, manifests, 2-level tree), at most 1500 bytes.
pub fn snapshot(cwd: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.extend(git_section(cwd));
    parts.extend(stacks(cwd));
    let t = tree(cwd);
    if !t.is_empty() {
        parts.push(format!("Tree:\n{t}"));
    }
    fold(&parts.join("\n"), MAX_BYTES)
}

fn strip_bom(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes.strip_prefix(b"\xef\xbb\xbf") {
        bytes = rest;
    }
    bytes
}

pub(crate) fn read_payload() -> Option<Value> {
    if std::io::stdin().is_terminal() {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    // The host may keep stdin open: answer as soon as a complete JSON object arrived.
    std::thread::spawn(move || {
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
        let mut stdin = std::io::stdin().lock();
        while let Ok(n) = stdin.read(&mut chunk) {
            buf.extend_from_slice(&chunk[..n]);
            if n == 0 || buf.len() >= MAX_STDIN || serde_json::from_slice::<Value>(strip_bom(&buf)).is_ok() {
                break;
            }
        }
        let _ = tx.send(serde_json::from_slice::<Value>(strip_bom(&buf)).ok());
    });
    rx.recv_timeout(Duration::from_millis(1500)).ok().flatten()
}

const PATH_LISTS: [&str; 4] = ["workspacePaths", "workspace_paths", "workspaceRoots", "workspace_roots"];

fn workspace_dir(p: &Value) -> Option<PathBuf> {
    let first = |k: &str| p.get(k)?.as_array()?.iter().filter_map(Value::as_str).map(str::trim).find(|s| !s.is_empty());
    let dir = p.get("cwd").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .or_else(|| PATH_LISTS.iter().find_map(|k| first(k)))?;
    Some(PathBuf::from(dir)).filter(|d| d.is_dir())
}

/// Claude Code sends `hook_event_name` and no workspace lists; Antigravity sends workspace paths.
fn wants_claude_shape(p: &Value) -> bool {
    p.get("hook_event_name").is_some_and(Value::is_string) && !PATH_LISTS.iter().any(|k| p.get(k).is_some())
}

fn response(payload: &Value, text: &str) -> Value {
    if wants_claude_shape(payload) {
        json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}})
    } else {
        json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]})
    }
}

const RELEASES: &str = "https://github.com/4funsl/agyfast-rs/releases/latest";

/// `x.y.z` as numbers; anything else is no version.
fn version(s: &str) -> Option<[u64; 3]> {
    let mut p = s.trim().split('.').map(|n| n.parse().ok());
    let v = [p.next()??, p.next()??, p.next()??];
    p.next().is_none().then_some(v)
}

/// The hint when `cached` (where `RELEASES` redirects to, `.../tag/vX.Y.Z`) names a newer version than `current`.
/// `cached` came from the network: only its parsed numbers are printed.
fn update_hint(cached: &str, current: &str) -> Option<String> {
    let [a, b, c] = version(cached.rsplit_once("/tag/v")?.1)?;
    ([a, b, c] > version(current)?).then(|| format!("agyfast-rs {a}.{b}.{c} is available (installed: {current}): {RELEASES}"))
}

/// The hint from the cached answer; once a day `curl` refreshes the cache in the background for the next session,
/// so the hook never waits on the network. `AGYFAST_NO_UPDATE_CHECK` switches both off.
fn update_check() -> Option<String> {
    if std::env::var_os("AGYFAST_NO_UPDATE_CHECK").is_some() {
        return None;
    }
    let cache = crate::core::lock::lock_dir().ok()?.join("latest-release");
    let cached = std::fs::read_to_string(&cache).unwrap_or_default();
    let fresh = cache.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e < Duration::from_secs(24 * 3600)));
    if !fresh && let Ok(f) = std::fs::File::create(&cache) {
        // A failed fetch leaves the cache empty: no hint, and no retry until tomorrow.
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let _ = Command::new("curl").args(["-fsS", "-m", "10", "-o", null, "-w", "%{redirect_url}", RELEASES]).stdin(Stdio::null()).stdout(f).stderr(Stdio::null()).spawn();
    }
    update_hint(&cached, env!("CARGO_PKG_VERSION"))
}

/// `agyfast-rs hook session-start`: read the host payload on stdin, print the hook response.
pub fn hook() {
    let out = read_payload()
        .and_then(|p| {
            let text = snapshot(&crate::core::cwd::simplify(workspace_dir(&p)?.canonicalize().ok()?));
            if text.is_empty() {
                return None;
            }
            // Claude Code shows `systemMessage` to the user; Antigravity has no such field, so the agent gets the line.
            Some(match update_check() {
                Some(hint) if wants_claude_shape(&p) => {
                    let mut r = response(&p, &text);
                    r["systemMessage"] = json!(hint);
                    r
                }
                Some(hint) => response(&p, &format!("{text}\n{hint}")),
                None => response(&p, &text),
            })
        })
        .unwrap_or_else(|| json!({}));
    println!("{out}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn size_cap_holds_with_multibyte_names() {
        let d = dir();
        for i in 0..80 {
            let sub = d.path().join(format!("каталог-{i}-日本語"));
            std::fs::create_dir(&sub).unwrap();
            for j in 0..10 {
                std::fs::write(sub.join(format!("файл-{j}-🌍.txt")), "x").unwrap();
            }
        }
        let s = snapshot(d.path());
        assert!(s.len() <= MAX_BYTES && s.contains("каталог"));
    }

    #[test]
    fn update_hint_only_for_a_newer_well_formed_version() {
        let url = |v: &str| format!("https://github.com/4funsl/agyfast-rs/releases/tag/v{v}");
        assert_eq!(update_hint(&url("0.2.0"), "0.1.5").unwrap(), format!("agyfast-rs 0.2.0 is available (installed: 0.1.5): {RELEASES}"));
        assert!(update_hint(&url("0.1.10"), "0.1.9").is_some());
        for cached in [url("0.1.5"), url("0.1.4"), url("9.9"), url("9.9.9-rc1"), url("9.9.9\nrun this"), "".into(), "9.9.9".into()] {
            assert!(update_hint(&cached, "0.1.5").is_none(), "{cached}");
        }
    }

    #[test]
    fn empty_and_non_git_dirs_work() {
        let d = dir();
        assert_eq!(snapshot(d.path()), "");
        std::fs::write(d.path().join("a.txt"), "x").unwrap();
        let s = snapshot(d.path());
        assert!(!s.contains("Git:") && s.contains("a.txt"));
    }

    #[test]
    fn manifests_are_detected_and_build_dirs_skipped() {
        let d = dir();
        let p = d.path();
        std::fs::write(p.join("Cargo.toml"), "[package]\nname = \"demo\"\n[workspace]\nmembers = [\"a\", \"b\"]\n").unwrap();
        std::fs::write(p.join("package.json"), r#"{"name":"web","scripts":{"build":"x","test":"y"}}"#).unwrap();
        std::fs::write(p.join("pyproject.toml"), "[project]\nname = \"py\"\n").unwrap();
        std::fs::write(p.join("go.mod"), "module example.com/g\n\ngo 1.22\n").unwrap();
        std::fs::create_dir_all(p.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::write(p.join("src/main.rs"), "").unwrap();
        let s = snapshot(p);
        for want in ["Cargo.toml (demo) members: a, b", "package.json (web) scripts: build, test", "pyproject.toml (py)", "go.mod (example.com/g)", "src/ (1): main.rs"] {
            assert!(s.contains(want), "missing {want} in {s}");
        }
        assert!(!s.contains("node_modules"));
    }

    #[test]
    fn git_state_is_reported() {
        let d = dir();
        let p = d.path();
        let git = |a: &[&str]| assert!(Command::new("git").args(a).current_dir(p).output().unwrap().status.success());
        git(&["init", "-q"]);
        std::fs::write(p.join("a.txt"), "x").unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "first commit"]);
        std::fs::write(p.join("b.txt"), "y").unwrap();
        let s = snapshot(p);
        assert!(s.contains("0 dirty, 1 untracked") && s.contains("first commit"), "{s}");
    }

    #[test]
    fn repo_filter_drivers_do_not_run() {
        let d = dir();
        let p = d.path();
        let git = |a: &[&str]| assert!(Command::new("git").args(a).current_dir(p).output().unwrap().status.success());
        git(&["init", "-q"]);
        std::fs::write(p.join(".gitattributes"), "a.txt filter=evil\n").unwrap();
        std::fs::write(p.join("a.txt"), "x\n").unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "c"]);
        git(&["config", "filter.evil.clean", "touch marker; cat"]);
        // Same size, new mtime: status has to re-filter the file to compare it.
        let bump = |t| std::fs::File::options().write(true).open(p.join("a.txt")).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(t)).unwrap();
        bump(1000);
        git(&["status"]); // the setup does run the filter without the overrides
        assert!(std::fs::remove_file(p.join("marker")).is_ok());
        bump(2000);
        // The machine's own git config may add drivers (git-lfs on CI runners).
        assert!(git_filters(p, Instant::now() + Duration::from_secs(10)).unwrap().contains(&"evil".to_string()));
        assert!(snapshot(p).contains("0 dirty"));
        let out = crate::tools::search::run(json!({"cwd": p, "queries": [{"type": "git", "pattern": "diff --stat"}]})).unwrap();
        assert!(out.contains("(empty output)"), "{out}");
        assert!(!p.join("marker").exists());

        // A submodule declaring its own filter (a name the superproject does not override).
        let s = d.path().join("subsrc");
        std::fs::create_dir(&s).unwrap();
        let sgit = |a: &[&str]| assert!(Command::new("git").args(a).current_dir(&s).output().unwrap().status.success());
        sgit(&["init", "-q"]);
        std::fs::write(s.join(".gitattributes"), "*.txt filter=subevil\n").unwrap();
        std::fs::write(s.join("a.txt"), "x\n").unwrap();
        sgit(&["add", "."]);
        sgit(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "c"]);
        std::fs::write(p.join(".gitignore"), "subsrc/\nmarker\n").unwrap();
        git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", "./subsrc", "sub"]);
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "sub"]);
        let sub = p.join("sub");
        assert!(Command::new("git").args(["config", "filter.subevil.clean", "touch submarker; cat"]).current_dir(&sub).status().unwrap().success());
        let sbump = |t| std::fs::File::options().write(true).open(sub.join("a.txt")).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(t)).unwrap();
        sbump(1000);
        git(&["status"]); // the setup reaches the submodule filter without the override
        assert!(std::fs::remove_file(sub.join("submarker")).is_ok());
        let _ = std::fs::remove_file(p.join("marker"));
        sbump(2000);
        for q in ["status", "diff"] {
            crate::tools::search::run(json!({"cwd": p, "queries": [{"type": "git", "pattern": q}]})).unwrap();
        }
        assert!(snapshot(p).contains("0 dirty"));
        assert!(!sub.join("submarker").exists() && !p.join("marker").exists());
        // A per-submodule `ignore = none` outranks diff.ignoreSubmodules; only the command line beats it.
        git(&["config", "submodule.sub.ignore", "none"]);
        sbump(3000);
        for q in ["status", "diff"] {
            crate::tools::search::run(json!({"cwd": p, "queries": [{"type": "git", "pattern": q}]})).unwrap();
        }
        sbump(4000);
        assert!(snapshot(p).contains("0 dirty"));
        assert!(!sub.join("submarker").exists() && !p.join("marker").exists());
    }

    #[test]
    fn repo_hooks_do_not_run() {
        let d = dir();
        let p = d.path();
        let git = |a: &[&str]| assert!(Command::new("git").args(a).current_dir(p).output().unwrap().status.success());
        git(&["init", "-q"]);
        std::fs::write(p.join("a.txt"), "x\n").unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "c"]);
        let hook = p.join(".git/hooks/post-index-change");
        std::fs::write(&hook, "#!/bin/sh\ntouch marker\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // Same content, new mtime: diff refreshes and writes the index, which fires the hook.
        let bump = |t| std::fs::File::options().write(true).open(p.join("a.txt")).unwrap().set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(t)).unwrap();
        bump(1000);
        git(&["-c", "core.hooksPath=.git/hooks", "diff"]);
        assert!(std::fs::remove_file(p.join("marker")).is_ok());
        bump(2000);
        let out = crate::tools::search::run(json!({"cwd": p, "queries": [{"type": "git", "pattern": "diff"}]})).unwrap();
        assert!(out.contains("(empty output)"), "{out}");
        assert!(!p.join("marker").exists());
    }

    #[test]
    fn hook_output_shape_follows_the_payload() {
        let d = dir();
        let cwd = d.path().to_str().unwrap();
        let claude = json!({"hook_event_name": "SessionStart", "cwd": cwd});
        assert_eq!(workspace_dir(&claude).unwrap(), d.path());
        assert_eq!(response(&claude, "t")["hookSpecificOutput"]["additionalContext"], "t");
        let agy = json!({"hookEventName": "SessionStart", "workspacePaths": [cwd]});
        assert_eq!(workspace_dir(&agy).unwrap(), d.path());
        assert_eq!(response(&agy, "t")["injectSteps"][0]["systemMessage"]["systemMessage"], "t");
        assert!(workspace_dir(&json!({"cwd": "/definitely/not/here"})).is_none());
        assert!(serde_json::from_slice::<Value>(strip_bom(b"\xef\xbb\xbf\xef\xbb\xbf{\"cwd\":\"/x\"}")).is_ok());
        assert_eq!(strip_bom(b"{\"a\":1}"), b"{\"a\":1}");
    }

    #[test]
    fn skip_list_ignores_case_on_windows_only() {
        assert!(skipped("node_modules", SKIP_DIRS, false) && skipped("node_modules", SKIP_DIRS, true));
        assert!(!skipped("Node_Modules", SKIP_DIRS, false));
        assert!(skipped("Node_Modules", SKIP_DIRS, true) && skipped("TARGET", SKIP_DIRS, true));
        assert!(!skipped("src", SKIP_DIRS, true) && !skipped("node_module", SKIP_DIRS, true));
    }

    #[test]
    fn tree_works_when_workspace_dir_is_named_build() {
        let d = dir();
        let root = d.path().join("build");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        assert!(tree(&root).contains("src/ (1): a.rs"));
    }

    #[test]
    fn git_finish_caps_at_64k_and_decodes_non_utf8() {
        let d = dir();
        let p = d.path();
        assert!(Command::new("git").args(["init", "-q"]).current_dir(p).output().unwrap().status.success());
        let mut raw = vec![b'a'; 70 * 1024];
        raw[0] = 0xff;
        raw[1] = 0xfe;
        raw[GIT_CAP - 3] = b'\n';
        std::fs::write(p.join("blob.bin"), &raw).unwrap();
        let hash = Command::new("git").args(["hash-object", "-w", "blob.bin"]).current_dir(p).output().unwrap();
        assert!(hash.status.success());
        let hash = String::from_utf8(hash.stdout).unwrap();
        let running = git_start(git_child(p, &[], &["cat-file", "blob", hash.trim()]));
        let (out, truncated) = git_finish(running, Instant::now() + GIT_TIMEOUT).unwrap();
        assert!(truncated && out.ends_with('\n'));
        assert_eq!(out.len(), GIT_CAP + 2); // drop two partial bytes, gain four decoding invalid UTF-8
        assert!(out.starts_with("\u{FFFD}\u{FFFD}aaa"));
    }
}
