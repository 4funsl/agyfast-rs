//! quick_outline: one tree-sitter query engine for every language, plus a line
//! scanner for Markdown, unsupported extensions and parse/query failures.

use crate::core::{budget, cwd};
use crate::tools::slices::slice_text;
use rayon::prelude::*;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SIG: usize = 160;
const SMALL_LINES: usize = 60;
const SMALL_BYTES: usize = 3000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    cwd: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    max_chars: Option<usize>,
}

pub fn run(args: Value) -> Result<String, String> {
    let args: Args = serde_json::from_value(args).map_err(|e| format!("Error: invalid arguments: {e}"))?;
    if args.paths.is_empty() || args.paths.len() > 40 {
        return Err(format!("Error: `paths` needs 1..40 entries, got {}", args.paths.len()));
    }
    let dir = cwd::resolve(args.cwd.as_deref())?;
    // `FILE#NAME[,NAME]` reads definitions (no names: outline); one section per file.
    let mut jobs: Vec<(String, Vec<String>)> = Vec::new();
    for p in &args.paths {
        match p.rsplit_once('#').filter(|_| !dir.join(p).exists()) {
            Some((file, names)) => {
                let names = names.split(',').map(str::trim).filter(|n| !n.is_empty()).map(String::from);
                match jobs.iter_mut().find(|j| j.0 == file && !j.1.is_empty()) {
                    Some(j) => j.1.extend(names),
                    None => jobs.push((file.to_string(), names.collect())),
                }
            }
            None => jobs.push((p.clone(), Vec::new())),
        }
    }
    // (section, outline to fall back to when the section is a small file's whole text, section is an outline once that is None)
    let mut parts: Vec<(String, Option<String>, bool)> = jobs
        .par_iter()
        .map(|(p, names)| if names.is_empty() { let (s, o) = small_or_outline(&dir.join(p), p); (s, o, true) } else { (definitions(&dir.join(p), p, names), None, false) })
        .collect();
    let max = budget::limit(args.max_chars, 1000);
    // Whole files are only useful unfolded: while the batch is over budget, the largest goes back to its outline.
    while parts.iter().map(|p| p.0.len() + 2).sum::<usize>() > max
        && let Some(big) = parts.iter_mut().filter(|p| p.1.is_some()).max_by_key(|p| p.0.len())
    {
        big.0 = big.1.take().unwrap_or_default();
    }
    let n = parts.len();
    if parts.iter().map(|p| p.0.len() + 2).sum::<usize>() <= max {
        return Ok(budget::join_fair(&parts.into_iter().map(|p| p.0).collect::<Vec<_>>(), max));
    }
    let footer = |cut: usize| format!("[truncated: {cut}/{n} files omitted symbols; request fewer files or use file#Name]");
    let reserve = if n > 1 { footer(n).len() + 2 } else { 0 };
    let lens: Vec<usize> = parts.iter().map(|p| p.0.len()).collect();
    let mut cut = 0;
    let mut texts = budget::fair_by(&lens, max.saturating_sub(2 * (n - 1) + reserve), |i, share| match &parts[i] {
        (s, None, true) => {
            let (t, c) = pack(s, share);
            cut += c as usize;
            t
        }
        (s, ..) => budget::fold(s, share),
    });
    if n > 1 && cut > 0 {
        texts.push(footer(cut));
    }
    Ok(budget::join_fair(&texts, max))
}

/// An outline section cut to `max` bytes at whole symbol lines, top-level symbols first, printed in source
/// order and followed by a line naming what was left out; `true` when anything was.
fn pack(section: &str, max: usize) -> (String, bool) {
    if section.len() <= max {
        return (section.to_string(), false);
    }
    let mut lines = section.lines();
    let head = lines.next().unwrap_or("");
    let rows: Vec<_> = lines
        .map(|l| {
            let t = l.trim_start();
            let range = t.strip_prefix('L').and_then(|s| s.split(' ').next()).and_then(|s| {
                let (a, b) = s.split_once('-').unwrap_or((s, s));
                Some((a.parse().ok()?, b.parse().ok()?))
            });
            ((l.len() - t.len()) / 2, range, l)
        })
        .collect();
    let note = |n: usize, a: usize, b: usize| format!("... (+{n} more symbols in L{a}-L{b})");
    let last = rows.iter().filter_map(|r| r.1).map(|r| r.1).max().unwrap_or(0);
    let mut used = head.len() + 1 + note(rows.len(), last, last).len();
    if used > max {
        return (budget::fold(section, max), true);
    }
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|&i| rows[i].0);
    let mut keep = vec![false; rows.len()];
    for i in order {
        if used + rows[i].2.len() + 1 > max {
            break;
        }
        used += rows[i].2.len() + 1;
        keep[i] = true;
    }
    let mut out = head.to_string();
    let (mut left, mut a, mut b) = (0, usize::MAX, 0);
    for (r, k) in rows.iter().zip(&keep) {
        if *k {
            out.push('\n');
            out.push_str(r.2);
        } else {
            left += 1;
            if let Some((s, e)) = r.1 {
                (a, b) = (a.min(s), b.max(e));
            }
        }
    }
    out.push('\n');
    out.push_str(&note(left, a.min(b), b));
    (out, true)
}

/// A file of at most `SMALL_LINES` lines and `SMALL_BYTES` bytes as its numbered text (reading it is
/// cheaper than outlining it and reading it next), with its outline as the fallback; else the outline.
fn small_or_outline(path: &Path, shown: &str) -> (String, Option<String>) {
    match read_text(path) {
        Ok(src) if !src.trim().is_empty() && src.len() <= SMALL_BYTES && src.lines().count() <= SMALL_LINES => {
            let n = src.lines().count() as i64;
            (slice_text(shown, &src, &[Ok((1, n))]), Some(outline_text(path, shown, &src)))
        }
        Ok(src) => (outline_text(path, shown, &src), None),
        Err(_) => (outline_file(path, shown), None),
    }
}

/// File text for outlining or slicing; `Err` is a one-line reason to show inline.
pub fn read_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_BYTES {
        return Err(format!("skipped: {:.1} MB is over the 2 MB limit", meta.len() as f64 / 1048576.0));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err("skipped: binary file".into());
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

/// One `## path (N lines)` section; `shown` is the path as the caller wrote it.
pub fn outline_file(path: &Path, shown: &str) -> String {
    let src = match read_text(path) {
        Ok(s) => s,
        Err(e) if e.starts_with("skipped") => return format!("## {shown} ({e})"),
        Err(e) => return format!("## {shown}\nERROR: {e}"),
    };
    outline_text(path, shown, &src)
}

fn outline_text(path: &Path, shown: &str, src: &str) -> String {
    let rows = outline_source(path, src);
    let body = if rows.is_empty() { "(no symbols detected)".to_string() } else { rows.join("\n") };
    format!("## {shown} ({} lines)\n{body}", src.lines().count())
}

/// Numbered source of every definition named in `names` (`Outer::inner` or `Outer.inner` for nesting),
/// each extended up over its attribute/doc/decorator lines; otherwise a one-line reason plus the outline.
fn definitions(path: &Path, shown: &str, names: &[String]) -> String {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let Ok(src) = read_text(path) else { return outline_file(path, shown) };
    let lines: Vec<&str> = src.lines().collect();
    // Named symbols a missed name is compared with: (name, first line, last line).
    let known: Vec<(String, usize, usize)>;
    // Per name, the (first, last) lines of every definition it matches.
    let hits: Vec<Vec<(usize, usize)>> = if let Some((lang, query)) = spec(&ext) {
        let Some(entries) = tree_entries(lang, query, &src) else {
            return format!("Could not parse {shown}; outline follows:\n{}", outline_text(path, shown, &src));
        };
        known = entries.iter().filter(|e| e.collapse.is_none() && !e.name.is_empty()).map(|e| (e.name.clone(), e.lines.0, e.lines.1)).collect();
        names.iter().map(|name| tree_find(&entries, name)).collect()
    } else if let Some(scan) = scanner(path) {
        let syms = scan(&lines);
        known = syms.iter().filter(|s| !s.name.is_empty()).map(|s| (s.name.clone(), s.start, s.end)).collect();
        names
            .iter()
            .map(|name| {
                // A qualified request (`sales.orders`) must match in full; a bare one also matches the last part.
                let hit = |s: &&Sym| s.name == *name || (!name.contains(['.', ':']) && s.name.rsplit('.').next() == Some(name.as_str())) || s.name.split_whitespace().any(|w| w == name);
                let found: Vec<&Sym> = syms.iter().filter(hit).collect();
                // `ALTER TABLE t` is returned only when no statement defines `t`.
                let defined = found.iter().any(|s| !s.label.starts_with("alter "));
                found.into_iter().filter(|s| !defined || !s.label.starts_with("alter ")).map(|s| (s.start, s.end)).collect()
            })
            .collect()
    } else {
        return format!("No grammar for `.{ext}` files, so names can't be looked up; outline follows:\n{}", outline_text(path, shown, &src));
    };
    let mut ranges = Vec::new();
    let mut missing = Vec::new();
    for (name, found) in names.iter().zip(hits) {
        if found.is_empty() {
            missing.push(name.as_str());
        }
        for (first, end) in found {
            let mut s = first;
            // `/*` and `*` climb over block doc comments (` * text`, ` */`).
            while s > 1 && ["#", "//", "@", "/*", "*"].iter().any(|p| lines[s - 2].trim_start().starts_with(p)) {
                s -= 1;
            }
            // A run that starts at `*` never reached its `/*`: those lines are not a comment.
            while s < first && lines[s - 1].trim_start().starts_with('*') {
                s += 1;
            }
            ranges.push(Ok((s as i64, end as i64)));
        }
    }
    // A missed name costs a line of close names, not the whole outline; with nothing to offer, the outline.
    let note = || match closest(&known, &missing, shown) {
        Some(t) => t,
        None => format!("No definition named {} in {shown}; outline follows:\n{}", missing.iter().map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", "), outline_text(path, shown, &src)),
    };
    match (ranges.is_empty(), missing.is_empty()) {
        (true, _) => note(),
        (false, true) => slice_text(shown, &src, &ranges),
        (false, false) => format!("{}\n{}", slice_text(shown, &src, &ranges), note()),
    }
}

/// One "not found" line per missed name with up to 8 of the closest `known` symbols (same name in
/// another case, then a substring either way, then edit distance), and how to get the full outline.
fn closest(known: &[(String, usize, usize)], missing: &[&str], shown: &str) -> Option<String> {
    if known.is_empty() {
        return None;
    }
    let mut out: Vec<String> = missing
        .iter()
        .map(|name| {
            // `Outer::inner` and `schema.table`: the last part is what was misspelled.
            let q = name.rsplit(['.', ':']).next().unwrap_or(name).to_lowercase();
            let mut ranked: Vec<(u8, usize, &(String, usize, usize))> = known
                .iter()
                .map(|k| {
                    let n = k.0.to_lowercase();
                    (if n == q { 0 } else if n.contains(&q) || q.contains(&n) { 1 } else { 2 }, levenshtein(&n, &q), k)
                })
                .collect();
            ranked.sort_by_key(|(tier, dist, k)| (*tier, *dist, k.1));
            ranked.dedup_by_key(|(_, _, k)| *k);
            let list: Vec<String> = ranked.iter().take(8).map(|(_, _, k)| format!("{} {}", k.0, span(k.1, k.2))).collect();
            format!("No definition named `{name}` in {shown}; closest: {}", list.join(", "))
        })
        .collect();
    out.push(format!("(`outline` of {shown} without `#Name` gives the full outline)"));
    Some(out.join("\n"))
}

/// Edit distance between two strings, by chars.
fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diag = std::mem::replace(&mut row[0], i + 1);
        for (j, cb) in b.iter().enumerate() {
            let up = row[j + 1];
            row[j + 1] = (diag + usize::from(ca != *cb)).min(up + 1).min(row[j] + 1);
            diag = up;
        }
    }
    row[b.len()]
}

/// Line ranges of the definitions `name` (`Outer::inner` or `Outer.inner` for nesting) matches.
fn tree_find(entries: &[Entry], name: &str) -> Vec<(usize, usize)> {
    let segs: Vec<&str> = name.split("::").flat_map(|s| s.split('.')).collect();
    let (last, outer) = segs.split_last().unwrap_or((&"", &[]));
    let mut found = Vec::new();
    for (i, e) in entries.iter().enumerate().filter(|(_, e)| e.name == *last && e.collapse != Some(false)) {
        // Enclosing items, innermost first; `outer` must appear among them in order.
        let mut anc: Vec<&Entry> = entries.iter().enumerate().filter(|&(j, a)| j != i && a.collapse.is_none() && a.start <= e.start && a.end >= e.end).map(|(_, a)| a).collect();
        anc.sort_by_key(|a| (std::cmp::Reverse(a.start), a.end));
        let mut want = outer.iter().rev().peekable();
        for a in anc {
            if want.peek().is_some_and(|w| **w == a.name) {
                want.next();
            }
        }
        if want.peek().is_none() {
            found.push(e.lines);
        }
    }
    found
}

fn outline_source(path: &Path, src: &str) -> Vec<String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if let Some((lang, query)) = spec(&ext)
        && let Some(rows) = tree_outline(lang, query, src)
    {
        return rows;
    }
    if matches!(ext.as_str(), "md" | "markdown" | "mdx") {
        return markdown_outline(src);
    }
    match scanner(path) {
        Some(scan) => scan(&src.lines().collect::<Vec<_>>()).iter().map(|s| format!("{}{} {}", "  ".repeat(s.depth), span(s.start, s.end), s.label)).collect(),
        None => scan_outline(src),
    }
}

/// The `LangSpec` table: grammar plus compiled query, cached per language.
fn spec(ext: &str) -> Option<&'static (tree_sitter::Language, tree_sitter::Query)> {
    #[allow(unused_macros)]
    macro_rules! cache {
        ($lang:expr, $query:expr) => {{
            static CELL: std::sync::OnceLock<Option<(tree_sitter::Language, tree_sitter::Query)>> = std::sync::OnceLock::new();
            CELL.get_or_init(|| {
                let lang: tree_sitter::Language = $lang.into();
                let query = tree_sitter::Query::new(&lang, $query).ok()?;
                Some((lang, query))
            }).as_ref()
        }};
    }
    match ext {
        #[cfg(feature = "lang-rust")]
        "rs" => cache!(tree_sitter_rust::LANGUAGE, include_str!("../../queries/rust.scm")),
        #[cfg(feature = "lang-ts")]
        "ts" | "mts" | "cts" => cache!(tree_sitter_typescript::LANGUAGE_TYPESCRIPT, include_str!("../../queries/typescript.scm")),
        #[cfg(feature = "lang-ts")]
        "tsx" => cache!(tree_sitter_typescript::LANGUAGE_TSX, include_str!("../../queries/typescript.scm")),
        #[cfg(feature = "lang-ts")]
        "js" | "jsx" | "mjs" | "cjs" => cache!(tree_sitter_javascript::LANGUAGE, include_str!("../../queries/javascript.scm")),
        #[cfg(feature = "lang-python")]
        "py" | "pyi" => cache!(tree_sitter_python::LANGUAGE, include_str!("../../queries/python.scm")),
        #[cfg(feature = "lang-go")]
        "go" => cache!(tree_sitter_go::LANGUAGE, include_str!("../../queries/go.scm")),
        #[cfg(feature = "lang-config")]
        "json" | "jsonc" => cache!(tree_sitter_json::LANGUAGE, include_str!("../../queries/json.scm")),
        #[cfg(feature = "lang-config")]
        "toml" => cache!(tree_sitter_toml_ng::LANGUAGE, include_str!("../../queries/toml.scm")),
        #[cfg(feature = "lang-config")]
        "yaml" | "yml" => cache!(tree_sitter_yaml::LANGUAGE, include_str!("../../queries/yaml.scm")),
        _ => None,
    }
}

/// 1-based inclusive line range; a node ending at column 0 does not own that line.
fn lines_of(n: tree_sitter::Node) -> (usize, usize) {
    let (s, e) = (n.start_position(), n.end_position());
    let end = if e.column == 0 && e.row > s.row { e.row - 1 } else { e.row };
    (s.row + 1, end + 1)
}

pub fn span(s: usize, e: usize) -> String {
    if e > s { format!("L{s}-{e}") } else { format!("L{s}") }
}

/// Whitespace collapsed to single spaces, capped at `MAX_SIG` chars.
fn one_line(s: &str) -> String {
    let mut out = s.split_whitespace().collect::<Vec<_>>().join(" ").replace("( ", "(").replace(", )", ")").replace(" )", ")");
    if let Some((i, _)) = out.char_indices().nth(MAX_SIG) {
        out.truncate(i);
        out.push('…');
    }
    out
}

struct Entry {
    start: usize,
    end: usize,
    lines: (usize, usize),
    text: String,
    /// The item's `name`, `type` (impl blocks, generics stripped) or `key` field; empty for imports.
    name: String,
    /// None: an item. Some(false): an import. Some(true): a test module.
    collapse: Option<bool>,
}

fn tree_outline(lang: &tree_sitter::Language, query: &tree_sitter::Query, src: &str) -> Option<Vec<String>> {
    tree_entries(lang, query, src).map(render)
}

/// Definitions as (first line, last line, one-line signature), sorted by start,
/// for files a grammar or a line scanner supports; empty for other files or on any failure.
pub fn symbols(path: &Path) -> Vec<(usize, usize, String)> {
    let Ok(src) = read_text(path) else { return Vec::new() };
    symbols_in(path, &src)
}

pub(crate) fn symbols_in(path: &Path, src: &str) -> Vec<(usize, usize, String)> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let Some((lang, query)) = spec(&ext) else {
        return scanner(path).map(|scan| scan(&src.lines().collect::<Vec<_>>()).into_iter().map(|s| (s.start, s.end, s.label)).collect()).unwrap_or_default();
    };
    let entries = tree_entries(lang, query, src).unwrap_or_default();
    entries.into_iter().filter(|e| e.collapse.is_none()).map(|e| (e.lines.0, e.lines.1, e.text)).collect()
}

fn tree_entries(lang: &tree_sitter::Language, query: &tree_sitter::Query, src: &str) -> Option<Vec<Entry>> {
    use tree_sitter::StreamingIterator;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(lang).ok()?;
    let tree = parser.parse(src, None)?;
    let idx = |name| query.capture_index_for_name(name);
    let (item_i, body_i, coll_i) = (idx("item"), idx("body"), idx("collapse"));

    // Several patterns may hit the same item; any match that found a body wins.
    let mut items: HashMap<usize, (tree_sitter::Node, Option<usize>)> = HashMap::new();
    let mut entries = Vec::new();
    let mut cursor = tree_sitter::QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), src.as_bytes());
    while let Some(m) = matches.next() {
        let of = |i| m.captures().iter().filter(move |c| Some(c.index) == i).map(|c| c.node);
        let coll: Vec<_> = of(coll_i).collect();
        if let (Some(first), Some(last)) = (coll.iter().min_by_key(|n| n.start_byte()), coll.iter().max_by_key(|n| n.end_byte())) {
            let test = coll.iter().any(|n| n.kind() == "mod_item");
            entries.push(Entry {
                start: first.start_byte(),
                end: last.end_byte(),
                lines: (lines_of(*first).0, lines_of(*last).1),
                text: if test { src[first.start_byte()..last.end_byte()].to_string() } else { String::new() },
                name: coll.iter().find(|n| n.kind() == "mod_item").map(|n| name_of(*n, src, 2)).unwrap_or_default(),
                collapse: Some(test),
            });
        } else if let Some(item) = of(item_i).next() {
            let body = of(body_i).next().map(|b| b.start_byte());
            let slot = items.entry(item.id()).or_insert((item, None));
            slot.1 = slot.1.or(body);
        }
    }
    for (node, body) in items.into_values() {
        let text = &src[node.start_byte()..body.unwrap_or(node.end_byte())];
        let text = if body.is_some() { text } else { text.lines().next().unwrap_or("") };
        entries.push(Entry { start: node.start_byte(), end: node.end_byte(), lines: lines_of(node), text: one_line(text), name: name_of(node, src, 2), collapse: None });
    }
    entries.sort_by_key(|e| (e.start, std::cmp::Reverse(e.end), e.collapse.is_none()));
    Some(entries)
}

/// The definition's name from the syntax tree; wrappers (export, decorators, `const x = ...`) are
/// looked through up to `depth` levels.
fn name_of(n: tree_sitter::Node, src: &str, depth: usize) -> String {
    if let Some(c) = ["name", "type", "key"].iter().find_map(|f| n.child_by_field_name(f)) {
        let t = &src[c.byte_range()];
        let t = t.split('<').next().unwrap_or(t).trim_matches(|c: char| c == '"' || c == '\'' || c.is_whitespace());
        return t.rsplit("::").next().unwrap_or(t).to_string();
    }
    match ["declaration", "definition"].iter().find_map(|f| n.child_by_field_name(f)).or_else(|| n.named_child(0)) {
        Some(c) if depth > 0 => name_of(c, src, depth - 1),
        _ if n.named_child_count() == 0 && depth < 2 => src[n.byte_range()].to_string(),
        _ => String::new(),
    }
}

fn render(entries: Vec<Entry>) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    let mut parents: Vec<usize> = Vec::new();
    let mut hidden_until = 0;
    let mut run: Option<(usize, usize, usize)> = None; // open import run: (count, first, last line)
    let flush = |run: &mut Option<(usize, usize, usize)>, rows: &mut Vec<String>| {
        if let Some((n, s, e)) = run.take() {
            rows.push(format!("{} ({n} import{})", span(s, e), if n == 1 { "" } else { "s" }));
        }
    };
    for e in entries {
        if e.start < hidden_until {
            continue;
        }
        while parents.last().is_some_and(|&end| end <= e.start) {
            parents.pop();
        }
        let (s, l) = e.lines;
        match e.collapse {
            Some(_) if !parents.is_empty() => {}
            Some(false) => match &mut run {
                Some((n, _, last)) => (*n, *last) = (*n + 1, (*last).max(l)),
                None => run = Some((1, s, l)),
            },
            Some(true) => {
                flush(&mut run, &mut rows);
                hidden_until = e.end;
                let tests = e.text.lines().map(str::trim).filter(|t| t.starts_with("#[") && t.contains("test") && !t.contains("cfg(test")).count();
                let head = e.text.lines().map(str::trim).find(|t| t.contains("mod ")).unwrap_or("mod");
                rows.push(format!("{} #[cfg(test)] {} ({tests} test{})", span(s, l), head.trim_end_matches('{').trim(), if tests == 1 { "" } else { "s" }));
            }
            None => {
                flush(&mut run, &mut rows);
                rows.push(format!("{}{} {}", "  ".repeat(parents.len()), span(s, l), e.text));
                parents.push(e.end);
            }
        }
    }
    flush(&mut run, &mut rows);
    rows
}

/// Headings outside fenced code; each spans until the next heading of the same or higher level.
fn markdown_outline(src: &str) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    let mut heads = Vec::new();
    let mut fence: Option<&str> = None;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if let Some(f) = ["```", "~~~"].into_iter().find(|f| t.starts_with(f)) {
            fence = if fence == Some(f) { None } else { fence.or(Some(f)) };
            continue;
        }
        let level = t.bytes().take_while(|&b| b == b'#').count();
        if fence.is_none() && (1..=6).contains(&level) && t[level..].starts_with([' ', '\t']) {
            heads.push((i, level, one_line(t)));
        }
    }
    heads.iter().enumerate().map(|(k, (i, level, text))| {
        let end = heads[k + 1..].iter().find(|h| h.1 <= *level).map_or(lines.len(), |h| h.0);
        let end = (*i + 1..end).rev().find(|&j| !lines[j].trim().is_empty()).unwrap_or(*i);
        format!("{} {text}", span(i + 1, end + 1))
    }).collect()
}

/// A line-scanner symbol: 1-based inclusive lines, nesting depth, `kind name` label, name for `file#Name`.
struct Sym {
    start: usize,
    end: usize,
    depth: usize,
    label: String,
    name: String,
}

fn sym(start: usize, end: usize, depth: usize, kind: &str, name: &str) -> Sym {
    let label = one_line(&[kind, name].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" "));
    Sym { start, end, depth, label, name: name.to_string() }
}

type Scanner = fn(&[&str]) -> Vec<Sym>;

/// The line scanner for a file type without a grammar, chosen by file name or extension.
fn scanner(path: &Path) -> Option<Scanner> {
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if base == "dockerfile" || base.starts_with("dockerfile.") || base == "containerfile" || ext == "dockerfile" {
        return Some(docker_syms);
    }
    if base == "makefile" || base == "gnumakefile" || ext == "mk" {
        return Some(make_syms);
    }
    Some(match ext.as_str() {
        "sql" => sql_syms,
        "proto" => proto_syms,
        "graphql" | "gql" | "graphqls" => graphql_syms,
        "tf" | "tfvars" | "hcl" => hcl_syms,
        "css" | "scss" | "less" => css_syms,
        "sh" | "bash" | "zsh" => shell_syms,
        _ => return None,
    })
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `s` after the case-insensitive keyword `w` and the spaces behind it.
fn kw<'a>(s: &'a str, w: &str) -> Option<&'a str> {
    let s = s.trim_start();
    let rest = s.get(w.len()..)?;
    (s[..w.len()].eq_ignore_ascii_case(w) && !rest.starts_with(|c: char| is_ident(c) || c == '$')).then(|| rest.trim_start())
}

/// The leading run of characters accepted by `ok`.
fn word(s: &str, ok: impl Fn(char) -> bool) -> &str {
    &s[..s.find(|c: char| !ok(c)).unwrap_or(s.len())]
}

/// Statements split at `;` outside comments, quotes and `$tag$` bodies; `CREATE …` and `ALTER TABLE` are symbols.
fn sql_syms(lines: &[&str]) -> Vec<Sym> {
    let mut out = Vec::new();
    let (mut head, mut start, mut last) = (String::new(), None, 0);
    let (mut block, mut quote, mut dollar, mut parens) = (false, None, None::<Vec<char>>, 0usize);
    let mut finish = |head: &mut String, start: Option<usize>, end: usize| {
        if let (Some(s), Some((kind, name))) = (start, sql_head(head)) {
            out.push(sym(s + 1, end + 1, 0, &kind, &name));
        }
        head.clear();
    };
    for (i, line) in lines.iter().enumerate() {
        // psql meta-commands (`\connect`) need no `;`.
        if start.is_none() && !block && quote.is_none() && dollar.is_none() && line.trim_start().starts_with('\\') {
            continue;
        }
        let cs: Vec<char> = line.chars().collect();
        let mut k = 0;
        while k < cs.len() {
            let (c, n) = (cs[k], cs.get(k + 1).copied());
            if head.len() < 512 && (quote.is_some() || (!block && dollar.is_none())) {
                head.push(if c.is_whitespace() { ' ' } else { c });
            }
            k += 1;
            if block {
                if c == '*' && n == Some('/') {
                    (block, k) = (false, k + 1);
                }
            } else if let Some(tag) = &dollar {
                if cs[k - 1..].starts_with(tag) {
                    (k, dollar, last) = (k - 1 + tag.len(), None, i);
                }
            } else if let Some(q) = quote {
                if c == q && n == Some(q) {
                    k += 1;
                } else if c == q {
                    (quote, last) = (None, i);
                }
            } else if c == '-' && n == Some('-') {
                head.pop();
                break;
            } else if c == '/' && n == Some('*') {
                head.pop();
                (block, k) = (true, k + 1);
            } else if !c.is_whitespace() {
                start = start.or(Some(i));
                last = i;
                let tag = (c == '$' && (k == 1 || !is_ident(cs[k - 2])))
                    .then(|| cs[k..].iter().take_while(|c| is_ident(**c)).count())
                    .filter(|&len| !cs.get(k).is_some_and(char::is_ascii_digit) && cs.get(k + len) == Some(&'$'));
                if let Some(len) = tag {
                    let t: Vec<char> = cs[k - 1..=k + len].to_vec();
                    k += t.len() - 1;
                    dollar = Some(t);
                } else if matches!(c, '\'' | '"' | '`') {
                    quote = Some(c);
                } else if c == '(' {
                    parens += 1;
                } else if c == ')' {
                    parens = parens.saturating_sub(1);
                } else if c == ';' && parens == 0 {
                    finish(&mut head, start.take(), i);
                }
            }
        }
        head.push(' ');
    }
    finish(&mut head, start, last);
    out
}

/// `(kind, name)` of a `CREATE …` or `ALTER TABLE` statement's head.
fn sql_head(h: &str) -> Option<(String, String)> {
    const MODS: &[&str] = &["GLOBAL", "LOCAL", "TEMPORARY", "TEMP", "UNLOGGED", "EXTERNAL", "VIRTUAL", "MATERIALIZED", "UNIQUE", "FULLTEXT", "SPATIAL", "CLUSTERED", "NONCLUSTERED", "TRANSIENT", "SECURE"];
    const KINDS: &[&str] = &["TABLE", "VIEW", "INDEX", "FUNCTION", "PROCEDURE", "TRIGGER", "TYPE", "SCHEMA", "SEQUENCE"];
    if let Some(mut r) = kw(h, "CREATE") {
        while let Some(x) = kw(r, "OR").and_then(|x| kw(x, "REPLACE")).or_else(|| MODS.iter().find_map(|m| kw(r, m))) {
            r = x;
        }
        let kind = KINDS.iter().find(|k| kw(r, k).is_some())?;
        r = kw(r, kind)?;
        while let Some(x) = kw(r, "CONCURRENTLY").or_else(|| kw(r, "IF").and_then(|x| kw(x, "NOT")).and_then(|x| kw(x, "EXISTS"))).or_else(|| kw(r, "AUTHORIZATION").filter(|_| *kind == "SCHEMA")) {
            r = x;
        }
        let kind = kind.to_ascii_lowercase();
        return match kw(r, "ON").filter(|_| kind == "index") {
            Some(t) => Some((kind, format!("on {}", sql_name(t)?))),
            None => Some((kind, sql_name(r)?)),
        };
    }
    let mut r = kw(h, "ALTER")?;
    r = kw(r, "FOREIGN").unwrap_or(r);
    r = kw(r, "TABLE")?;
    while let Some(x) = kw(r, "IF").and_then(|x| kw(x, "EXISTS")).or_else(|| kw(r, "ONLY")) {
        r = x;
    }
    Some(("alter".into(), sql_name(r)?))
}

/// A possibly quoted, dot-qualified SQL name: `"s"."t"`, `[s].[t]`, `` `t` ``, `s.t`.
fn sql_name(s: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut s = s.trim_start();
    while parts.len() < 3 {
        let Some(c) = s.chars().next() else { break };
        let (part, rest) = match c {
            '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                let e = s[1..].find(close)? + 1;
                (s[1..e].trim(), &s[e + 1..])
            }
            c if c.is_alphabetic() || c == '_' => {
                let w = word(s, |c| is_ident(c) || c == '$');
                (w, &s[w.len()..])
            }
            _ => break,
        };
        if part.is_empty() {
            break;
        }
        parts.push(part);
        match rest.trim_start().strip_prefix('.') {
            Some(r) => s = r.trim_start(),
            None => break,
        }
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

/// Comment and string rules for the brace scanners.
struct Lang {
    hash: bool,
    slash: bool,
    block: bool,
    quotes: &'static str,
    multiline: bool,
}

/// One line of a brace language: code without comments, brace depth before and after, whether it opened a
/// brace, and whether it starts inside a comment or string.
struct BraceLine {
    code: String,
    before: usize,
    after: usize,
    opened: bool,
    hidden: bool,
}

fn brace_lines(lines: &[&str], lang: &Lang) -> Vec<BraceLine> {
    let (mut depth, mut block, mut quote) = (0usize, false, None);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let (hidden, before, mut opened, mut code) = (block || quote.is_some(), depth, false, String::new());
        let cs: Vec<char> = line.chars().collect();
        let mut k = 0;
        while k < cs.len() {
            let (c, n) = (cs[k], cs.get(k + 1).copied());
            k += 1;
            if block {
                if c == '*' && n == Some('/') {
                    (block, k) = (false, k + 1);
                    code.push(' ');
                }
                continue;
            }
            if let Some(q) = quote {
                code.push(c);
                if c == '\\' && q == '"' {
                    code.extend(n);
                    k += 1;
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            if (lang.slash && c == '/' && n == Some('/')) || (lang.hash && c == '#' && (k == 1 || cs[k - 2].is_whitespace() || cs[k - 2] == ';')) {
                break;
            }
            if lang.block && c == '/' && n == Some('*') {
                (block, k) = (true, k + 1);
                continue;
            }
            if lang.quotes.contains(c) {
                quote = Some(c);
            } else if c == '{' {
                (depth, opened) = (depth + 1, true);
            } else if c == '}' {
                depth = depth.saturating_sub(1);
            }
            code.push(c);
        }
        if !lang.multiline {
            quote = None;
        }
        out.push(BraceLine { code, before, after: depth, opened, hidden });
    }
    out
}

/// Symbols of a brace language: `head(code, depth)` names a line as `(kind, name, needs a block)`; a symbol's
/// block opens on its line or at a `{` starting the next code line and ends where the depth falls back.
fn brace_syms(lines: &[&str], lang: &Lang, head: impl Fn(&str, usize) -> Option<(String, String, bool)>) -> Vec<Sym> {
    let bl = brace_lines(lines, lang);
    let mut out = Vec::new();
    for (i, l) in bl.iter().enumerate().filter(|(_, l)| !l.hidden) {
        let Some((kind, name, needs_block)) = head(l.code.trim(), l.before) else { continue };
        let open = if l.opened {
            Some(i)
        } else {
            (i + 1..bl.len()).find(|&j| !bl[j].code.trim().is_empty()).filter(|&j| bl[j].code.trim_start().starts_with('{'))
        };
        let end = open.map(|o| (o..bl.len()).find(|&j| bl[j].after <= l.before).unwrap_or(bl.len() - 1));
        if needs_block && end.is_none() {
            continue;
        }
        out.push(sym(i + 1, end.unwrap_or(i) + 1, l.before, &kind, &name));
    }
    out
}

fn proto_syms(lines: &[&str]) -> Vec<Sym> {
    let lang = Lang { hash: false, slash: true, block: true, quotes: "\"'", multiline: false };
    brace_syms(lines, &lang, |code, depth| {
        let (kw, rest) = code.split_once(char::is_whitespace)?;
        let name = word(rest.trim_start(), |c| is_ident(c) || c == '.');
        match kw {
            "package" if depth == 0 => Some(("package".into(), name.to_string(), false)),
            "message" | "service" | "enum" | "oneof" | "extend" if !name.is_empty() => Some((kw.to_string(), name.to_string(), true)),
            "rpc" if depth > 0 && !name.is_empty() => Some(("rpc".into(), name.to_string(), false)),
            _ => None,
        }
    })
}

fn graphql_syms(lines: &[&str]) -> Vec<Sym> {
    let lang = Lang { hash: true, slash: false, block: false, quotes: "\"", multiline: true };
    brace_syms(lines, &lang, |code, depth| {
        if depth > 0 {
            return None;
        }
        let code = kw(code, "extend").unwrap_or(code);
        let kind = word(code, is_ident);
        let name = word(code[kind.len()..].trim_start(), |c| is_ident(c) || c == '@').to_string();
        match kind {
            "type" | "input" | "interface" | "enum" if !name.is_empty() => Some((kind.to_string(), name, true)),
            "union" | "scalar" | "directive" if !name.is_empty() => Some((kind.to_string(), name, false)),
            "fragment" if !name.is_empty() => Some(("fragment".into(), name, true)),
            "schema" => Some(("schema".into(), String::new(), true)),
            "query" | "mutation" | "subscription" => Some((kind.to_string(), name, true)),
            _ => None,
        }
    })
}

fn hcl_syms(lines: &[&str]) -> Vec<Sym> {
    let lang = Lang { hash: true, slash: true, block: true, quotes: "\"", multiline: false };
    // A block label: `"quoted"` or a bare identifier, and the text after it.
    fn label(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        let l = match s.strip_prefix('"') {
            Some(q) => &q[..q.find('"')?],
            None => word(s, |c| is_ident(c) || c == '-'),
        };
        let used = if s.starts_with('"') { l.len() + 2 } else { l.len() };
        (!l.is_empty()).then(|| (l, &s[used..]))
    }
    brace_syms(lines, &lang, |code, depth| {
        if depth > 0 {
            return None;
        }
        let kind = word(code, |c| is_ident(c) || c == '-');
        let rest = &code[kind.len()..];
        let block = |r: &str| r.trim_start().starts_with('{');
        match kind {
            "resource" | "data" => {
                let (a, r) = label(rest)?;
                let (b, r) = label(r)?;
                block(r).then(|| (kind.to_string(), format!("{a}.{b}"), true))
            }
            "variable" | "output" | "module" | "provider" | "check" => {
                let (a, r) = label(rest)?;
                block(r).then(|| (kind.to_string(), a.to_string(), true))
            }
            "locals" | "terraform" | "moved" | "import" if block(rest) => Some((kind.to_string(), String::new(), true)),
            _ if !kind.is_empty() && rest.trim_start().starts_with('=') && !rest.trim_start().starts_with("==") => Some((String::new(), kind.to_string(), false)),
            _ => None,
        }
    })
}

// shortcut: `//` is not a comment in plain CSS, so SCSS/Less line comments are scanned as code; split by extension if they hide rules.
fn css_syms(lines: &[&str]) -> Vec<Sym> {
    let lang = Lang { hash: false, slash: false, block: true, quotes: "\"'", multiline: false };
    brace_syms(lines, &lang, |code, depth| {
        let sel = code.split('{').next()?.trim();
        let ok = depth == 0 && !sel.is_empty() && !sel.contains(';') && !sel.ends_with(',') && sel.starts_with(|c: char| c.is_alphabetic() || ".#[:@*&>~+%".contains(c));
        ok.then(|| (String::new(), sel.to_string(), true))
    })
}

fn shell_syms(lines: &[&str]) -> Vec<Sym> {
    const RESERVED: &[&str] = &["if", "for", "while", "until", "case", "select", "function", "time", "coproc"];
    let lang = Lang { hash: true, slash: false, block: false, quotes: "\"'", multiline: false };
    brace_syms(lines, &lang, |code, _| {
        let name_ok = |c: char| is_ident(c) || ".:-".contains(c);
        let (name, rest) = match kw(code, "function") {
            Some(r) => {
                let n = word(r, name_ok);
                let r = r[n.len()..].trim_start();
                (n, r.strip_prefix("()").or_else(|| r.strip_prefix('(').and_then(|r| r.trim_start().strip_prefix(')'))).unwrap_or(r))
            }
            None => {
                let n = word(code, name_ok);
                (n, code[n.len()..].trim_start().strip_prefix('(')?.trim_start().strip_prefix(')')?)
            }
        };
        let rest = rest.trim_start();
        let ok = !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && !RESERVED.contains(&name) && (rest.is_empty() || rest.starts_with('{'));
        ok.then(|| ("function".into(), name.to_string(), true))
    })
}

/// `FROM` opens a stage that runs to the line before the next `FROM`; `ARG`, `ENTRYPOINT` and `CMD` sit inside it.
// shortcut: heredoc bodies (`RUN <<EOF`) are read as instructions; skip them if they produce stray symbols.
fn docker_syms(lines: &[&str]) -> Vec<Sym> {
    let mut out: Vec<Sym> = Vec::new();
    let mut stages = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.is_empty() || t.starts_with('#') {
            i += 1;
            continue;
        }
        let (start, mut end, mut text) = (i, i, String::new());
        loop {
            let l = lines[end].trim();
            let comment = end > start && l.starts_with('#');
            if !comment {
                text.push_str(l.strip_suffix('\\').unwrap_or(l));
                text.push(' ');
            }
            if (comment || l.ends_with('\\')) && end + 1 < lines.len() {
                end += 1;
            } else {
                break;
            }
        }
        let mut w = text.split_whitespace();
        let depth = usize::from(!stages.is_empty());
        match w.next().unwrap_or("").to_ascii_uppercase().as_str() {
            "FROM" => {
                let mut w = w.skip_while(|x| x.starts_with("--"));
                let image = w.next().unwrap_or("");
                let alias = w.next().filter(|a| a.eq_ignore_ascii_case("as")).and_then(|_| w.next());
                stages.push(out.len());
                out.push(sym(start + 1, end + 1, 0, "stage", alias.unwrap_or(image)));
            }
            "ARG" => {
                let names: Vec<&str> = w.map(|a| a.split('=').next().unwrap_or(a)).collect();
                out.push(sym(start + 1, end + 1, depth, "arg", &names.join(", ")));
            }
            k @ ("ENTRYPOINT" | "CMD") => out.push(sym(start + 1, end + 1, depth, &k.to_ascii_lowercase(), "")),
            _ => {}
        }
        i = end + 1;
    }
    for (k, &s) in stages.iter().enumerate() {
        let mut bound = stages.get(k + 1).map_or(lines.len(), |&n| out[n].start - 1);
        while bound > out[s].start && (lines[bound - 1].trim().is_empty() || lines[bound - 1].trim_start().starts_with('#')) {
            bound -= 1;
        }
        out[s].end = bound;
    }
    out
}

/// A `name:` at column 0 that is not an assignment or a `.`-prefixed special target; it ends at its last
/// tab-indented recipe line.
fn make_syms(lines: &[&str]) -> Vec<Sym> {
    let mut out = Vec::new();
    let mut define = false;
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim();
        if define {
            define = t != "endef";
            continue;
        }
        if t == "define" || t.starts_with("define ") {
            define = true;
            continue;
        }
        let Some((head, rest)) = l.split_once(':') else { continue };
        let name = head.trim();
        if l.starts_with(['\t', ' ', '#', '.']) || name.is_empty() || head.contains('=') || rest.starts_with('=') || rest.starts_with(":=") || name.matches('(').count() != name.matches(')').count() {
            continue;
        }
        let mut end = i;
        while lines[end].ends_with('\\') && end + 1 < lines.len() {
            end += 1;
        }
        for (j, n) in lines.iter().enumerate().skip(end + 1) {
            if n.starts_with('\t') {
                end = j;
            } else if !(n.trim().is_empty() || n.trim_start().starts_with('#')) {
                break;
            }
        }
        out.push(sym(i + 1, end + 1, 0, "target", name));
    }
    out
}

const DEF_WORDS: &[&str] = &[
    "fn", "func", "fun", "function", "def", "class", "struct", "enum", "interface", "trait", "impl",
    "module", "namespace", "object", "record", "protocol", "extension", "union", "sub", "proc", "macro",
];
const MODIFIERS: &[&str] = &[
    "export", "pub", "public", "private", "protected", "internal", "static", "async", "abstract", "final",
    "override", "virtual", "inline", "extern", "default", "open", "sealed", "data", "suspend", "unsafe", "const",
];
const CONTROL: &[&str] = &["if", "for", "while", "switch", "return", "else", "catch", "new", "throw", "case", "do", "await", "yield", "delete", "typeof"];

/// Conservative guess at a definition line in an unsupported language.
fn looks_like_def(line: &str) -> bool {
    let t = line.trim();
    if t.ends_with(';') || t.ends_with(',') || t.starts_with(['/', '*', '#', '-', '<', '@', '"', '\'']) {
        return false;
    }
    let mut words = t.split_whitespace().skip_while(|w| MODIFIERS.contains(w) || w.starts_with("pub("));
    let Some(first) = words.next() else { return false };
    let first = first.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_');
    if DEF_WORDS.contains(&first) {
        return words.next().is_some_and(|w| w.starts_with(|c: char| c.is_alphabetic() || c == '_'));
    }
    // C/Java-style `Type name(args) {`: at least two words before `(` and no `=` there.
    let Some(open) = t.find('(') else { return false };
    let head = &t[..open];
    let ws: Vec<&str> = head.split_whitespace().collect();
    ws.len() >= 2
        && !head.contains(['=', '.', '!', '|', '&', '+'])
        && !CONTROL.iter().any(|c| ws.contains(c))
        && ws.last().is_some_and(|w| w.trim_start_matches('*').starts_with(|c: char| c.is_alphabetic() || c == '_'))
        && (t.ends_with('{') || t.ends_with(')'))
}

/// Definition-looking lines; each spans until the next one at the same or lower indent.
fn scan_outline(src: &str) -> Vec<String> {
    let lines: Vec<&str> = src.lines().collect();
    let indent = |l: &str| l.len() - l.trim_start().len();
    let defs: Vec<(usize, usize)> = lines.iter().enumerate().filter(|(_, l)| looks_like_def(l)).map(|(i, l)| (i, indent(l))).collect();
    let mut stack: Vec<usize> = Vec::new();
    defs.iter().enumerate().map(|(k, &(i, ind))| {
        while stack.last().is_some_and(|&p| p >= ind) {
            stack.pop();
        }
        let depth = stack.len();
        stack.push(ind);
        let next = defs[k + 1..].iter().find(|d| d.1 <= ind).map_or(lines.len(), |d| d.0);
        let end = (i + 1..next).find(|&j| !lines[j].trim().is_empty() && indent(lines[j]) < ind).unwrap_or(next);
        let end = (i + 1..end).rev().find(|&j| !lines[j].trim().is_empty()).unwrap_or(i);
        format!("{}{} {}", "  ".repeat(depth), span(i + 1, end + 1), one_line(lines[i]))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(ext: &str, src: &str) -> String {
        named(&format!("f.{ext}"), src)
    }

    fn named(file: &str, src: &str) -> String {
        outline_source(Path::new(file), src).join("\n")
    }

    /// Every grammar loads, every query compiles, and one known symbol lands on its lines.
    #[test]
    fn every_language_parses_and_queries_compile() {
        let cases: &[(&str, &str, &str)] = &[
            #[cfg(feature = "lang-rust")]
            ("rs", "use a::b;\nuse c::d;\n\npub struct Cache {\n  size: usize,\n}\n\nimpl Cache {\n  pub fn new(size: usize) -> Self {\n    Self { size }\n  }\n}\n", "  L9-11 pub fn new(size: usize) -> Self"),
            #[cfg(feature = "lang-ts")]
            ("ts", "import a from 'a';\nexport class Server {\n  start() {\n    return 1;\n  }\n}\nexport const createApp = (cfg: Config) => {\n  return 1;\n};\n", "L7-9 export const createApp = (cfg: Config) =>"),
            #[cfg(feature = "lang-ts")]
            ("tsx", "export function App(): JSX.Element {\n  return <div/>;\n}\n", "L1-3 export function App(): JSX.Element"),
            #[cfg(feature = "lang-ts")]
            ("js", "const x = 1;\nclass A {\n  run(a) {\n    return <b>{a}</b>;\n  }\n}\n", "  L3-5 run(a)"),
            #[cfg(feature = "lang-ts")]
            ("js", "var A = class {\n  run(a) {\n    return <b>{a}</b>;\n  }\n};\n", "L1-5 var A = class"),
            #[cfg(feature = "lang-python")]
            ("py", "import os\nclass Worker:\n    @property\n    def run(self):\n        return 42\n\nasync def helper():\n    return True\n", "  L3-5 @property def run(self):"),
            #[cfg(feature = "lang-go")]
            ("go", "package main\n\nimport (\n  \"fmt\"\n  \"os\"\n)\n\nfunc (e *Engine) Start() {\n  fmt.Println(os.Args)\n}\n", "L8-10 func (e *Engine) Start()"),
            #[cfg(feature = "lang-config")]
            ("json", "{\n    \"name\": \"demo\",\n    \"scripts\": {\n        \"test\": \"node --test\"\n    }\n}\n", "  L4 \"test\": \"node --test\""),
            #[cfg(feature = "lang-config")]
            ("toml", "[package]\nname = \"x\"\n\n[dependencies]\nserde = \"1\"\n", "  L5 serde = \"1\""),
            #[cfg(feature = "lang-config")]
            ("yaml", "on:\n  push:\n    branches: [main]\njobs:\n  build: {}\n", "  L5 build: {}"),
        ];
        for (ext, src, want) in cases {
            assert!(spec(ext).is_some(), "{ext} grammar/query failed");
            let got = outline(ext, src);
            assert!(got.lines().any(|l| l == *want), "{ext}: want {want:?} in\n{got}");
        }
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn rust_collapses_imports_and_test_modules() {
        let src = "use a;\n// c\nuse b::{c, d};\n\nfn main() {}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn one() {}\n    #[test]\n    fn two() {}\n}\n";
        assert_eq!(outline("rs", src), "L1-3 (2 imports)\nL5 fn main()\nL7-14 #[cfg(test)] mod tests (2 tests)");
    }

    #[cfg(feature = "lang-go")]
    #[test]
    fn go_counts_each_import_spec() {
        assert!(outline("go", "package m\nimport \"a\"\nimport (\n\"b\"\n\"c\"\n)\n").starts_with("L2-6 (3 imports)"));
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn multibyte_signatures_keep_char_boundaries() {
        let src = format!("pub fn привіт_{}() {{}}\n", "я".repeat(300));
        let got = outline("rs", &src);
        assert!(got.starts_with("L1 pub fn привіт_") && got.ends_with('…'), "{got}");
    }

    #[test]
    fn markdown_skips_fences_and_spans_sections() {
        let src = "# Title\nIntro.\n```bash\n# not a heading\n```\n## Usage\nDetails.\n";
        assert_eq!(outline("md", src), "L1-7 # Title\nL6-7 ## Usage");
    }

    #[test]
    fn scanner_finds_c_and_java_definitions() {
        let c = "int main(int argc, char **argv) {\n  if (x) {\n  return 0;\n}\nstatic void helper(void) {\n}\n";
        assert_eq!(outline("c", c), "L1-4 int main(int argc, char **argv) {\nL5-6 static void helper(void) {");
        let java = "public class Service {\n  public int add(int a, int b) {\n    return a + b;\n  }\n}\n";
        assert_eq!(outline("java", java), "L1-5 public class Service {\n  L2-4 public int add(int a, int b) {");
    }

    #[cfg(any(feature = "lang-rust", all(feature = "lang-ts", feature = "lang-python")))]
    fn defs(files: &[(&str, &str)], paths: &[&str]) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (name, src) in files {
            std::fs::write(dir.path().join(name), src).unwrap();
        }
        run(serde_json::json!({"cwd": dir.path(), "paths": paths})).unwrap()
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn names_return_numbered_definitions() {
        let src = "use a;\n\n/// Doc.\n#[derive(Debug)]\npub struct Args {\n    x: u8,\n}\n\nfn run() {}\n\nstruct Collect<T>(T);\nimpl<T> Sink for Collect<T> {\n    fn inner(&self) {}\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn one() {}\n}\n";
        let files = [("a.rs", src)];
        // Two names in one entry plus the same file again: one section, doc comment and attribute included.
        let out = defs(&files, &["a.rs#Args,run", "a.rs#Collect::inner"]);
        assert_eq!(out, "## Slice: a.rs (20 lines)\n--- L3-7 ---\n3: /// Doc.\n4: #[derive(Debug)]\n5: pub struct Args {\n6:     x: u8,\n7: }\n--- L9-9 ---\n9: fn run() {}\n--- L13-13 ---\n13:     fn inner(&self) {}");
        assert!(defs(&files, &["a.rs#Collect"]).contains("--- L11-14 ---"));
        let miss = defs(&files, &["a.rs#Args::inner"]);
        assert!(miss.starts_with("No definition named `Args::inner` in a.rs; closest: inner L13, ") && !miss.contains("(1 import)"), "{miss}");
        assert!(defs(&files, &["a.rs#tests"]).contains("--- L16-20 ---\n16: #[cfg(test)]"));
        assert!(defs(&files, &["a.rs#one"]).contains("--- L18-19 ---\n18:     #[test]\n19:     fn one() {}"));
        // Found and unknown names together, mixed with a plain path: a file this small comes back whole.
        let out = defs(&files, &["a.rs#run,nope", "a.rs"]);
        let plain = format!("## a.rs (20 lines)\n{}", outline("rs", src));
        let whole = slice_text("a.rs", src, &[Ok((1, 20))]);
        assert!(out.starts_with("## Slice: a.rs (20 lines)\n--- L9-9 ---\n9: fn run() {}\nNo definition named `nope` in a.rs; closest: "), "{out}");
        assert!(out.ends_with(&format!("without `#Name` gives the full outline)\n\n{whole}")) && !out.contains(&plain), "{out}");
        assert_eq!(defs(&files, &["a.rs"]), whole);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn a_missed_name_lists_closest_symbols_not_the_outline() {
        let src = "use a;\n\nfn run() {}\n\npub fn parse_config() {\n    1;\n}\n\nstruct Cache;\n";
        let files = [("lib.rs", src)];
        let out = defs(&files, &["lib.rs#parse_confg"]);
        assert!(out.starts_with("No definition named `parse_confg` in lib.rs; closest: parse_config L5-7, "), "{out}");
        assert!(out.lines().count() == 2 && !out.contains("(1 import)") && out.contains("without `#Name`"), "{out}");
        // Found plus missed: source first, then the note; the same name in another case ranks first.
        let out = defs(&files, &["lib.rs#run,CACHE"]);
        assert!(out.starts_with("## Slice: lib.rs") && out.contains("3: fn run() {}"), "{out}");
        assert!(out.contains("\nNo definition named `CACHE` in lib.rs; closest: Cache L9, ") && !out.contains("(1 import)"), "{out}");
        // At most eight candidates.
        let many: String = (0..12).map(|i| format!("fn f{i}() {{}}\n")).collect();
        let out = defs(&[("m.rs", &many)], &["m.rs#zzz"]);
        assert_eq!(out.lines().next().unwrap().matches(" L").count(), 8, "{out}");
        assert_eq!((levenshtein("", "abc"), levenshtein("kitten", "sitting"), levenshtein("same", "same")), (3, 3, 0));
    }

    #[test]
    fn a_missed_name_in_a_scanned_file_lists_its_symbols() {
        let sql = "CREATE TABLE orders (id int);\nCREATE TABLE users (id int);\n";
        let out = defs(&[("q.sql", sql)], &["q.sql#order"]);
        assert!(out.starts_with("No definition named `order` in q.sql; closest: orders L1") && !out.contains("## q.sql"), "{out}");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn long_definitions_fold_within_cap() {
        let body: String = (0..2000).map(|i| format!("    let x{i} = {i};\n")).collect();
        let out = defs(&[("big.rs", &format!("fn big() {{\n{body}}}\n"))], &["big.rs#big"]);
        assert!(out.len() <= budget::CAP && out.contains("[truncated:") && out.starts_with("## Slice: big.rs"), "{}", out.len());
    }

    #[cfg(all(feature = "lang-ts", feature = "lang-python"))]
    #[test]
    fn names_in_typescript_and_python() {
        let ts = "// Starts it.\nexport const createApp = (cfg: Config) => {\n  return 1;\n};\nexport class Server {\n  @get()\n  start() {\n    return 1;\n  }\n}\n";
        let py = "class Worker:\n    # Runs.\n    @property\n    def run(self):\n        return 42\n";
        let files = [("a.ts", ts), ("b.py", py)];
        assert!(defs(&files, &["a.ts#createApp"]).contains("--- L1-4 ---\n1: // Starts it."));
        assert!(defs(&files, &["a.ts#Server.start"]).contains("--- L6-9 ---\n6:   @get()"));
        assert!(defs(&files, &["b.py#Worker.run"]).contains("--- L2-5 ---\n2:     # Runs.\n3:     @property"));
        assert!(defs(&[("n.md", "# T\n")], &["n.md#T"]).starts_with("No grammar for `.md` files"));
    }

    #[cfg(all(feature = "lang-ts", feature = "lang-rust"))]
    #[test]
    fn names_include_block_doc_comments() {
        let ts = "/**\n * Server.\n */\nexport class Server {\n  /** inner */\n  start() {\n    return 1;\n  }\n}\n";
        let rs = "/// Doc line.\n/** Block\n */\n#[inline]\nfn g() {\n}\n\n/** Apart. */\n\nfn h() {}\n";
        let files = [("a.ts", ts), ("e.rs", rs)];
        assert!(defs(&files, &["a.ts#Server"]).contains("--- L1-9 ---\n1: /**\n2:  * Server.\n3:  */\n4: export class Server {"));
        assert!(defs(&files, &["a.ts#start"]).contains("--- L5-8 ---\n5:   /** inner */\n6:   start() {"));
        assert!(defs(&files, &["e.rs#g"]).contains("--- L1-6 ---\n1: /// Doc line."));
        // A blank line ends the run.
        assert!(defs(&files, &["e.rs#h"]).contains("--- L10-10 ---\n10: fn h() {}"));
        // A `*` run that never reaches its `/*` is not a comment: a commented-out function's `*/`, a continued expression.
        let stray = [("c.ts", "/* old:\nfunction legacy() {}\n*/\nfunction current() {}\n"), ("d.ts", "const a = 2\n  * 3;\nfunction f() {}\n")];
        assert!(defs(&stray, &["c.ts#current"]).contains("--- L4-4 ---\n4: function current() {}"));
        assert!(defs(&stray, &["d.ts#f"]).contains("--- L3-3 ---\n3: function f() {}"));
    }

    #[test]
    fn small_files_come_back_whole_until_the_batch_is_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let w = |n: &str, t: &str| std::fs::write(dir.path().join(n), t).unwrap();
        w("a.lcov", "TN:x\nSF:a.rs\n");
        w("big.md", &format!("# T\n{}", "text\n".repeat(60)));
        w("empty.txt", "");
        let out = run(serde_json::json!({"cwd": dir.path(), "paths": ["a.lcov", "big.md", "empty.txt"]})).unwrap();
        assert!(out.contains("## Slice: a.lcov (2 lines)\n--- L1-2 ---\n1: TN:x\n2: SF:a.rs"), "{out}");
        assert!(out.contains("## big.md (61 lines)\nL1-61 # T") && out.contains("## empty.txt (0 lines)"), "{out}");
        // Five files of about 2.9 KB do not fit in 8,800 bytes: the largest fall back to outlines, none is folded.
        let names: Vec<String> = (0..5).map(|i| format!("f{i}.txt")).collect();
        for (i, n) in names.iter().enumerate() {
            w(n, &format!("{}\n", "x".repeat(48 + i)).repeat(58));
        }
        let out = run(serde_json::json!({"cwd": dir.path(), "paths": names})).unwrap();
        assert!(out.len() <= budget::CAP && !out.contains("[truncated"), "{}", out.len());
        assert!(out.contains("## Slice: f0.txt (58 lines)") && out.contains("## f4.txt (58 lines)\n"), "{out}");
    }

    #[test]
    fn binary_and_missing_files_are_one_line_notes() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("x.bin");
        std::fs::write(&bin, [0u8, 1, 2]).unwrap();
        assert_eq!(outline_file(&bin, "x.bin"), "## x.bin (skipped: binary file)");
        assert!(outline_file(&dir.path().join("nope.rs"), "nope.rs").starts_with("## nope.rs\nERROR:"));
    }

    fn call(files: &[(&str, String)], paths: &[&str], max: Option<usize>) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (name, src) in files {
            let p = dir.path().join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, src).unwrap();
        }
        run(serde_json::json!({"cwd": dir.path(), "paths": paths, "maxChars": max})).unwrap()
    }

    const SQL: &str = "-- CREATE TABLE old (id INT);\n/* CREATE TABLE older (id INT); */\n\nCREATE TABLE parcels (\n    id TEXT PRIMARY KEY, -- ; not the end\n    note TEXT DEFAULT 'a;b'\n);\n\nCREATE INDEX parcels_by_status ON parcels (status);\nSELECT 'CREATE TABLE fake';\nCREATE OR REPLACE VIEW parcel_counts AS\n    SELECT status FROM parcels;\nALTER TABLE parcels ADD COLUMN x TEXT;\nCREATE FUNCTION f() RETURNS int AS $body$\n  SELECT 1; CREATE TABLE inner_t (x int);\n$body$ LANGUAGE sql;\nCREATE TABLE IF NOT EXISTS \"public\".\"Quoted\" (x int);\n";

    #[test]
    fn sql_lists_statements_and_skips_comments_and_strings() {
        assert_eq!(
            outline("sql", SQL),
            "L4-7 table parcels\nL9 index parcels_by_status\nL11-12 view parcel_counts\nL13 alter parcels\nL14-16 function f\nL17 table public.Quoted"
        );
        assert_eq!(outline("sql", "CREATE UNIQUE INDEX CONCURRENTLY ON t (a)"), "L1 index on t");
    }

    #[test]
    fn brace_languages_list_blocks() {
        let proto = "syntax = \"proto3\";\npackage a.v1;\n// message Fake {\nmessage Parcel {\n  string id = 1;\n  message Inner {\n  }\n}\nenum ParcelStatus {\n  A = 0;\n}\nservice Parcels {\n  rpc GetParcel(Parcel) returns (Parcel);\n  rpc Watch(Parcel) returns (stream Parcel) {\n    option x = 1;\n  }\n}\n";
        assert_eq!(outline("proto", proto), "L2 package a.v1\nL4-8 message Parcel\n  L6-7 message Inner\nL9-11 enum ParcelStatus\nL12-17 service Parcels\n  L13 rpc GetParcel\n  L14-16 rpc Watch");
        let gql = "\"\"\"\ntype Fake in a description\n\"\"\"\ntype Parcel {\n  id: ID! # type Nope\n}\ninput ParcelFilter\n{\n  status: String\n}\nextend type Query {\n  parcel(id: ID!): Parcel\n}\nscalar Date\n";
        assert_eq!(outline("graphql", gql), "L4-6 type Parcel\nL7-10 input ParcelFilter\nL11-13 type Query\nL14 scalar Date");
        let tf = "resource \"aws_s3_bucket\" \"logs\" {\n  tags = {\n    a = \"}\"\n  }\n}\n# variable \"no\" {}\nvariable \"region\" {\n  default = \"eu\"\n}\nlocals {\n  x = 1\n}\nregion = \"eu\"\n";
        assert_eq!(outline("tf", tf), "L1-5 resource aws_s3_bucket.logs\nL7-9 variable region\nL10-12 locals\nL13 region");
        let css = "/* .old { } */\n:root {\n  --a: 1px;\n}\n@media (max-width: 600px) {\n  .badge { color: red; }\n}\n.badge-warn {\n  content: \"}\";\n}\n#id > a { }\n";
        assert_eq!(outline("css", css), "L2-4 :root\nL5-7 @media (max-width: 600px)\nL8-10 .badge-warn\nL11 #id > a");
        let sh = "#!/bin/sh\n# old() {\nbuild() {\n  echo \"${#x} }\"\n}\nfunction deploy {\n  build\n}\nfunction run_all()\n{\n  :\n}\nif x; then\n  y\nfi\n";
        assert_eq!(outline("sh", sh), "L3-5 function build\nL6-8 function deploy\nL9-12 function run_all");
    }

    #[test]
    fn dockerfile_and_makefile_by_file_name() {
        let docker = "# syntax=docker/dockerfile:1\nARG BASE=rust\nFROM --platform=$X rust:1 AS build\nRUN cargo build \\\n  --release\n\nFROM debian:stable\nCOPY --from=build /app /app\nENTRYPOINT [\"/app\"]\n# trailing\n";
        let want = "L2 arg BASE\nL3-5 stage build\nL7-9 stage debian:stable\n  L9 entrypoint";
        for name in ["Dockerfile", "dockerfile.dev", "Containerfile", "api.dockerfile"] {
            assert_eq!(named(name, docker), want, "{name}");
        }
        let make = ".PHONY: test test-api\nCC := clang\nX ?= 1\nY::= 2\n\ntest: test-api\n\ntest-api:\n\tpython3 -m unittest \\\n\t  -v\n\n# web\n\tstray\nother\ndefine T\nfake:\nendef\n%.o: %.c\n\t$(CC) $<\n";
        let want = "L6 target test\nL8-13 target test-api\nL18-19 target %.o";
        for name in ["Makefile", "GNUmakefile", "rules.mk"] {
            assert_eq!(named(name, make), want, "{name}");
        }
    }

    #[test]
    fn names_and_symbols_for_scanned_files() {
        let make = ".PHONY: test-web\n\n# Web tests.\ntest-web:\n\tcd web && node --test\n\nlint:\n\ttrue\n";
        let schema = format!("{SQL}{}", "-- filler\n".repeat(60));
        let files = [("db/schema.sql", schema.clone()), ("Makefile", make.to_string())];
        let out = call(&files, &["db/schema.sql#parcels"], None);
        assert_eq!(out, "## Slice: db/schema.sql (77 lines)\n--- L4-7 ---\n4: CREATE TABLE parcels (\n5:     id TEXT PRIMARY KEY, -- ; not the end\n6:     note TEXT DEFAULT 'a;b'\n7: );");
        assert_eq!(call(&files, &["Makefile#test-web"], None), "## Slice: Makefile (8 lines)\n--- L3-5 ---\n3: # Web tests.\n4: test-web:\n5: \tcd web && node --test");
        let miss = call(&files, &["Makefile#test-wb"], None);
        assert!(miss.starts_with("No definition named `test-wb` in Makefile; closest: test-web L4-5") && !miss.contains("## Makefile"), "{miss}");
        let syms = symbols_in(Path::new("db/schema.sql"), &schema);
        assert_eq!(syms[0], (4, 7, "table parcels".to_string()));
        // A qualified name matches in full; a bare one matches every schema's table.
        let two = [("q.sql", format!("CREATE TABLE sales.orders (id INT);\nCREATE TABLE audit.orders (id INT);\n{}", "-- filler\n".repeat(60)))];
        let q = call(&two, &["q.sql#sales.orders"], None);
        assert!(q.contains("1: CREATE TABLE sales.orders") && !q.contains("audit.orders"), "{q}");
        assert!(call(&two, &["q.sql#missing.orders"], None).starts_with("No definition named `missing.orders`"));
        let bare = call(&two, &["q.sql#orders"], None);
        assert!(bare.contains("sales.orders") && bare.contains("audit.orders"), "{bare}");
        // One very long statement line is scanned once, not once per character.
        let wide = format!("INSERT INTO t VALUES {};\nCREATE TABLE after_wide (id INT);\n", "(1, 'x'),".repeat(40_000));
        assert_eq!(symbols_in(Path::new("w.sql"), &wide), vec![(2, 2, "table after_wide".into())]);
        assert_eq!(symbols_in(Path::new("Makefile"), make), vec![(4, 5, "target test-web".into()), (7, 8, "target lint".into())]);
    }

    /// Rows of the outline section for `name` in a joined `run` result.
    fn section<'a>(out: &'a str, name: &str) -> &'a str {
        let at = out.find(&format!("## {name} (")).unwrap();
        out[at..].split("\n\n").next().unwrap()
    }

    fn targets(n: usize) -> String {
        (0..n).map(|i| format!("target-{i}:\n\techo {i}\n")).collect()
    }

    #[test]
    fn a_large_outline_is_cut_at_symbol_lines() {
        let mut files: Vec<(String, String)> = (0..9).map(|i| (format!("s{i}.mk"), targets(2))).collect();
        files.push(("big.mk".into(), targets(400)));
        let files: Vec<(&str, String)> = files.iter().map(|(n, s)| (n.as_str(), s.clone())).collect();
        let paths: Vec<&str> = files.iter().map(|f| f.0).collect();
        let out = call(&files, &paths, None);
        assert!(out.len() <= budget::CAP, "{}", out.len());
        let big = section(&out, "big.mk");
        let full = named("big.mk", &targets(400));
        let (rows, last) = big.rsplit_once('\n').unwrap();
        assert!(last.starts_with("... (+") && last.ends_with("-L800)") && last.contains(" more symbols in L"), "{last}");
        assert!(rows.lines().skip(1).all(|r| full.lines().any(|f| f == r)), "{rows}");
        assert!(out.ends_with("\n\n[truncated: 1/10 files omitted symbols; request fewer files or use file#Name]"), "{out}");
        // One file alone: cut, no batch footer.
        let one = call(&files[9..], &["big.mk"], Some(1000));
        assert!(one.len() <= 1000 && one.contains("... (+") && !one.contains("[truncated"), "{one}");
    }

    #[test]
    fn nested_symbols_are_left_out_first() {
        let proto: String = (0..10).map(|t| format!("service S{t} {{\n{}}}\n", (0..30).map(|m| format!("  rpc Method{m}(A) returns (B);\n")).collect::<String>())).collect();
        let out = call(&[("api.proto", proto)], &["api.proto"], Some(2000));
        assert!(out.len() <= 2000);
        for t in 0..10 {
            assert!(out.lines().any(|l| l.ends_with(&format!(" service S{t}")) && !l.starts_with(' ')), "S{t} missing:\n{out}");
        }
        assert!(out.lines().last().unwrap().starts_with("... (+") && out.lines().filter(|l| l.contains("rpc ")).count() < 300);
    }

    #[test]
    fn batch_footer_counts_cut_files_and_only_when_cut() {
        let mut files: Vec<(String, String)> = (0..6).map(|i| (format!("s{i}.mk"), targets(3))).collect();
        files.extend((0..4).map(|i| (format!("b{i}.mk"), targets(300))));
        let files: Vec<(&str, String)> = files.iter().map(|(n, s)| (n.as_str(), s.clone())).collect();
        let paths: Vec<&str> = files.iter().map(|f| f.0).collect();
        let out = call(&files, &paths, None);
        assert_eq!(out.lines().last().unwrap(), "[truncated: 4/10 files omitted symbols; request fewer files or use file#Name]");
        let small = call(&files[..6], &paths[..6], None);
        assert!(!small.lines().any(|l| l.starts_with("[truncated:")), "{small}");
    }

    #[test]
    fn output_never_exceeds_the_budget() {
        let files: Vec<(String, String)> = (0..40).map(|i| (format!("f{i}.mk"), targets(i * 37 % 500))).collect();
        let files: Vec<(&str, String)> = files.iter().map(|(n, s)| (n.as_str(), s.clone())).collect();
        for k in [1, 2, 7, 40] {
            let paths: Vec<&str> = files[..k].iter().map(|f| f.0).collect();
            for max in [1000, 1500, 4000, budget::CAP] {
                let out = call(&files[..k], &paths, Some(max));
                assert!(out.len() <= max, "{k} files, {max}: {}", out.len());
            }
        }
    }
}
