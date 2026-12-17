#!/usr/bin/env rust-script
//! Lightweight CLI wrapper for keyless remote Streamable HTTP MCP servers
//! (Tavily, Context7, DeepWiki, Exa, or any https:// MCP endpoint).
//!
//! Uses `curl` for HTTP so no TLS crate is needed.
//!
//! ```cargo
//! [package]
//! edition = "2024"
//! [dependencies]
//! serde_json = "1"
//! ```

#![forbid(unsafe_code)]
#![deny(warnings)]

use serde_json::{Value, json};
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const USER_AGENT: &str =
    "Mozilla/5.0 (compatible; Google-Agent; +https://developers.google.com/crawling/docs/crawlers-fetchers/google-agent)";
const PROTOCOL_VERSION: &str = "2025-03-26";

struct ServerSpec {
    url: String,
    extra_headers: Vec<(String, String)>,
}

const PRESETS: &[(&str, &str, Option<(&str, &str)>)] = &[
    (
        "tavily",
        "https://mcp.tavily.com/mcp/",
        Some(("X-Tavily-Access-Mode", "keyless")),
    ),
    ("context7", "https://mcp.context7.com/mcp", None),
    ("deepwiki", "https://mcp.deepwiki.com/mcp", None),
    ("exa", "https://mcp.exa.ai/mcp", None),
];

fn resolve_server(name: &str) -> Result<ServerSpec, String> {
    for &(preset, url, hdr) in PRESETS {
        if name == preset {
            let mut extra_headers = Vec::new();
            if let Some((k, v)) = hdr {
                extra_headers.push((k.to_string(), v.to_string()));
            }
            return Ok(ServerSpec {
                url: url.to_string(),
                extra_headers,
            });
        }
    }
    if name.starts_with("https://") && !name.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Ok(ServerSpec {
            url: name.to_string(),
            extra_headers: Vec::new(),
        });
    }
    Err(format!(
        "error: unknown server `{name}` (use tavily, context7, deepwiki, exa, or an https:// URL)"
    ))
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_private_temp_dir(prefix: &str) -> Result<TempDirGuard, String> {
    use std::io::ErrorKind;
    use std::os::unix::fs::DirBuilderExt;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let base = env::temp_dir();
    for attempt in 0..16u32 {
        let candidate = base.join(format!("{prefix}-{pid}-{nanos}-{attempt}"));
        match fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(TempDirGuard(candidate)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("error: failed to create private temp dir: {e}")),
        }
    }
    Err("error: could not allocate private temp dir".to_string())
}

struct HttpResult {
    status: u16,
    session_id: Option<String>,
    json: Value,
}

fn parse_mcp_body(raw: &str) -> Result<Value, String> {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw).trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed)
            .map_err(|e| format!("error: invalid JSON response: {e}"));
    }
    // Parse SSE (`data: ...`) lines; return the last JSON-RPC object with result/error.
    let mut last_json: Option<Value> = None;
    for line in trimmed.lines() {
        let line = line.trim();
        if let Some(data) = line.strip_prefix("data:") {
            let payload = data.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(payload) {
                last_json = Some(val);
            }
        }
    }
    last_json.ok_or_else(|| {
        let preview: String = trimmed.chars().take(240).collect();
        format!("error: could not parse MCP response: {preview}")
    })
}

fn extract_session_id(headers: &str) -> Option<String> {
    let mut found = None;
    for line in headers.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("mcp-session-id")
        {
            let val = v.trim();
            if !val.is_empty() {
                found = Some(val.to_string());
            }
        }
    }
    found
}

fn post_rpc(
    spec: &ServerSpec,
    session_id: Option<&str>,
    body: &Value,
) -> Result<HttpResult, String> {
    let temp_dir = create_private_temp_dir("remote-mcp")?;
    let hdr_path = temp_dir.0.join("hdr");
    let body_path = temp_dir.0.join("body");

    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--proto",
        "=https",
        "--tlsv1.2",
        "--max-time",
        "30",
        "-X",
        "POST",
        "-A",
        USER_AGENT,
        "-H",
        "Content-Type: application/json",
        "-H",
        "Accept: application/json, text/event-stream",
        "-D",
    ])
    .arg(&hdr_path)
    .arg("-o")
    .arg(&body_path)
    .args(["-w", "%{http_code}", "--data-binary", "@-"]);

    for (k, v) in &spec.extra_headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    if let Some(sid) = session_id {
        cmd.arg("-H").arg(format!("Mcp-Session-Id: {sid}"));
    }
    cmd.arg("--")
        .arg(&spec.url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("error: failed to spawn curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = serde_json::to_vec(body)
            .map_err(|e| format!("error: failed to serialize request: {e}"))?;
        stdin
            .write_all(&payload)
            .map_err(|e| format!("error: failed to write request body: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("error: curl wait failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("error: curl failed: {}", stderr.trim()));
    }

    let status_str = String::from_utf8_lossy(&output.stdout);
    let status: u16 = status_str.trim().parse().unwrap_or(0);
    let headers = fs::read_to_string(&hdr_path).unwrap_or_default();
    let raw_body = fs::read_to_string(&body_path).unwrap_or_default();
    let new_sid = extract_session_id(&headers);

    if !(200..300).contains(&status) {
        let preview: String = raw_body.trim().chars().take(300).collect();
        return Err(format!("error ({status}): {preview}"));
    }
    let json = parse_mcp_body(&raw_body)?;
    Ok(HttpResult {
        status,
        session_id: new_sid,
        json,
    })
}

fn init_session(spec: &ServerSpec) -> Result<Option<String>, String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "remote-mcp", "version": "0.1.0" }
        }
    });
    let res = post_rpc(spec, None, &req)?;
    if let Some(err) = res.json.get("error") {
        return Err(format!("error (initialize): {err}"));
    }
    if res.status == 0 {
        return Err("error: invalid HTTP status on initialize".to_string());
    }
    let sid = res.session_id;
    // Best-effort initialized notification; some stateless servers ignore or return 202/204.
    let notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let _ = post_rpc(spec, sid.as_deref(), &notif);
    Ok(sid)
}

fn list_tools(spec: &ServerSpec) -> Result<Vec<Value>, String> {
    let sid = init_session(spec)?;
    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });
    let res = post_rpc(spec, sid.as_deref(), &req)?;
    if let Some(err) = res.json.get("error") {
        return Err(format!("error (tools/list): {err}"));
    }
    let tools = res
        .json
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| format!("error: missing result.tools in response: {}", res.json))?;
    Ok(tools)
}

fn call_tool(spec: &ServerSpec, tool: &str, args: Value) -> Result<Value, String> {
    let sid = init_session(spec)?;
    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": args
        }
    });
    let res = post_rpc(spec, sid.as_deref(), &req)?;
    if let Some(err) = res.json.get("error") {
        return Err(format!("error (tools/call): {err}"));
    }
    res.json
        .get("result")
        .cloned()
        .ok_or_else(|| format!("error: missing result in response: {}", res.json))
}

fn usage() {
    eprintln!(
        "Usage:
  remote-mcp servers
  remote-mcp [--json] tools <server>
  remote-mcp schema <server> <tool>
  remote-mcp [--json] call <server> <tool> ['<json_args>']

Built-in servers: tavily, context7, deepwiki, exa (or any https:// MCP URL)"
    );
}

fn run() -> Result<(), String> {
    let mut as_json = false;
    let mut args: Vec<String> = Vec::new();
    for tok in env::args().skip(1) {
        if tok == "--json" {
            as_json = true;
        } else {
            args.push(tok);
        }
    }
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        usage();
        return Ok(());
    }

    match args[0].as_str() {
        "servers" => {
            for &(name, url, hdr) in PRESETS {
                let mode = hdr.map(|(k, v)| format!("{k}: {v}")).unwrap_or_else(|| "keyless".to_string());
                println!("{name}\t{url}\t({mode})");
            }
            Ok(())
        }
        "tools" => {
            let server = args.get(1).ok_or("error: missing <server>")?;
            let spec = resolve_server(server)?;
            let tools = list_tools(&spec)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&tools).unwrap_or_default()
                );
            } else {
                for t in &tools {
                    let name = t.get("name").and_then(Value::as_str).unwrap_or("");
                    let desc = t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim();
                    println!("{name}\t{desc}");
                }
            }
            Ok(())
        }
        "schema" => {
            let server = args.get(1).ok_or("error: missing <server>")?;
            let tool_name = args.get(2).ok_or("error: missing <tool>")?;
            let spec = resolve_server(server)?;
            let tools = list_tools(&spec)?;
            let found = tools
                .into_iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(tool_name.as_str()))
                .ok_or_else(|| format!("error: tool `{tool_name}` not found on `{server}`"))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&found).unwrap_or_default()
            );
            Ok(())
        }
        "call" => {
            let server = args.get(1).ok_or("error: missing <server>")?;
            let tool_name = args.get(2).ok_or("error: missing <tool>")?;
            let raw_args = args.get(3).map(String::as_str).unwrap_or("{}");
            let parsed: Value = serde_json::from_str(raw_args)
                .map_err(|e| format!("error: invalid json_args: {e}"))?;
            if !parsed.is_object() {
                return Err("error: json_args must be a JSON object".to_string());
            }
            let spec = resolve_server(server)?;
            let result = call_tool(&spec, tool_name, parsed)?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).unwrap_or_default()
                );
                if result.get("isError").and_then(Value::as_bool) == Some(true) {
                    return Err("error: MCP tool returned isError=true".to_string());
                }
                return Ok(());
            }
            if let Some(items) = result.get("content").and_then(Value::as_array) {
                let mut printed = false;
                for item in items {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        println!("{text}");
                        printed = true;
                    }
                }
                if !printed {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&result).unwrap_or_default()
                    );
                }
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).unwrap_or_default()
                );
            }
            if result.get("isError").and_then(Value::as_bool) == Some(true) {
                return Err("error: MCP tool returned isError=true".to_string());
            }
            Ok(())
        }
        other => Err(format!("error: unknown command `{other}`")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::from(1)
        }
    }
}
