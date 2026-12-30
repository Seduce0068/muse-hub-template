#!/usr/bin/env rust-script
//! Zero-dependency CLI wrapper for pc-bridge-gw (/cli/*).
//!
//! Rust port of `muse-hub/scripts/pc-cli` with the same subcommands, output
//! and exit codes. HTTP goes through `curl` so no TLS crate is needed, and the
//! bearer token is passed in a 0600 curl config file inside a 0700 temp dir
//! (never argv).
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
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DEFAULT_BASE_URL: &str = "https://pc-gw.example.invalid";
const USER_AGENT: &str = "pc-cli/1.1";
const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 64 * 1024;

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_private_temp_dir(prefix: &str) -> Result<TempDirGuard, String> {
    let nanos = monotonic_nanos();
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

fn validate_no_control_chars(label: &str, value: &str) -> Result<(), String> {
    if value.chars().any(|c| c.is_control()) {
        return Err(format!(
            "error: {label} contains invalid control characters"
        ));
    }
    Ok(())
}

fn is_loopback_host(authority: &str) -> bool {
    if authority.starts_with('[') {
        if let Some(end) = authority.find(']') {
            let host = &authority[1..end];
            let rest = &authority[end + 1..];
            let port_ok = rest.is_empty()
                || rest
                    .strip_prefix(':')
                    .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
            return port_ok && host == "::1";
        }
        return false;
    }
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            h
        }
        None => authority,
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

fn validate_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("error: PC_CLI_URL must not be empty".to_string());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("error: PC_CLI_URL contains invalid characters".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return Err(format!("error: invalid PC_CLI_URL `{raw}`"));
        }
        return Ok(trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if !is_loopback_host(authority) {
            return Err(format!(
                "error: refusing non-HTTPS PC_CLI_URL `{raw}` (http:// is only allowed for localhost/127.0.0.1/[::1])"
            ));
        }
        return Ok(trimmed.to_string());
    }
    Err(format!(
        "error: unsupported PC_CLI_URL scheme `{raw}` (expected https:// or loopback http://)"
    ))
}

fn curl_proto_args(url: &str) -> &'static [&'static str] {
    if url.starts_with("https://") {
        &["--proto", "=https", "--tlsv1.2"]
    } else {
        &["--proto", "=http"]
    }
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("error: cannot read response body: {e}")),
    };
    let mut buf = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("error: cannot read response body: {e}"))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("error: response exceeded {max_bytes} byte limit"));
    }
    Ok(buf)
}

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
    let first = *buf
        .get(*pos)
        .ok_or("invalid DER signature: truncated length")?;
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
        let b = *buf
            .get(*pos)
            .ok_or("invalid DER signature: truncated long length")?;
        *pos += 1;
        len = (len << 8) | (b as usize);
    }
    Ok(len)
}

fn read_der_int_32(buf: &[u8], pos: &mut usize) -> Result<[u8; 32], String> {
    let tag = *buf
        .get(*pos)
        .ok_or("invalid DER signature: missing INTEGER tag")?;
    if tag != 0x02 {
        return Err(format!(
            "invalid DER signature: expected 0x02, got 0x{tag:02x}"
        ));
    }
    *pos += 1;
    let len = read_der_len(buf, pos)?;
    let end = pos
        .checked_add(len)
        .ok_or("invalid DER signature: length overflow")?;
    let mut val = buf
        .get(*pos..end)
        .ok_or("invalid DER signature: truncated INTEGER")?;
    *pos = end;
    while val.len() > 32 && val.first() == Some(&0) {
        val = &val[1..];
    }
    if val.len() > 32 {
        return Err(format!(
            "invalid DER signature: integer too large ({})",
            val.len()
        ));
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

fn sign_es256_jwt(
    key_path: &Path,
    kid: &str,
    client_id: &str,
    audience: &str,
) -> Result<String, String> {
    let iat = now_secs();
    let exp = iat.saturating_add(60);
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

fn token_cache_dir() -> PathBuf {
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if runtime.is_dir() {
            return runtime.join("pc-cli");
        }
    }
    let user = env::var("USER").unwrap_or_else(|_| "user".to_string());
    let safe_user: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let safe_user = if safe_user.is_empty() {
        "user".to_string()
    } else {
        safe_user
    };
    home().join(".cache").join("pc-cli").join(safe_user)
}

fn ensure_private_dir(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() || (meta.mode() & 0o077) != 0 {
                return false;
            }
            true
        }
        Err(e) if e.kind() == ErrorKind::NotFound => fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)
            .is_ok(),
        Err(_) => false,
    }
}

fn token_cache_path() -> PathBuf {
    token_cache_dir().join("m2m-token.json")
}

fn read_cached_m2m_token_at(
    path: &Path,
    base_url: &str,
    client_id: &str,
    kid: &str,
    now: u64,
) -> Option<String> {
    let lmeta = fs::symlink_metadata(path).ok()?;
    if !lmeta.file_type().is_file() || (lmeta.mode() & 0o077) != 0 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file() || (fmeta.mode() & 0o077) != 0 {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_CACHE_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let doc: Value = serde_json::from_slice(&buf).ok()?;
    if doc["base_url"].as_str()? != base_url
        || doc["client_id"].as_str()? != client_id
        || doc["kid"].as_str()? != kid
    {
        return None;
    }
    let exp = doc["exp"].as_u64()?;
    if now.saturating_add(60) >= exp {
        return None;
    }
    doc["access_token"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control()))
        .map(String::from)
}

fn read_cached_m2m_token(base_url: &str, client_id: &str, kid: &str) -> Option<String> {
    read_cached_m2m_token_at(&token_cache_path(), base_url, client_id, kid, now_secs())
}

fn write_cached_m2m_token_at(
    path: &Path,
    base_url: &str,
    client_id: &str,
    kid: &str,
    token: &str,
    exp: u64,
) {
    let body = json!({
        "base_url": base_url,
        "client_id": client_id,
        "kid": kid,
        "access_token": token,
        "exp": exp,
    });
    let Some(parent) = path.parent() else {
        return;
    };
    if !ensure_private_dir(parent) {
        return;
    }
    let pid = std::process::id();
    let nanos = monotonic_nanos();
    for attempt in 0..8u32 {
        let tmp = parent.join(format!(".pc-cli-oauth-{pid}-{nanos}-{attempt}.tmp"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(mut f) => {
                if f.write_all(body.to_string().as_bytes()).is_err()
                    || fs::rename(&tmp, path).is_err()
                {
                    let _ = fs::remove_file(&tmp);
                }
                return;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return,
        }
    }
}

fn write_cached_m2m_token(base_url: &str, client_id: &str, kid: &str, token: &str, exp: u64) {
    write_cached_m2m_token_at(&token_cache_path(), base_url, client_id, kid, token, exp);
}

fn invalidate_cached_m2m_token() {
    let _ = fs::remove_file(token_cache_path());
}

fn exchange_private_key_jwt(base_url: &str, assertion: &str) -> Result<(String, u64), String> {
    let token_url = format!("{base_url}/token");
    validate_no_control_chars("token URL", &token_url)?;

    let temp_dir = create_private_temp_dir("pc-cli-tok")?;
    let cfg_path = temp_dir.0.join("req.curl");
    let body_path = temp_dir.0.join("resp.body");

    let config = format!(
        "url = \"{}\"\nheader = \"User-Agent: {USER_AGENT}\"\nheader = \"Accept: application/json\"\nheader = \"Content-Type: application/x-www-form-urlencoded\"\n",
        curl_escape(&token_url)
    );
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&cfg_path)
        .map_err(|err| format!("error: cannot write curl config: {err}"))?;
    file.write_all(config.as_bytes())
        .map_err(|err| format!("error: cannot write curl config: {err}"))?;

    // Pre-create the response body as 0600/create_new inside the 0700 temp dir.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&body_path)
        .map_err(|err| format!("error: cannot create token response file: {err}"))?;

    let form_body = format!(
        "grant_type=client_credentials&client_assertion_type={}&client_assertion={}",
        percent_encode("urn:ietf:params:oauth:client-assertion-type:jwt-bearer"),
        percent_encode(assertion)
    );

    let max_filesize = MAX_RESPONSE_BYTES.to_string();
    let mut child = Command::new("curl")
        .args([
            "-q",
            "-sS",
            "--connect-timeout",
            "15",
            "--max-time",
            "30",
            "--max-filesize",
            &max_filesize,
        ])
        .args(curl_proto_args(&token_url))
        .arg("-K")
        .arg(&cfg_path)
        .args(["-X", "POST", "--data-binary", "@-", "-o"])
        .arg(&body_path)
        .args(["-w", "%{http_code}"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("error: cannot run curl: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(form_body.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("error: curl token exchange failed: {err}"))?;

    if !output.status.success() {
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
    let raw = read_bounded_file(&body_path, MAX_RESPONSE_BYTES)?;
    let body: Value = serde_json::from_slice(&raw)
        .map_err(|_| format!("error: token endpoint returned non-JSON (HTTP {code})"))?;
    if code != 200 {
        let err_msg = body["error"].as_str().unwrap_or("token_exchange_failed");
        return Err(format!(
            "error: OAuth M2M token exchange failed (HTTP {code}: {err_msg})"
        ));
    }
    let access_token = body["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("error: token endpoint response missing access_token")?
        .to_string();
    validate_no_control_chars("access_token", &access_token)?;
    let expires_in = body["expires_in"].as_u64().unwrap_or(900);
    Ok((access_token, now_secs().saturating_add(expires_in)))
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
    [default_m2m_key_file(), alt_m2m_key_file()]
        .into_iter()
        .find(|def| def.is_file())
}

struct M2mContext {
    base_url: String,
    client_id: String,
    kid: String,
    key_path: PathBuf,
}

struct ResolvedAuth {
    token: String,
    /// Present only when `token` was served from the local M2M cache and can be
    /// refreshed once on HTTP 401.
    cached_m2m: Option<M2mContext>,
}

fn mint_m2m_token(ctx: &M2mContext) -> Result<String, String> {
    let assertion = sign_es256_jwt(&ctx.key_path, &ctx.kid, &ctx.client_id, &ctx.base_url)?;
    let (access_token, exp) = exchange_private_key_jwt(&ctx.base_url, &assertion)?;
    write_cached_m2m_token(&ctx.base_url, &ctx.client_id, &ctx.kid, &access_token, exp);
    Ok(access_token)
}

fn resolve_token(base_url: &str) -> Result<ResolvedAuth, String> {
    if let Some(key_path) = resolve_m2m_key_path() {
        let client_id =
            read_m2m_setting("PC_CLI_M2M_CLIENT_ID").unwrap_or_else(|| "pc-cli-vm".to_string());
        let kid = read_m2m_setting("PC_CLI_M2M_KID").unwrap_or_else(|| "vm-1".to_string());
        let ctx = M2mContext {
            base_url: base_url.to_string(),
            client_id,
            kid,
            key_path,
        };
        if let Some(cached) = read_cached_m2m_token(&ctx.base_url, &ctx.client_id, &ctx.kid) {
            return Ok(ResolvedAuth {
                token: cached,
                cached_m2m: Some(ctx),
            });
        }
        let access_token = mint_m2m_token(&ctx)?;
        return Ok(ResolvedAuth {
            token: access_token,
            cached_m2m: None,
        });
    }

    if let Ok(token) = env::var("PC_CLI_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            validate_no_control_chars("PC_CLI_TOKEN", token)?;
            return Ok(ResolvedAuth {
                token: token.to_string(),
                cached_m2m: None,
            });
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
                    validate_no_control_chars("CLI_TOKEN", value)?;
                    return Ok(ResolvedAuth {
                        token: value.to_string(),
                        cached_m2m: None,
                    });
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

fn curl_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn http_json(
    method: &str,
    url: &str,
    token: &str,
    payload: Option<&Value>,
) -> Result<Response, String> {
    validate_no_control_chars("request URL", url)?;
    validate_no_control_chars("bearer token", token)?;

    let temp_dir = create_private_temp_dir("pc-cli")?;
    let cfg_path = temp_dir.0.join("req.curl");
    let body_path = temp_dir.0.join("resp.body");

    let mut config = format!("url = \"{}\"\n", curl_escape(url));
    config.push_str(&format!(
        "header = \"Authorization: Bearer {}\"\n",
        curl_escape(token)
    ));
    config.push_str(&format!("header = \"User-Agent: {USER_AGENT}\"\n"));
    config.push_str("header = \"Accept: application/json\"\n");
    if payload.is_some() {
        config.push_str("header = \"Content-Type: application/json\"\n");
    }

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&cfg_path)
        .map_err(|err| format!("error: cannot write curl config: {err}"))?;
    file.write_all(config.as_bytes())
        .map_err(|err| format!("error: cannot write curl config: {err}"))?;

    // Pre-create response body as 0600 inside the 0700 temp dir so sensitive
    // tool outputs (e.g. `pc-cli read`) are never world-readable.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&body_path)
        .map_err(|err| format!("error: cannot create response body file: {err}"))?;

    let max_filesize = MAX_RESPONSE_BYTES.to_string();
    let mut cmd = Command::new("curl");
    cmd.args([
        "-q",
        "-sS",
        "--connect-timeout",
        "15",
        "--max-time",
        "110",
        "--max-filesize",
        &max_filesize,
    ])
    .args(curl_proto_args(url))
    .arg("-K")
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
        .map_err(|err| format!("error: cannot run curl: {err}"))?;
    if let Some(payload) = payload
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(payload.to_string().as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("error: curl failed: {err}"))?;

    if !output.status.success() {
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
    let raw = read_bounded_file(&body_path, MAX_RESPONSE_BYTES)?;
    let body = if raw.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&raw)
            .unwrap_or_else(|_| json!({"error": String::from_utf8_lossy(&raw).to_string()}))
    };
    Ok(Response { code, body })
}

fn http_json_with_auth(
    method: &str,
    url: &str,
    auth: &ResolvedAuth,
    payload: Option<&Value>,
) -> Result<Response, String> {
    let response = http_json(method, url, &auth.token, payload)?;
    if response.code == 401
        && let Some(ctx) = &auth.cached_m2m
    {
        invalidate_cached_m2m_token();
        let fresh_token = mint_m2m_token(ctx)?;
        return http_json(method, url, &fresh_token, payload);
    }
    Ok(response)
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
    Help,
    Tools,
    Tool(String, Value),
    Call(String, Value),
}

fn usage() {
    eprintln!(
        "Usage:
  pc-cli [--json] tools
  pc-cli [--json] status | phone-status
  pc-cli [--json] phone-files [Download|Documents]
  pc-cli [--json] phone-notify <title> <body>
  pc-cli [--json] notify <title> <body>
  pc-cli [--json] ls [path]
  pc-cli [--json] read <path>
  pc-cli [--json] git-status <repo_path>
  pc-cli [--json] git-diff <repo_path>
  pc-cli [--json] ask <prompt>
  pc-cli [--json] hub-state [1..=100]
  pc-cli [--json] hub-search <query> [1..=20]
  pc-cli [--json] call <tool> ['<json_args>']"
    );
}

fn parse_args(args: &[String]) -> Result<Cmd, String> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err("error: a subcommand is required (use --help for usage)".to_string());
    };
    if matches!(command, "-h" | "--help") {
        return Ok(Cmd::Help);
    }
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
                    return Err(format!(
                        "error: invalid dir `{dir}` (expected Download or Documents)"
                    ));
                }
                payload["dir"] = json!(dir);
            }
            Ok(Cmd::Tool("phone.list_files".to_string(), payload))
        }
        "phone-notify" | "notify" => {
            need(2)?;
            let tool = if command == "notify" {
                "pc.notify"
            } else {
                "phone.notify"
            };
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
            Ok(Cmd::Tool(
                "pc.read_file".to_string(),
                json!({"path": rest[0]}),
            ))
        }
        "git-status" => {
            need(1)?;
            Ok(Cmd::Tool(
                "pc.git_status".to_string(),
                json!({"repo_path": rest[0]}),
            ))
        }
        "git-diff" => {
            need(1)?;
            Ok(Cmd::Tool(
                "pc.git_diff".to_string(),
                json!({"repo_path": rest[0]}),
            ))
        }
        "ask" => {
            need(1)?;
            Ok(Cmd::Tool(
                "pc.dsh_ask".to_string(),
                json!({"prompt": rest[0]}),
            ))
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
        Ok(Cmd::Help) => {
            usage();
            return std::process::ExitCode::SUCCESS;
        }
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!("{err}");
            return std::process::ExitCode::from(2);
        }
    };
    let raw_url = env::var("PC_CLI_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string());
    let base_url = match validate_base_url(&raw_url) {
        Ok(url) => url,
        Err(err) => {
            eprintln!("{err}");
            return std::process::ExitCode::from(2);
        }
    };
    let auth = match resolve_token(&base_url) {
        Ok(auth) => auth,
        Err(err) => {
            eprintln!("{err}");
            return std::process::ExitCode::from(2);
        }
    };

    if let Cmd::Tools = cmd {
        return match http_json_with_auth("GET", &format!("{base_url}/cli/tools"), &auth, None) {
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
        Cmd::Help | Cmd::Tools => unreachable!(),
    };
    let response = match http_json_with_auth("POST", &url, &auth, Some(&payload)) {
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
        let message = response
            .body
            .get("text")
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
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn validate_base_url_enforces_https_or_loopback() {
        assert_eq!(
            validate_base_url("https://pc-gw.example.invalid/").unwrap(),
            "https://pc-gw.example.invalid"
        );
        assert_eq!(
            validate_base_url("http://127.0.0.1:8787/").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_base_url("http://[::1]:8787").unwrap(),
            "http://[::1]:8787"
        );
        assert!(validate_base_url("http://example.com").is_err());
        assert!(validate_base_url("https://user:pass@example.com").is_err());
        assert!(validate_base_url("https://example.com/a\nb").is_err());
        assert!(validate_base_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn read_cached_m2m_token_rejects_permissive_or_expired_files() {
        let dir = create_private_temp_dir("pc-cli-test").unwrap();
        let cache = dir.0.join("cache.json");
        write_cached_m2m_token_at(
            &cache,
            "https://gw.example",
            "cid",
            "kid1",
            "tok123",
            10_000,
        );

        // Valid 0600 cache well before expiry
        assert_eq!(
            read_cached_m2m_token_at(&cache, "https://gw.example", "cid", "kid1", 9_000).as_deref(),
            Some("tok123")
        );
        // Within 60s expiry skew window -> miss
        assert!(
            read_cached_m2m_token_at(&cache, "https://gw.example", "cid", "kid1", 9_940).is_none()
        );
        // Mismatched kid -> miss
        assert!(
            read_cached_m2m_token_at(&cache, "https://gw.example", "cid", "kid2", 9_000).is_none()
        );

        // Permissive mode (0644) -> fail-closed reject
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            read_cached_m2m_token_at(&cache, "https://gw.example", "cid", "kid1", 9_000).is_none()
        );
    }

    #[test]
    fn der_ecdsa_to_p1363_handles_leading_zero_and_rejects_malformed() {
        // Minimal valid DER SEQUENCE with r = 0x00 || 32 bytes, s = 1 byte
        let mut der = vec![0x30, 38, 0x02, 33, 0x00];
        der.extend_from_slice(&[0xab; 32]);
        der.extend_from_slice(&[0x02, 1, 0x07]);
        let raw = der_ecdsa_to_p1363(&der).expect("valid DER");
        assert_eq!(&raw[..32], &[0xab; 32]);
        assert_eq!(raw[63], 0x07);
        assert!(raw[32..63].iter().all(|&b| b == 0));

        assert!(der_ecdsa_to_p1363(&[0x31, 0x00]).is_err());
        assert!(der_ecdsa_to_p1363(&[0x30, 0x10, 0x02]).is_err());
    }

    #[test]
    fn parse_args_handles_help_and_bounds() {
        assert!(matches!(parse_args(&["--help".into()]), Ok(Cmd::Help)));
        assert!(matches!(parse_args(&["-h".into()]), Ok(Cmd::Help)));
        assert!(parse_args(&["hub-state".into(), "0".into()]).is_err());
        assert!(parse_args(&["hub-state".into(), "101".into()]).is_err());
        assert!(parse_args(&["hub-state".into(), "10".into()]).is_ok());
        assert!(parse_args(&["hub-search".into(), "q".into(), "21".into()]).is_err());
        assert!(parse_args(&["call".into(), "pc.status".into(), "[]".into()]).is_err());
    }

    #[test]
    fn ensure_private_dir_creates_0700_and_rejects_bad_modes() {
        let dir = create_private_temp_dir("pc-cli-test").unwrap();
        let target = dir.0.join("cache-dir");
        assert!(ensure_private_dir(&target));
        let meta = fs::symlink_metadata(&target).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);

        // Existing good dir is accepted.
        assert!(ensure_private_dir(&target));

        // Permissive dir is rejected.
        let bad = dir.0.join("bad-dir");
        fs::DirBuilder::new().mode(0o755).create(&bad).unwrap();
        assert!(!ensure_private_dir(&bad));
    }
}
