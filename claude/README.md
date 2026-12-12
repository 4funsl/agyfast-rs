# agyfast-rs for Claude Code

1. Put `agyfast-rs` on PATH (`install.sh` copies it to `~/.local/bin`).
2. Merge the `hooks` from `settings.json` here into `~/.claude/settings.json` (all projects) or `<project>/.claude/settings.json` (one project). `SessionStart` adds the workspace snapshot; `PreToolUse` on `Bash` rewrites build/test/lint commands, e.g. `cargo test` becomes `cargo test 2>&1 | /home/me/.local/bin/agyfast-rs cli filter 'cargo test' && [ "${PIPESTATUS[0]:-${pipestatus[1]}}" = 0 ]`: the filter prints the compressed result, and the last part keeps the step's own exit status, so a failed step still stops an `&&` chain. This needs bash or zsh.
3. Add `CLAUDE.md` here to `~/.claude/CLAUDE.md` or the project's `CLAUDE.md`.
4. Allow the filter once, with the path the hook prints (check it with `echo '{"tool_name":"Bash","tool_input":{"command":"cargo test"}}' | agyfast-rs hook pre-bash`):
   `"permissions": { "allow": ["Bash(/home/me/.local/bin/agyfast-rs cli filter:*)"] }`
   The path is written unquoted when it has only `[A-Za-z0-9/._+-]`; a path with other characters is single-quoted, and the rule must then start with the same quoted text.

The hook only rewrites; it never returns `permissionDecision`. Claude Code checks permissions against the rewritten command, and the original command stays at the head of the pipeline, so your existing rules (`Bash(cargo test:*)`) still decide whether it runs. The filter only reads stdin and runs nothing, so allowing it grants nothing new. Commands with pipes, other redirections, `;`, subshells, `run_in_background`, `cargo run`, `--nocapture` or explicit output formats are left untouched.

## Windows

`install.ps1` copies the binary to `%USERPROFILE%\.local\bin\agyfast-rs.exe` but does not change `PATH`, and a Claude Code that is already running does not see a later `PATH` change. Name the executable by its full path in both hook commands instead of relying on `PATH` (forward slashes work in every shell Claude Code uses):

```json
{ "type": "command", "command": "C:/Users/me/.local/bin/agyfast-rs.exe hook session-start", "timeout": 5 }
{ "type": "command", "command": "C:/Users/me/.local/bin/agyfast-rs.exe hook pre-bash", "timeout": 5 }
```

Quote the path if it has spaces. If you add the folder to `PATH` instead, restart Claude Code (and the terminal or editor that starts it) afterwards. The Bash rewrite runs in Git Bash, which Claude Code needs on Windows anyway.
