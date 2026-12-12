<div align="center">

# agyfast-rs

**Cut Google Antigravity token usage, agent turns and wait time — one Rust binary, no runtime**

[![License: MIT](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square&labelColor=0F172A)](LICENSE)
[![Built with Rust](https://img.shields.io/badge/built%20with-Rust-F97316?style=flat-square&logo=rust&logoColor=white&labelColor=0F172A)](Cargo.toml)
[![Runtime: none](https://img.shields.io/badge/runtime-none%20(single%20binary)-38BDF8?style=flat-square&labelColor=0F172A)](#install)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-64748B?style=flat-square&labelColor=0F172A)](#install)
[![MCP](https://img.shields.io/badge/MCP-stdio%20server-A78BFA?style=flat-square&labelColor=0F172A)](#the-4-mcp-tools)

[Install](#install) · [Results](#measured-results) · [vs agy-fast](#agyfast-rs-vs-agy-fast) · [Tools](#the-4-mcp-tools) · [Swarm](#solo-or-swarm) · [FAQ](#faq) · [Benchmarks](docs/BENCHMARKS.md)

</div>

`agyfast-rs` is a local [MCP](https://modelcontextprotocol.io/) plugin for **Google Antigravity** (built
and tested with the `agy` CLI). It batches code search, reads, multi-file edits and build/test
checks into single tool calls and compresses what they return, so the agent needs fewer LLM turns
and re-reads less context. Fewer turns means lower **token usage and quota consumption**, and less
waiting. The same binary is a plain CLI, so `/swarm` workers get the same tools.

| LLM turns | Tool calls | Billable tokens (weighted) | Wall time |
| :---: | :---: | :---: | :---: |
| **−36%**<br><sub>25 → 16</sub> | **−43%**<br><sub>51 → 29</sub> | **−24%**<br><sub>273k → 207k</sub> | **−21%**<br><sub>184 s → 146 s</sub> |

<sub>Same task, same model (Gemini 4 Hydrogen Low), same score, plain Antigravity against Antigravity with `agyfast-rs`. One run each; method and all results in [docs/BENCHMARKS.md](docs/BENCHMARKS.md).</sub>

<p align="center">
  <img src="assets/demo.svg" alt="The same coding task in Antigravity without and with agyfast-rs: 25 turns and 184 seconds become 16 turns and 146 seconds, with 24% fewer tokens" width="100%" />
</p>

## Install

**Fast install: prebuilt binary, no Rust needed.** Paste one block; it downloads the latest
[release](https://github.com/4funsl/agyfast-rs/releases/latest) for your system and installs it.

**macOS (Apple Silicon and Intel) / Linux x86-64**

```sh
t=$(uname -sm | sed 's/Darwin arm64/aarch64-apple-darwin/;s/Darwin x86_64/x86_64-apple-darwin/;s/Linux x86_64/x86_64-unknown-linux-gnu/')
v=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/4funsl/agyfast-rs/releases/latest); v=${v##*/}
curl -fsSL "https://github.com/4funsl/agyfast-rs/releases/download/$v/agyfast-rs-$v-$t.tar.gz" | tar -xz && "./agyfast-rs-$v-$t/install.sh"
```

**Windows x86-64 (PowerShell)**

```powershell
$v = (irm https://api.github.com/repos/4funsl/agyfast-rs/releases/latest).tag_name
$n = "agyfast-rs-$v-x86_64-pc-windows-msvc"
iwr "https://github.com/4funsl/agyfast-rs/releases/download/$v/$n.zip" -OutFile "$n.zip"
Expand-Archive "$n.zip" .; powershell -NoProfile -ExecutionPolicy Bypass -File ".\$n\install.ps1"
```

You can also download an archive by hand from
[Releases](https://github.com/4funsl/agyfast-rs/releases), check it against `SHA256SUMS`, unpack it
and run `./install.sh` (or `powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1`) inside. On macOS an archive downloaded with a browser
is quarantined: run `xattr -dr com.apple.quarantine .` in the unpacked folder first.

**From source.** Requires a recent stable [Rust](https://rustup.rs) toolchain.

**macOS / Linux**

```sh
git clone https://github.com/4funsl/agyfast-rs && cd agyfast-rs
./install.sh
```

**Windows (PowerShell)**

```powershell
git clone https://github.com/4funsl/agyfast-rs; cd agyfast-rs
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
```

Either way the installer puts the plugin in `~/.gemini/config/plugins/agyfast-rs`
and copies the CLI to `~/.local/bin`. Start a new Antigravity session and confirm with
`agy plugin list`.

> [!NOTE]
> **Windows:** plain Windows commands run via `cmd.exe` (keeping `\` paths and Windows crash codes intact);
> commands using POSIX syntax or utilities use `sh` from `PATH` or [Git for Windows](https://gitforwindows.org)
> (`%ProgramFiles%\Git`). `.\build.ps1 -Check` builds and runs the tests without installing.

## Why Antigravity sessions get slow and expensive

Every LLM turn re-reads the whole conversation, and everything a tool printed stays in that
conversation until the session ends. Three habits make this costly:

| Habit | What it costs | What `agyfast-rs` does |
| :--- | :--- | :--- |
| One small action per turn (a grep, then a read, then another read) | Each turn re-sends the context: about 7k weighted tokens per turn in our runs, before the turn does anything | Up to 20 searches, 40 outlines or 50 file edits in **one** call |
| Reading whole files to find one function | File reads were 70–79% of everything tools returned | A search hit can return its **whole enclosing definition**; `file#Name` reads a definition by name |
| Raw compiler and test output | Thousands of lines kept in context for the rest of the session | Build, test and lint output is reduced to **failures and a summary** |

Every result is capped at 8,800 bytes and shared fairly between the items of a batch, so nothing
spills to disk and no single result crowds out the rest.

## The 4 MCP tools

| Tool | One call does | Notable |
| :--- | :--- | :--- |
| **`search`** | 1–20 text, regex, symbol, glob, fuzzy-path or read-only `git` queries, concurrently | Source files before docs; a query with 3 or fewer hits returns each hit with its enclosing function or type (`definition: true` asks for it, `false` turns it off); `symbol` lists a name's definitions, imports, uses and tests; text and regex skip lockfiles, `*.min.*` and `*.map` unless the glob or a file path names them |
| **`outline`** | Symbols and line ranges for up to 40 files; files of at most 60 lines come back whole | Rust, TypeScript/JavaScript, Python, Go, JSON/TOML/YAML, Markdown by grammar; SQL, proto, GraphQL, Terraform, Dockerfile, Makefile, CSS and shell by line scanner; `file#Name` returns that definition's source; an over-budget batch says how many files were cut |
| **`edit`** | Exact-match edits or new files across up to 50 files, then an optional `verify` command | Atomic and file-locked; a target that matches more than once is rejected, never applied to every match |
| **`check`** | 1–12 build, test or lint commands concurrently, at most 150 s per call | Output compressed to errors and a summary; long failures keep the lines around each error and up to three source snippets; a passing line is marked when 0 tests ran, tests were skipped or warnings were printed; a command that could not start is `NOT RUN`; `&&` chains run in order; `CI=1` is set when unset (`CI= cmd` clears it) |

In Antigravity they appear as `mcp_agyfast-rs_code_search` and so on. Releases up to 0.1.3 published them as
`batch_search`, `quick_outline`, `apply_edits` and `run_checks`; those names still work.

A `SessionStart` hook also gives the agent a short snapshot of the workspace (git state, layout),
so it does not spend its first turns on `ls` and `git status`.

The same hook tells you when a newer release exists: once a day it asks GitHub in the background
(`curl`, nothing but the request for the latest release page is sent) and the next session shows one
line. It never downloads or installs anything. Set `AGYFAST_NO_UPDATE_CHECK=1` to switch it off.

From a shell or a swarm worker the same tools are `agyfast-rs cli search | outline | slices | edit |
check` — see `agyfast-rs cli --help`.

## Measured results

Headless Antigravity runs on two benchmark tasks from this repository, scored automatically. Costs
are compared only between runs that reached the same score. "Cost" is weighted tokens:
`output × 5 + input + cached input × 0.1`.

**Solo agent, hard task** (finish a half-done migration and add a feature across four tools):

| | No plugin | agy-fast 0.3.1 | **agyfast-rs** |
| :--- | ---: | ---: | ---: |
| Score | 14/15 | 14/15 | **14/15** |
| Wall time | 184 s | 151 s | **146 s** |
| LLM turns | 25 | 20 | **16** |
| Tool calls | 51 | 28 | **29** |
| Cost | 273,176 | 238,088 | **206,669** |
| vs no plugin | — | −13% | **−24%** |

On Gemini 4 Hydrogen Medium the same task gave −15% cost and 5 fewer turns against no plugin.
Repeated on 0.1.4 with two runs: 19 turns against 26 and 141 s against 179 s both times, and −9%
and −17% cost against a fresh no-plugin run ([details](docs/BENCHMARKS.md#repeat-of-the-hard-task-on-agyfast-rs-014)).

### agyfast-rs vs agy-fast

[agy-fast](https://github.com/INK-Q/agy-fast) is a TypeScript plugin for Antigravity with a similar
tool set. Its own README reports −33.7% LLM turns and −31.5% estimated quota per logical action
across its authors' real sessions. Those are its numbers, measured its way; they are not directly
comparable with a same-task test. In ours, on the identical task and model:

<p align="center">
  <img src="assets/compare.svg" alt="Plain Antigravity, agy-fast and agyfast-rs on the same task: weighted tokens 273k, 238k, 207k; LLM turns 25, 20, 16; wall time 184, 151, 146 seconds; tokens added per session none, about 4,800, about 2,700" width="100%" />
</p>

| | agy-fast 0.3.1 | **agyfast-rs** |
| :--- | ---: | ---: |
| Runtime needed | Node.js ≥ 20 | **none** (one native binary) |
| Cost vs plain Antigravity | −13% | **−24%** |
| LLM turns | 20 | **16** |
| Tokens added to every session (rules + schemas) | about 4,800 | **about 2,700** |
| Build/test output compressed in that run | no (agent used the plain shell) | **yes** |
| Read a whole definition from a search hit | not documented | **yes** |
| Same tools available to `/swarm` workers | via `node … --cli` | **via the same binary** |

Both plugins beat plain Antigravity. `agyfast-rs` came out 13% cheaper than agy-fast in this run, with
4 fewer turns. That is one run of each, and the gap is about the size of run-to-run variation; the
structural rows (no runtime, less fixed context) do not depend on a run.

### Solo or swarm

**Long task** (three independent importers to diagnose and repair), Hydrogen Low:

| | Solo, agyfast-rs | **3-worker swarm, agyfast-rs** | 3-worker swarm, no plugin |
| :--- | ---: | ---: | ---: |
| Score | 36/36 | **36/36** | 36/36 |
| Wall time | 259 s | **212 s** | 280 s |
| Cost | 417,220 | 568,987 | 626,135 |

- **Independent parts:** a swarm with `agyfast-rs` finished 18% sooner than one agent, for 36% more
  tokens. Without the plugin the swarm was *slower* than a single agent.
- **Parts that share one contract:** a swarm cost about twice a single agent and was no faster.
  Use one agent for that kind of change.

Antigravity does not pass plugins to swarm workers. `agyfast-rs cli worker-brief` prints a short
brief for the coordinator to paste into worker prompts; the plugin's rules tell it to.

### Why the gain should grow on long sessions

These benchmarks take three to five minutes. The saving in them comes from fewer turns and less
re-read context (549k cached tokens against 825k), and both scale with session length: a turn
avoided when the context is 150k tokens saves far more than one avoided at 30k, and a tool result
kept small stays small for every later turn. So we expect a larger advantage on real, long
sessions than in these short tests. This is an expectation from how the cost is built, not yet a
measurement.

### How far to trust these numbers

- One run per configuration; repeating an identical run moved cost by about 11%.
- Two tasks, both on this project's own Rust code.
- One model family (Gemini 4 Hydrogen, Low and Medium).

The full method, every table, and the experiments that did **not** help are in
[docs/BENCHMARKS.md](docs/BENCHMARKS.md).

## FAQ

### How do I reduce Antigravity token usage?
Token usage in an agent session is driven by the number of LLM turns and by how much tool output
accumulates in context. Batch actions into fewer turns, read definitions instead of whole files,
and keep build output short. `agyfast-rs` does these three things through four MCP tools; in our tests
that cut weighted tokens by 15–24% at the same result. Using a lower effort level helped
separately: Hydrogen Low reached the same score as Medium for 25–30% less.

### Why is my Antigravity agent slow?
Mostly round trips. Each turn has a fixed latency before any work happens, and agents often spend
turns on single greps, single reads and re-running tests. Fewer, larger tool calls remove those
round trips: the same task took 16 turns with `agyfast-rs` against 25 without.

### Does it replace Antigravity's built-in tools?
No. Built-in `read_file` and `edit_file` stay available and the agent still uses them. The plugin
adds batched alternatives and routing rules that tell the agent when each is cheaper.

### Does it work with `/swarm` and subagents?
Yes, through the CLI. Workers do not receive MCP plugins, so the coordinator pastes the output of
`agyfast-rs cli worker-brief` into their prompts. See [Solo or swarm](#solo-or-swarm) for when a swarm
is worth its extra tokens.

### Does it work with Claude Code?
Optional hooks and rules are in [`claude/`](claude/README.md). In our tests Claude Sonnet already
worked in few, large steps and the hooks changed nothing measurable, so we do not claim a benefit
there.

### Does it send my code anywhere?
No. It is a local stdio process that makes no network calls of its own and has no telemetry. `git` queries through
`search` are restricted to a read-only allowlist. Repository hooks and submodule filter drivers never run, partial
clones are not fetched from (git 2.44 or newer), and the options that would inspect submodule worktrees
(`describe --dirty`, `describe --broken`, `--ignore-submodules`, `--submodule=diff`) are refused; use
`status --short`.

### Which languages does it understand?
Search, edits and checks are language-agnostic. Outlines and read-by-name use tree-sitter grammars
for Rust, TypeScript/JavaScript, Python, Go, JSON, TOML, YAML and Markdown headings, and line scanners for SQL, proto, GraphQL,
Terraform/HCL, Dockerfiles, Makefiles, CSS/SCSS/Less and shell scripts; cargo, common
test runners and linters have dedicated output compressors.

### How do I uninstall it?
`agy plugin disable agyfast-rs`, then delete `~/.gemini/config/plugins/agyfast-rs` and
`~/.local/bin/agyfast-rs`.

## Development

```sh
cargo test                  # unit and integration tests
cargo clippy --all-targets  # must be clean
cargo run -- cli --help     # CLI syntax
python3 assets/make-demo.py && python3 assets/make-compare.py  # regenerate the README graphics
```

`src/mcp/` is the stdio JSON-RPC server and tool schemas, `src/cli.rs` the CLI, `src/core/` the
byte budget, file locks and working-directory guard, `src/tools/` one file per tool, `queries/`
the tree-sitter outline queries, `plugin/` the Antigravity bundle, `claude/` the Claude Code hooks
and rules.

## License

MIT — see [LICENSE](LICENSE).

<sub>Keywords: Google Antigravity plugin, Antigravity CLI (`agy`), reduce Antigravity token usage,
Antigravity quota, Gemini agent latency, MCP server in Rust, batch code search, tree-sitter
outline, multi-file atomic edits, compressed cargo test output, Antigravity swarm workers.</sub>
