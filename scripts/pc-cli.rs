#!/usr/bin/env rust-script
//! Zero-dependency CLI wrapper for pc-bridge-gw (/cli/*).
//!
//! Rust port of `muse-hub/scripts/pc-cli` with the same subcommands, output
//! and exit codes. HTTP goes through `curl` so no TLS crate is needed, and the
//! bearer token is passed in a 0600 curl config file (never argv).
//!
//! Authentication priority:
//! 1. SEP-1046 OAuth 2.1 `client_credentials` + RFC 7523 `private_key_jwt` (ES256)
//!    when `PC_CLI_M2M_KEY_FILE` is set or `~/.config/cloudflare/pc-cli-m2m.pem` exists.
//! 2. Legacy static `PC_CLI_TOKEN` env var or `~/.config/cloudflare/pc-bridge-cli.env` (`CLI_TOKEN=`).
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
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DEFAULT_BASE_URL: &str = "https://pc-gw.example.invalid";
const USER_AGENT: &str = "pc-cli/1.1";

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn env_file() -> PathBuf {
    home().join(".config/cloudflare/pc-bridge-cli.env")
}

fn default_m2m_key_file() -> PathBuf {
    home().join(".config/cloudflare/pc-cli-m2m.pem")
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn monotonic_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
    }
    out
}

fn read_der_len(buf: &[u8], pos: &mut usize) -> Result<usize, String> {
    let first = *buf.get(*pos).ok_or("invalid DER signature: truncated length")?;
    *pos += 1;
    if first < 0x80 {
        return Ok(first as usize);
    }
    let num_bytes = (first & 0x7f) as usize;
    if num_bytes == 0 || num_bytes > 2 {
        return Err("invalid DER signature: unsupported length encoding".to_string());
    }
    let mut len = 0usize;
    for _ in 0..num_bytes {
        let b = *buf.get(*pos).ok_or("invalid DER signature: truncated long length")?;
        *pos += 1;
        len = (len << 8) | (b as usize);
    }
    Ok(len)
}

fn read_der_int_32(buf: &[u8], pos: &mut usize) -> Result<[u8; 32], String> {
    let tag = *buf.get(*pos).ok_or("invalid DER signature: missing INTEGER tag")?;
    if tag != 0x02 {
        return Err(format!("invalid DER signature: expected 0x02, got 0x{tag:02x}"));
    }
    *pos += 1;
    let len = read_der_len(buf, pos)?;
    let end = pos.checked_add(len).ok_or("invalid DER signature: length overflow")?;
    let mut val = buf
        .get(*pos..end)
        .ok_or("invalid DER signature: truncated INTEGER")?;
    *pos = end;
    while val.len() > 32 && val.first() == Some(&0) {
        val = &val[1..];
    }
    if val.len() > 32 {
        return Err(format!("invalid DER signature: integer too large ({})", val.len()));
    }
    let mut out = [0u8; 32];
    out[32 - val.len()..].copy_from_slice(val);
    Ok(out)
}

fn der_ecdsa_to_p1363(der: &[u8]) -> Result<[u8; 64], String> {
    let mut pos = 0usize;
    if der.first() != Some(&0x30) {
        return Err("invalid DER signature: missing SEQUENCE tag".to_string());
    }
    pos += 1;
    let seq_len = read_der_len(der, &mut pos)?;
    if pos + seq_len > der.len() {
        return Err("invalid DER signature: SEQUENCE length exceeds buffer".to_string());
    }
    let r = read_der_int_32(der, &mut pos)?;
    let s = read_der_int_32(der, &mut pos)?;
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&r);
    out[32..].copy_from_slice(&s);
    Ok(out)
}

fn sign_es256_jwt(key_path: &Path, kid: &str, client_id: &str, audience: &str) -> Result<String, String> {
    let iat = now_secs();
    let exp = iat + 60;
    let jti = format!("pc-{}-{:x}", std::process::id(), monotonic_nanos());
    let header = json!({ "alg": "ES256", "typ": "JWT", "kid": kid });
    let payload = json!({
        "iss": client_id,
        "sub": client_id,
        "aud": audience,
        "iat": iat,
        "exp": exp,
        "jti": jti,
    });
    let hdr_b64 = base64url_encode(header.to_string().as_bytes());
    let pay_b64 = base64url_encode(payload.to_string().as_bytes());
    let signing_input = format!("{hdr_b64}.{pay_b64}");

    let mut child = Command::new("openssl")
        .args(["dgst", "-sha256", "-sign"])
        .arg(key_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("error: cannot run openssl: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(signing_input.as_bytes())
            .map_err(|err| format!("error: failed writing to openssl stdin: {err}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("error: openssl failed: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "error: openssl ES256 sign failed: {}",
            stderr.lines().next().unwrap_or("unknown error")
        ));
    }
    let raw_sig = der_ecdsa_to_p1363(&output.stdout)?;
    let sig_b64 = base64url_encode(&raw_sig);
    Ok(format!("{signing_input}.{sig_b64}"))
}

fn token_cache_path() -> PathBuf {
    let base = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(env::temp_dir);
    let user = env::var("USER").unwrap_or_else(|_| "user".to_string());
    let safe_user: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    base.join(format!("pc-cli-oauth-{safe_user}.json"))
}

fn read_cached_m2m_token(base_url: &str, client_id: &str, kid: &str) -> Option<String> {
    let raw = fs::read_to_string(token_cache_path()).ok()?;
    let doc: Value = serde_json::from_str(&raw).ok()?;
    if doc["base_url"].as_str()? != base_url
        || doc["client_id"].as_str()? != client_id
        || doc["kid"].as_str()? != kid
    {
        return None;
    }
    let exp = doc["exp"].as_u64()?;
    if now_secs() + 60 >= exp {
        return None;
    }
    doc["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn write_cached_m2m_token(base_url: &str, client_id: &str, kid: &str, token: &str, exp: u64) {
    let path = token_cache_path();
    let _ = fs::remove_file(&path);
    let body = json!({
        "base_url": base_url,
        "client_id": client_id,
        "kid": kid,
        "access_token": token,
        "exp": exp,
    });
    if let Ok(mut f) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        let _ = f.write_all(body.to_string().as_bytes());
    }
}

fn exchange_private_key_jwt(base_url: &str, assertion: &str) -> Result<(String, u64), String> {
    let dir = env::temp_dir();
    let unique = format!("pc-cli-tok-{}-{}", std::process::id(), monotonic_nanos());
    let cfg_path = dir.join(format!("{unique}.curl"));
    let body_path = dir.join(format!("{unique}.body"));

    let token_url = format!("{base_url}/token");
    let token_url_escaped = curl_escape(&token_url)?;
    let config = format!(
        "url = \"{}\"\nheader = \"User-Agent: {USER_AGENT}\"\nheader = \"Accept: application/json\"\nheader = \"Content-Type: application/x-www-form-urlencoded\"\n",
        token_url_escaped
    );
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&cfg_path)
        .map_err(|err| format!("error: cannot write curl config: {err}"))?;
    file.write_all(config.as_bytes())
        .map_err(|err| format!("error: cannot write curl config: {err}"))?;

    // Pre-create the response body as 0600/create_new: curl -o truncates an
    // existing file without changing its mode, whereas a curl-created file
    // would fall back to the umask default (e.g. 0664) in the shared temp dir
    // and expose the access_token in the response to other local users.
    if let Err(err) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&body_path)
    {
        let _ = fs::remove_file(&cfg_path);
        return Err(format!("error: cannot create token response file: {err}"));
    }

    let form_body = format!(
        "grant_type=client_credentials&client_assertion_type={}&client_assertion={}",
        percent_encode("urn:ietf:params:oauth:client-assertion-type:jwt-bearer"),
        percent_encode(assertion)
    );

    let mut child = match Command::new("curl")
        .args(["-q", "-sS", "--max-time", "30", "-K"])
        .arg(&cfg_path)
        .args(["-X", "POST", "--data-binary", "@-", "-o"])
        .arg(&body_path)
        .args(["-w", "%{http_code}"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::remove_file(&cfg_path);
            let _ = fs::remove_file(&body_path);
            return Err(format!("error: cannot run curl: {err}"));
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(form_body.as_bytes());
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(err) => {
            let _ = fs::remove_file(&cfg_path);
            let _ = fs::remove_file(&body_path);
            return Err(format!("error: curl token exchange failed: {err}"));
        }
    };
    let _ = fs::remove_file(&cfg_path);

    if !output.status.success() {
        let _ = fs::remove_file(&body_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "error: token exchange request failed: {}",
            stderr.lines().next().unwrap_or("curl error")
        ));
    }
    let code: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    let raw = fs::read(&body_path).unwrap_or_default();
    let _ = fs::remove_file(&body_path);
    let body: Value = serde_json::from_slice(&raw)
        .map_err(|_| format!("error: token endpoint returned non-JSON (HTTP {code})"))?;
    if code != 200 {
        let err_msg = body["error"].as_str().unwrap_or("token_exchange_failed");
        return Err(format!("error: OAuth M2M token exchange failed (HTTP {code}: {err_msg})"));
    }
    let access_token = body["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("error: token endpoint response missing access_token")?
        .to_string();
    let expires_in = body["expires_in"].as_u64().unwrap_or(900);
    Ok((access_token, now_secs() + expires_in))
}

fn read_env_file_key(path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let prefix = format!("{}=", key);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(value) = line.strip_prefix(&prefix) {
            let value = value.trim().trim_matches(|c| c == '\'' || c == '"');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn m2m_env_file() -> PathBuf {
    home().join(".config/pc-cli/m2m.env")
}

fn alt_m2m_key_file() -> PathBuf {
    home().join(".config/pc-cli/m2m.pem")
}

fn read_m2m_setting(key: &str) -> Option<String> {
    if let Ok(val) = env::var(key) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    for file in [m2m_env_file(), env_file()] {
        if let Some(val) = read_env_file_key(&file, key) {
            return Some(val);
        }
    }
    None
}

fn resolve_m2m_key_path() -> Option<PathBuf> {
    if let Some(val) = read_m2m_setting("PC_CLI_M2M_KEY_FILE") {
        return Some(PathBuf::from(val));
    }
    for def in [default_m2m_key_file(), alt_m2m_key_file()] {
        if def.is_file() {
            return Some(def);
        }
    }
    None
}

fn resolve_token(base_url: &str) -> Result<String, String> {
    if let Some(key_path) = resolve_m2m_key_path() {
        let client_id = read_m2m_setting("PC_CLI_M2M_CLIENT_ID")
            .unwrap_or_else(|| "pc-cli-vm".to_string());
        let kid = read_m2m_setting("PC_CLI_M2M_KID")
            .unwrap_or_else(|| "vm-1".to_string());
        if let Some(cached) = read_cached_m2m_token(base_url, &client_id, &kid) {
            return Ok(cached);
        }
        let assertion = sign_es256_jwt(&key_path, &kid, &client_id, base_url)?;
        let (access_token, exp) = exchange_private_key_jwt(base_url, &assertion)?;
        write_cached_m2m_token(base_url, &client_id, &kid, &access_token, exp);
        return Ok(access_token);
    }

    if let Ok(token) = env::var("PC_CLI_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            return Ok(token.to_string());
        }
    }
    if let Ok(text) = fs::read_to_string(env_file()) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(value) = line.strip_prefix("CLI_TOKEN=") {
                let value = value.trim().trim_matches(|c| c == '\'' || c == '"');
                if !value.is_empty() {
                    return Ok(value.to_string());
                }
            }
        }
    }
    Err(format!(
        "error: auth not configured (set PC_CLI_M2M_KEY_FILE / {}, or legacy PC_CLI_TOKEN / {})",
        default_m2m_key_file().display(),
        env_file().display()
    ))
}

struct Response {
    code: u16,
    body: Value,
}

fn curl_escape(value: &str) -> Result<String, String> {
    if value.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Err(
            "error: value contains control characters; refusing to write curl config"
                .to_string(),
        );
    }
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn http_json(
    method: &str,
    url: &str,
    token: &str,
    payload: Option<&Value>,
) -> Result<Response, String> {
    let dir = env::temp_dir();
    let unique = format!("pc-cli-{}-{}", std::process::id(), monotonic_nanos());
    let cfg_path = dir.join(format!("{unique}.curl"));
    let body_path = dir.join(format!("{unique}.body"));

    let url_escaped = curl_escape(url)?;
    let mut config = format!("url = \"{}\"\n", url_escaped);
    config.push_str(&format!(
        "header = \"Authorization: Bearer {}\"\n",
        curl_escape(token)?
    ));
    config.push_str(&format!("header = \"User-Agent: {USER_AGENT}\"\n"));
    config.push_str("header = \"Accept: application/json\"\n");
    if payload.is_some() {
        config.push_str("header = \"Content-Type: application/json\"\n");
    }

    let write_cfg = || -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cfg_path)?;
        file.write_all(config.as_bytes())
    };
    if let Err(err) = write_cfg() {
        return Err(format!("error: cannot write curl config: {err}"));
    }

    // Pre-create the response body as 0600/create_new (same as the token
    // path): curl -o would otherwise create it with umask-default
    // permissions in the shared temp dir, exposing API responses to other
    // local users and following a pre-planted symlink.
    if let Err(err) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&body_path)
    {
        let _ = fs::remove_file(&cfg_path);
        return Err(format!("error: cannot create response file: {err}"));
    }

    let mut cmd = Command::new("curl");
    cmd.args(["-q", "-sS", "--max-time", "110", "-K"])
        .arg(&cfg_path)
        .arg("-o")
        .arg(&body_path)
        .arg("-w")
        .arg("%{http_code}");
    if payload.is_some() {
        cmd.args(["-X", method, "--data-binary", "@-"]);
    }

    let mut child = cmd
        .stdin(if payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            let _ = fs::remove_file(&cfg_path);
            let _ = fs::remove_file(&body_path);
            format!("error: cannot run curl: {err}")
        })?;
    if let Some(payload) = payload
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(payload.to_string().as_bytes());
    }
    let output = child.wait_with_output().map_err(|err| {
        let _ = fs::remove_file(&cfg_path);
        let _ = fs::remove_file(&body_path);
        format!("error: curl failed: {err}")
    })?;
    let _ = fs::remove_file(&cfg_path);

    if !output.status.success() {
        let _ = fs::remove_file(&body_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "error: request failed: {}",
            stderr.lines().next().unwrap_or("curl error")
        ));
    }
    let code: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    let raw = fs::read(&body_path).unwrap_or_default();
    let _ = fs::remove_file(&body_path);
    let body = if raw.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&raw).unwrap_or_else(|_| {
            json!({"error": String::from_utf8_lossy(&raw).to_string()})
        })
    };
    Ok(Response { code, body })
}

fn percent_encode(tool: &str) -> String {
    let mut out = String::new();
    for byte in tool.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

enum Cmd {
    Tools,
    Tool(String, Value),
    Call(String, Value),
}

fn parse_args(args: &[String]) -> Result<Cmd, String> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err("error: a subcommand is required".to_string());
    };
    let rest = &args[1..];
    let need = |n: usize| -> Result<(), String> {
        if rest.len() < n {
            Err(format!("error: `{command}` requires {n} argument(s)"))
        } else {
            Ok(())
        }
    };
    match command {
        "tools" => Ok(Cmd::Tools),
        "status" => Ok(Cmd::Tool("pc.system_status".to_string(), json!({}))),
        "phone-status" => Ok(Cmd::Tool("phone.status".to_string(), json!({}))),
        "phone-files" => {
            let mut payload = json!({});
            if let Some(dir) = rest.first() {
                if dir != "Download" && dir != "Documents" {
                    return Err(format!("error: invalid dir `{dir}` (expected Download or Documents)"));
                }
                payload["dir"] = json!(dir);
            }
            Ok(Cmd::Tool("phone.list_files".to_string(), payload))
        }
        "phone-notify" | "notify" => {
            need(2)?;
            let tool = if command == "notify" { "pc.notify" } else { "phone.notify" };
            Ok(Cmd::Tool(
                tool.to_string(),
                json!({"title": rest[0], "body": rest[1]}),
            ))
        }
        "ls" => {
            let mut payload = json!({});
            if let Some(path) = rest.first() {
                payload["path"] = json!(path);
            }
            Ok(Cmd::Tool("pc.list_dir".to_string(), payload))
        }
        "read" => {
            need(1)?;
            Ok(Cmd::Tool("pc.read_file".to_string(), json!({"path": rest[0]})))
        }
        "git-status" => {
            need(1)?;
            Ok(Cmd::Tool("pc.git_status".to_string(), json!({"repo_path": rest[0]})))
        }
        "git-diff" => {
            need(1)?;
            Ok(Cmd::Tool("pc.git_diff".to_string(), json!({"repo_path": rest[0]})))
        }
        "ask" => {
            need(1)?;
            Ok(Cmd::Tool("pc.dsh_ask".to_string(), json!({"prompt": rest[0]})))
        }
        "hub-state" => {
            let mut payload = json!({});
            if let Some(raw_limit) = rest.first() {
                let limit: u64 = raw_limit
                    .parse()
                    .ok()
                    .filter(|n| (1..=100).contains(n))
                    .ok_or_else(|| {
                        format!("error: invalid limit `{raw_limit}` (expected integer 1..=100)")
                    })?;
                payload["limit"] = json!(limit);
            }
            Ok(Cmd::Tool("hub.get_state".to_string(), payload))
        }
        "hub-search" => {
            need(1)?;
            let mut payload = json!({"query": rest[0]});
            if let Some(raw_limit) = rest.get(1) {
                let limit: u64 = raw_limit
                    .parse()
                    .ok()
                    .filter(|n| (1..=20).contains(n))
                    .ok_or_else(|| {
                        format!("error: invalid limit `{raw_limit}` (expected integer 1..=20)")
                    })?;
                payload["limit"] = json!(limit);
            }
            Ok(Cmd::Tool("hub.memory_search".to_string(), payload))
        }
        "call" => {
            need(1)?;
            let raw = rest.get(1).map(String::as_str).unwrap_or("{}");
            let parsed: Value = serde_json::from_str(raw)
                .map_err(|err| format!("error: invalid json_args: {err}"))?;
            if !parsed.is_object() {
                return Err("error: json_args must be a JSON object".to_string());
            }
            Ok(Cmd::Call(rest[0].clone(), parsed))
        }
        other => Err(format!("error: unknown command {other}")),
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn main() -> std::process::ExitCode {
    let mut as_json = false;
    let mut args: Vec<String> = Vec::new();
    for token in env::args().skip(1) {
        if token == "--json" {
            as_json = true;
        } else {
            args.push(token);
        }
    }
    let cmd = match parse_args(&args) {
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!("{err}");
            return std::process::ExitCode::from(2);
        }
    };
    let base_url = env::var("PC_CLI_URL")
        .unwrap_or_else(|_| DEFAULT_BASE_URL.to_string())
        .trim_end_matches('/')
        .to_string();
    let token = match resolve_token(&base_url) {
        Ok(token) => token,
        Err(err) => {
            eprintln!("{err}");
            return std::process::ExitCode::from(2);
        }
    };

    if let Cmd::Tools = cmd {
        return match http_json("GET", &format!("{base_url}/cli/tools"), &token, None) {
            Ok(response) if response.code == 200 => {
                if as_json {
                    println!("{}", pretty(&response.body));
                } else {
                    for tool in response.body["tools"].as_array().into_iter().flatten() {
                        println!(
                            "{}\t{}",
                            tool["name"].as_str().unwrap_or("-"),
                            tool["description"].as_str().unwrap_or("")
                        );
                    }
                }
                std::process::ExitCode::SUCCESS
            }
            Ok(response) => {
                if as_json {
                    println!("{}", pretty(&response.body));
                } else {
                    let message = response.body.get("error").unwrap_or(&response.body);
                    eprintln!("error ({}): {message}", response.code);
                }
                std::process::ExitCode::FAILURE
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::ExitCode::FAILURE
            }
        };
    }

    let (url, payload) = match &cmd {
        Cmd::Tool(name, payload) => (
            format!("{base_url}/cli/{}", percent_encode(name)),
            payload.clone(),
        ),
        Cmd::Call(name, arguments) => (
            format!("{base_url}/cli/call"),
            json!({"name": name, "arguments": arguments}),
        ),
        Cmd::Tools => unreachable!(),
    };
    let response = match http_json("POST", &url, &token, Some(&payload)) {
        Ok(response) => response,
        Err(err) => {
            eprintln!("{err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let ok = response.code == 200 && response.body["ok"].as_bool() == Some(true);
    if as_json {
        println!("{}", pretty(&response.body));
    } else if ok {
        let text = response.body["text"].as_str().unwrap_or("");
        if !text.is_empty() {
            println!("{text}");
        } else {
            println!("{}", pretty(&response.body["result"]));
        }
    } else {
        let message = response.body.get("text")
            .or_else(|| response.body.get("error"))
            .unwrap_or(&response.body);
        eprintln!("error ({}): {message}", response.code);
    }
    if ok {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::curl_escape;

    #[test]
    fn curl_escape_escapes_backslash_and_quote() {
        assert_eq!(curl_escape(r#"a"b\c"#).unwrap(), r#"a\"b\\c"#);
        assert_eq!(curl_escape("plain").unwrap(), "plain");
    }

    #[test]
    fn curl_escape_rejects_control_characters() {
        for bad in ["a\nb", "a\rb", "a\tb", "a\u{1}b", "a\u{7f}b"] {
            assert!(curl_escape(bad).is_err(), "{bad:?}");
        }
    }
}
