//! Fail-fast working-directory guard. Hosts may start the MCP server inside the
//! plugin directory; silently searching or editing there would be wrong.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// `\\?\D:\x` -> `D:\x` when it is a plain drive path (not `\\?\UNC\`), else `None`.
#[cfg_attr(not(windows), allow(dead_code))]
fn strip_verbatim(s: &str) -> Option<&str> {
    let rest = s.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' && !rest.contains('/')).then_some(rest)
}

/// Windows `canonicalize()` returns verbatim paths that cmd.exe rejects as a cwd; undo that. Identity elsewhere.
pub fn simplify(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(r) = p.to_str().and_then(strip_verbatim) {
        return PathBuf::from(r);
    }
    p
}

/// `\\?\`-prefixed form of a drive path of 248+ bytes, for the Win32 calls tempfile makes (no long-path manifest).
/// 248: the temp file `dir\.tmpXXXXXX` is 11 bytes longer than its directory, so shorter targets stay under 260.
/// shortcut: a long new file name ending in "." or " " is created literally (verbatim paths skip Win32 trimming); upgrade if that bites
#[cfg(windows)]
pub fn long(p: &Path) -> std::borrow::Cow<'_, Path> {
    let disk = matches!(p.components().next(), Some(Component::Prefix(x)) if matches!(x.kind(), std::path::Prefix::Disk(_)));
    if !disk || p.as_os_str().len() < 248 {
        return p.into();
    }
    let mut s = OsString::from(r"\\?\");
    s.push(p);
    PathBuf::from(s).into()
}

/// Canonical path of a file that may not exist yet; resolves existing prefixes
/// (following symlinks) and normalizes any remaining tail lexically.
pub fn canonical(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return simplify(p);
    }
    // `/` is a literal in a verbatim path; rebuilding it under a plain prefix would make `x/../y` a separator walk.
    // Kept verbatim, its prefix never matches the plain cwd, so the write guard refuses it.
    #[cfg(windows)]
    if path.to_str().is_some_and(|s| s.starts_with(r"\\?\") && s.contains('/')) {
        return path.to_path_buf();
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let mut cur = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(c),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(s) => {
                cur.push(s);
                // a later `..` can pop a missing component and expose a symlink
                if let Ok(p) = cur.canonicalize() {
                    cur = simplify(p);
                }
            }
        }
    }
    simplify(cur)
}

/// Identity key for dedup and lock names: NTFS is case-insensitive, so fold case on Windows (key only, never open it).
pub fn key(p: &Path) -> OsString {
    if cfg!(windows) { p.to_string_lossy().to_lowercase().into() } else { p.as_os_str().to_owned() }
}

fn is_plugin_root_with(dir: &Path, env_root: Option<OsString>) -> bool {
    let env_root = env_root.and_then(|p| PathBuf::from(p).canonicalize().ok()).map(simplify);
    env_root.as_deref() == Some(dir)
        || (dir.join("plugin.json").is_file() && dir.join("mcp_config.json").is_file())
}

fn is_plugin_root(dir: &Path) -> bool {
    is_plugin_root_with(dir, std::env::var_os("PLUGIN_ROOT"))
}

/// Resolve the directory a tool call works in. An explicit `cwd` must be an
/// existing directory; without one the process cwd is used unless it is the
/// plugin's own install directory.
pub fn resolve(cwd: Option<&str>) -> Result<PathBuf, String> {
    match cwd.map(str::trim).filter(|s| !s.is_empty()) {
        Some(given) => PathBuf::from(given)
            .canonicalize()
            .ok()
            .map(simplify)
            .filter(|p| p.is_dir())
            .ok_or_else(|| format!("Error: cwd is not an existing directory: {given}")),
        None => {
            let dir = std::env::current_dir()
                .and_then(|p| p.canonicalize())
                .map(simplify)
                .map_err(|e| format!("Error: cannot read process cwd: {e}"))?;
            if is_plugin_root(&dir) {
                return Err(format!(
                    "Error: no cwd given and the process runs inside the plugin directory ({}). Pass an explicit absolute `cwd` (the workspace root).",
                    dir.display()
                ));
            }
            Ok(dir)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_and_accepts_real_dirs() {
        assert!(resolve(Some("/definitely/not/here")).is_err());
        let tmp = std::env::temp_dir();
        assert_eq!(resolve(tmp.to_str()).unwrap(), simplify(tmp.canonicalize().unwrap()));
        let root = tmp.join("agyfast-rs-cwd-test-plugin-root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("plugin.json"), "{}").unwrap();
        std::fs::write(root.join("mcp_config.json"), "{}").unwrap();
        assert!(is_plugin_root(&root));
        let env_only = tmp.join("agyfast-rs-cwd-test-env-only");
        std::fs::create_dir_all(&env_only).unwrap();
        let resolved = resolve(env_only.to_str()).unwrap();
        assert!(!is_plugin_root_with(&resolved, None));
        assert!(is_plugin_root_with(&resolved, Some(env_only.as_os_str().to_os_string())));
        let _ = std::fs::remove_dir_all(&env_only);
    }

    #[test]
    fn strips_only_plain_drive_verbatim_paths() {
        assert_eq!(strip_verbatim(r"\\?\D:\work\x"), Some(r"D:\work\x"));
        assert_eq!(strip_verbatim(r"\\?\UNC\srv\share"), None);
        assert_eq!(strip_verbatim(r"\\?\D:\work/../out"), None);
        assert_eq!(strip_verbatim(r"D:\work"), None);
        assert!(strip_verbatim(&format!(r"\\?\D:\{}", "a".repeat(260))).is_some());
        assert_eq!(key(Path::new("/a/B")), OsString::from(if cfg!(windows) { "/a/b" } else { "/a/B" }));
    }

    #[test]
    fn canonical_resolves_dotdot_and_deep_paths_consistently() {
        let dir = tempfile::tempdir().unwrap();
        let base = simplify(dir.path().canonicalize().unwrap());
        let target = dir.path().join("sub").join("nested").join("..").join("file.txt");
        let before = canonical(&target);
        assert_eq!(before, base.join("sub").join("file.txt"));
        std::fs::create_dir_all(dir.path().join("sub").join("nested")).unwrap();
        assert_eq!(canonical(&target), before);
        #[cfg(unix)]
        {
            let real = dir.path().join("real");
            std::fs::create_dir(&real).unwrap();
            std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
            assert_eq!(
                canonical(&dir.path().join("link/a/b/c.txt")),
                simplify(real.canonicalize().unwrap()).join("a/b/c.txt")
            );
            std::fs::write(real.join("e.txt"), "").unwrap();
            for name in ["new.txt", "e.txt"] {
                assert_eq!(canonical(&dir.path().join("missing/../link").join(name)), canonical(&real.join(name)));
            }
        }
    }
}
