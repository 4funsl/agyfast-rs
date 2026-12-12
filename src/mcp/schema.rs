//! Tool definitions for `tools/list`. Schemas stay open (no
//! `additionalProperties: false`) because Antigravity injects `toolSummary`.

use serde_json::{Value, json};

/// The `check` description, with the shell named on Windows only: elsewhere the sentence would be dead weight in every turn's prefix.
fn check_description(win: bool) -> String {
    let base = "Run 1-12 non-interactive commands concurrently, at most 150s per call (a command that could not start is `NOT RUN`: send it again); cargo, test-runner and linter output is compressed to errors and a summary, and a passing line is marked when 0 tests ran. Use it for any build/test/lint command, even one; `&&` steps run in order. CI=1 is set when unset (clear it with `CI= <command>`).";
    if win { format!("{base} Commands run in cmd.exe, or in Git sh when they use POSIX syntax; not PowerShell.") } else { base.to_string() }
}

fn tool(name: &str, description: &str, required: &[&str], mut properties: Value) -> Value {
    properties["cwd"] = json!({"type": "string", "description": "Absolute workspace root."});
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required},
    })
}

pub fn tools() -> Value {
    let max_chars = json!({"type": "integer", "description": "Output byte cap, max 8800."});
    json!([
        tool(
            "search",
            "1-20 searches concurrently in one call; honors .gitignore; text and regex skip lockfiles, `*.min.*` and `*.map` unless `glob` or a file `path` names them. Content hits carry `Lstart-end` enclosing-symbol ranges; a text or regex query with 3 or fewer hits returns their whole definitions, so edit from those lines instead of following up with `read_file`. `symbol` finds one name: definitions first, then imports, uses, tests.",
            &["queries"],
            json!({
                "queries": {"type": "array", "minItems": 1, "maxItems": 20, "items": {
                    "type": "object", "required": ["type", "pattern"], "properties": {
                        "type": {"type": "string", "enum": ["text", "regex", "symbol", "glob", "fuzzy", "git"], "description": "symbol: `pattern` is one identifier."},
                        "pattern": {"type": "string", "description": "For git: read-only arguments, e.g. `status --short`."},
                        "path": {"type": "string"},
                        "glob": {"type": "string", "description": "File filter."},
                        "fileType": {"type": "string", "description": "e.g. rs, ts, py."},
                        "multiline": {"type": "boolean"},
                        "outputMode": {"type": "string", "enum": ["content", "files_with_matches", "count"]},
                        "sortBy": {"type": "string", "enum": ["path", "mtime"]},
                        "caseSensitive": {"type": "boolean"},
                        "contextLines": {"type": "integer", "description": "0-5, larger is clamped; use definition: true for whole functions. Setting it keeps a query with few hits plain."},
                        "definition": {"type": "boolean", "description": "Show each hit's whole enclosing definition (<=60 lines, else ±10) instead of contextLines. Automatic for 3 or fewer hits; false keeps the matching lines only."},
                        "maxResults": {"type": "integer", "description": "1-200."}
                    }
                }},
                "maxChars": max_chars
            }),
        ),
        tool(
            "outline",
            "Symbols with line ranges for up to 40 files (Rust, TS/JS, Python, Go, JSON/TOML/YAML, Markdown headings, SQL, proto, GraphQL, Terraform, Dockerfile, Makefile, CSS, shell). Files of at most 60 lines come back whole and numbered; a batch over the byte cap drops nested symbols first and says how many files were cut. `file#Name[,Name]` returns those definitions' numbered source instead; a name the file lacks gets the closest names with their ranges.",
            &["paths"],
            json!({
                "paths": {"type": "array", "minItems": 1, "maxItems": 40, "items": {"type": "string"}},
                "maxChars": max_chars
            }),
        ),
        tool(
            "edit",
            "Exact-match hunks or file creates for 1-50 files, atomic and locked, then an optional verify command.",
            &["edits"],
            json!({
                "edits": {"type": "array", "minItems": 1, "maxItems": 50, "items": {
                    "type": "object", "required": ["path"], "properties": {
                        "path": {"type": "string"},
                        "hunks": {"type": "array", "items": {"type": "object", "required": ["target", "replacement"], "properties": {
                            "target": {"type": "string", "description": "Exact text; must match once unless replaceAll."},
                            "replacement": {"type": "string"},
                            "startLine": {"type": "integer", "description": "1-based range with endLine that picks one of several matches; a target found once in the file is applied wherever it is. Omit unless the target matches more than once."},
                            "endLine": {"type": "integer"},
                            "replaceAll": {"type": "boolean"}
                        }}},
                        "create": {"type": "string", "description": "New file content; not with hunks."},
                        "overwrite": {"type": "boolean", "description": "Let create replace a file."}
                    }
                }},
                "dryRun": {"type": "boolean"},
                "bestEffort": {"type": "boolean", "description": "Write the files that match even if others fail; then verify is skipped. Only for edits that do not depend on each other."},
                "verify": {"type": "string", "description": "Run after writing; `&&` steps run in order, each compressed, e.g. `cargo check --all-targets && cargo test`. Pass every check here; don't rerun them."},
                "verifyTimeoutSec": {"type": "integer"},
                "maxVerifyChars": {"type": "integer", "description": "300-7500."}
            }),
        ),
        tool(
            "check",
            &check_description(cfg!(windows)),
            &["commands"],
            json!({
                "commands": {"type": "array", "minItems": 1, "maxItems": 12, "items": {
                    "type": "object", "required": ["command"], "properties": {
                        "name": {"type": "string"},
                        "command": {"type": "string"},
                        "cwd": {"type": "string"},
                        "timeoutSec": {"type": "integer"}
                    }
                }},
                "concurrency": {"type": "integer", "description": "1-8."},
                "timeoutSec": {"type": "integer"},
                "outputMode": {"type": "string", "enum": ["compact", "full"], "description": "full: show passing output too."},
                "maxChars": max_chars
            }),
        ),
    ])
}

#[cfg(test)]
mod tests {
    #[test]
    fn check_names_the_shell_on_windows_only() {
        assert!(super::check_description(true).contains("cmd.exe") && super::check_description(true).contains("not PowerShell"));
        assert!(!super::check_description(false).contains("cmd.exe"));
        let listed = super::tools().to_string();
        assert_eq!(listed.contains("cmd.exe"), cfg!(windows));
    }

    #[test]
    fn rules_forbid_solo_progress_turns_and_stay_small() {
        // The host re-sends the rules on every turn.
        let rules = include_str!("../../plugin/rules/AGENTS.md");
        assert!(rules.contains("Never spend a turn on `update_steps` alone"));
        assert!(rules.contains("Send a `check` or `search` in the same turn as the `read_file` calls") && rules.contains("`symbol`"));
        // The independence note for `bestEffort` lives in the tool schema: in the rules row it cost 5 turns per hard run.
        assert!(super::tools().to_string().contains("Only for edits that do not depend on each other"));
        assert!(rules.len() <= 2900, "{} bytes", rules.len());
    }
}
