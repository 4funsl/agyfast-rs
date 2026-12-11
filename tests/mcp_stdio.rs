use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn mcp_session_over_stdio() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agyfast-rs"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let frames = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "quick_outline", "arguments": {"paths": ["Cargo.toml"], "toolSummary": "outline"}}}),
    ];
    let mut stdin = child.stdin.take().unwrap();
    for f in &frames {
        writeln!(stdin, "{f}").unwrap();
    }
    drop(stdin); // closing stdin must end the server

    let replies: Vec<Value> = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).expect("stdout line is JSON"))
        .collect();
    assert!(child.wait().unwrap().success());

    assert!(replies.iter().all(|r| r["jsonrpc"] == "2.0"));
    let ids: Vec<_> = replies.iter().map(|r| r["id"].clone()).collect();
    assert_eq!(ids, [json!(1), json!(2), json!(3)], "the notification must get no reply");
    assert!(replies[0]["result"]["capabilities"]["tools"].is_object());
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    for name in ["search", "outline", "edit", "check"] {
        assert!(tools.iter().any(|t| t["name"] == name), "missing {name}");
    }
    // toolSummary must not make the call a protocol error.
    assert!(replies[2].get("error").is_none() && replies[2]["result"]["content"].is_array());
}

#[test]
fn a_non_utf8_frame_gets_a_parse_error_and_the_server_lives_on() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agyfast-rs")).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"\xff\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let replies: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!((replies[0]["error"]["code"].clone(), replies[1]["id"].clone()), (json!(-32700), json!(1)), "{replies:?}");
}

#[test]
fn schema_has_no_clamp_bounds_and_the_server_clamps_or_rejects_integers() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let body: String = (1..=60).map(|n| if n == 30 { "HIT\n".to_string() } else { format!("filler {n}\n") }).collect();
    std::fs::write(dir.join("a.txt"), body).unwrap();
    let search = |id: u64, ctx: Value| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "search", "arguments": {"cwd": dir.to_str().unwrap(), "queries": [{"type": "text", "pattern": "HIT", "contextLines": ctx}]}}});
    let frames = [json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), search(2, json!(12)), search(3, json!(-1)), json!({"jsonrpc": "2.0", "id": 4, "method": "ping"})];
    let mut child = Command::new(env!("CARGO_BIN_EXE_agyfast-rs")).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for f in &frames {
        writeln!(stdin, "{f}").unwrap();
    }
    drop(stdin);
    let replies: Vec<Value> = BufReader::new(child.stdout.take().unwrap()).lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
    assert!(child.wait().unwrap().success());

    let tools = &replies[0]["result"]["tools"];
    let field = |tool: &str, f: &str| {
        let t = tools.as_array().unwrap().iter().find(|t| t["name"] == tool).unwrap();
        let (items, sub) = (&t["inputSchema"]["properties"], f);
        // contextLines/maxResults live in queries.items; startLine in edits.items.hunks.items; the rest are top level.
        [items.clone(), items["queries"]["items"]["properties"].clone(), items["edits"]["items"]["properties"]["hunks"]["items"]["properties"].clone()].iter().find_map(|p| p.get(sub).cloned()).unwrap_or_else(|| panic!("{tool}.{f} missing"))
    };
    for (tool, f, range) in [("search", "contextLines", "0-5"), ("search", "maxResults", "1-200"), ("edit", "maxVerifyChars", "300-7500"), ("check", "concurrency", "1-8")] {
        let p = field(tool, f);
        assert!(p.get("minimum").is_none() && p.get("maximum").is_none() && p["type"] == "integer", "{f}: {p}");
        assert!(p["description"].as_str().unwrap().contains(range), "{f}: {p}");
    }
    assert!(field("search", "contextLines")["description"].as_str().unwrap().contains("definition: true"));
    let described = |tool: &str| tools.as_array().unwrap().iter().find(|t| t["name"] == tool).unwrap()["description"].as_str().unwrap().to_string();
    assert!(described("search").contains("lockfiles") && described("check").contains("CI=1"));
    assert!(described("search").contains("`symbol`") && described("search").contains("3 or fewer hits"));
    assert!(described("check").contains("150s") && described("check").contains("NOT RUN") && described("outline").contains("SQL"));
    assert_eq!(field("edit", "startLine")["description"], "1-based range with endLine that picks one of several matches; a target found once in the file is applied wherever it is. Omit unless the target matches more than once.");
    let list = tools.as_array().unwrap();
    let prop = |tool: &str, f: &str| list.iter().find(|t| t["name"] == tool).unwrap()["inputSchema"]["properties"][f].clone();
    assert_eq!((prop("search", "queries")["minItems"].clone(), prop("search", "queries")["maxItems"].clone()), (json!(1), json!(20)));
    assert_eq!((prop("check", "commands")["minItems"].clone(), prop("check", "commands")["maxItems"].clone()), (json!(1), json!(12)));

    // contextLines 12 is clamped to 5: lines 25-35 around the hit at line 30.
    assert_eq!(replies[1]["result"]["isError"], false, "{}", replies[1]);
    let text = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
    for n in [25, 35] {
        assert!(text.contains(&format!("filler {n}")), "{text}");
    }
    for n in [24, 36] {
        assert!(!text.contains(&format!("filler {n}")), "{text}");
    }
    // A negative value is an error result, and the server answers the next request.
    assert_eq!(replies[2]["result"]["isError"], true, "{}", replies[2]);
    assert!(replies[2]["result"]["content"][0]["text"].as_str().unwrap().starts_with("Error: invalid search arguments:"), "{}", replies[2]);
    assert_eq!(replies[3]["id"], 4);
}
