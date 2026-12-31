#![forbid(unsafe_code)]
#![deny(warnings)]

//! Deterministic fail-closed merge gate for cross-harness PR review.
//!
//! Enforces:
//! 1. PR is OPEN and not Draft
//! 2. PR body declares `Author-Harness: <harness>` and canonical(author) != canonical(reviewer)
//! 3. PR body declares `Review-Request: <expected>`
//! 4. All status checks in `statusCheckRollup` are completed and passing (non-empty unless `--allow-no-checks`)
//! 5. `mergeStateStatus` is `CLEAN` (or `HAS_HOOKS`)
//! 6. A PR comment or review contains structured LGTM proof bound to current `headRefOid`:
//!    - `Cross-Harness-Reviewer: <reviewer>`
//!    - `Cross-Harness-Verdict: LGTM`
//!    - `Reviewed-Commit: <sha-prefix-at-least-7-hex>` matching `headRefOid`
//! 7. Executes `gh pr merge --squash --delete-branch --match-head-commit <headRefOid>`

use std::collections::BTreeMap;
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::{Command, ExitCode};

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    fn as_object(&self) -> Option<&BTreeMap<String, Json>> {
        match self {
            Json::Object(m) => Some(m),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(a) => Some(a),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&Json> {
        self.as_object()?.get(key)
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn parse(mut self) -> Result<Json, String> {
        self.skip_ws();
        let val = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("trailing bytes at offset {}", self.pos));
        }
        Ok(val)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn parse_value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal(b"null", Json::Null),
            Some(b't') => self.parse_literal(b"true", Json::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", Json::Bool(false)),
            Some(b'"') => self.parse_string().map(Json::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(c) => Err(format!("unexpected byte 0x{c:02x} at offset {}", self.pos)),
            None => Err("unexpected EOF".to_string()),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], out: Json) -> Result<Json, String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(out)
        } else {
            Err(format!("invalid literal at offset {}", self.pos))
        }
    }

    fn parse_number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at offset {}", self.pos)),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid fraction at offset {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent at offset {}", self.pos));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|e| format!("utf8 error: {e}"))?;
        Ok(Json::Number(s.to_string()))
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let mut val: u16 = 0;
        for _ in 0..4 {
            let b = self.next_byte().ok_or("unexpected EOF in \\u escape")?;
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err(format!("invalid hex digit in \\u escape at {}", self.pos)),
            };
            val = (val << 4) | d;
        }
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.next_byte() != Some(b'"') {
            return Err(format!("expected '\"' at offset {}", self.pos));
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = self.next_byte().ok_or("unexpected EOF in escape")?;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.next_byte() != Some(b'\\') || self.next_byte() != Some(b'u') {
                                return Err("unpaired high surrogate".to_string());
                            }
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low surrogate".to_string());
                            }
                            let cp =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(cp).ok_or("invalid unicode scalar")?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(code as u32).ok_or("invalid unicode scalar")?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(format!("invalid escape '\\{}'", esc as char)),
                }
            } else if b < 0x20 {
                return Err(format!("unescaped control byte 0x{b:02x}"));
            } else {
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|e| format!("invalid utf8: {e}"))?;
                let ch = rest.chars().next().ok_or("unexpected EOF")?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_array(&mut self) -> Result<Json, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Json, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next_byte() != Some(b':') {
                return Err(format!("expected ':' at offset {}", self.pos));
            }
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(map));
                }
                _ => return Err(format!("expected ',' or '}}' at offset {}", self.pos)),
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Config {
    repo: String,
    pr: u64,
    reviewer: String,
    require_request: String,
    dry_run: bool,
    allow_no_checks: bool,
    delete_branch: bool,
    log_file: Option<String>,
    allowed_authors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GatePass {
    url: String,
    head_sha: String,
    author_harness: String,
    reviewer_harness: String,
    checks_count: usize,
}

fn canonical_harness(raw: &str) -> Option<&'static str> {
    let norm = raw.trim().to_ascii_lowercase();
    match norm.as_str() {
        "gemini" | "gemini-task" | "gemini-app" | "gemini-cli" | "google-gemini" => Some("gemini"),
        "dsh" | "dsh-headless" | "deepseek-harness" => Some("dsh"),
        "opencode" | "opencode-desktop" | "opencode-cli" => Some("opencode"),
        "agy" | "antigravity" | "antigravity-cli" => Some("agy"),
        "human" | "manual" => Some("human"),
        "bot" | "ci" | "github-actions" | "dependabot" | "renovate" => Some("bot"),
        "claude" | "claude-code" => Some("claude"),
        _ => None,
    }
}

fn validate_repo(repo: &str) -> Result<(), String> {
    if repo.starts_with('-') {
        return Err("invalid repo: must not start with '-'".to_string());
    }
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if parts.next().is_some() || owner.is_empty() || name.is_empty() {
        return Err(format!("invalid repo '{repo}': expected owner/repo"));
    }
    let valid_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if !owner.chars().all(valid_char) || !name.chars().all(valid_char) {
        return Err(format!("invalid characters in repo '{repo}'"));
    }
    Ok(())
}

fn is_hex_sha(s: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_fence_delim(trimmed: &str) -> Option<char> {
    let bytes = trimmed.as_bytes();
    let ch = *bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let count = bytes.iter().take_while(|b| **b == ch).count();
    if count >= 3 {
        Some(ch as char)
    } else {
        None
    }
}

/// Extract all line-level `Key: value` occurrences (case-insensitive key, trimmed).
/// Ignores fenced code blocks (```/~~~), indented code blocks, and `>` blockquotes.
fn extract_header_values(text: &str, key: &str) -> Vec<String> {
    let key_lower = key.to_ascii_lowercase();
    let mut values = Vec::new();
    let mut in_fence: Option<char> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(fence_ch) = in_fence {
            if let Some(delim) = is_fence_delim(trimmed) {
                if delim == fence_ch {
                    in_fence = None;
                }
            }
            continue;
        }
        if let Some(delim) = is_fence_delim(trimmed) {
            in_fence = Some(delim);
            continue;
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        if trimmed.starts_with('>') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().to_ascii_lowercase() == key_lower {
                let val = v.trim();
                if !val.is_empty() {
                    values.push(val.to_string());
                }
            }
        }
    }
    values
}

fn evaluate_pr(pr_json: &Json, cfg: &Config) -> Result<GatePass, Vec<String>> {
    let mut errors = Vec::new();

    let state = pr_json.get("state").and_then(Json::as_str).unwrap_or("");
    if state != "OPEN" {
        errors.push(format!("PR state is '{state}', expected 'OPEN'"));
    }

    let is_draft = pr_json
        .get("isDraft")
        .and_then(Json::as_bool)
        .unwrap_or(true);
    if is_draft {
        errors.push("PR is a Draft".to_string());
    }

    let head_sha = pr_json
        .get("headRefOid")
        .and_then(Json::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !is_hex_sha(&head_sha, 40, 40) {
        errors.push(format!("invalid headRefOid '{head_sha}'"));
    }

    let body = pr_json.get("body").and_then(Json::as_str).unwrap_or("");

    // 1. Author-Harness fail-closed check
    let author_vals = extract_header_values(body, "Author-Harness");
    let reviewer_canon = match canonical_harness(&cfg.reviewer) {
        Some(r) => r.to_string(),
        None => {
            errors.push(format!(
                "unknown reviewer harness '{}': must be a known canonical harness or alias",
                cfg.reviewer
            ));
            String::new()
        }
    };
    let mut author_canon = String::new();
    if author_vals.is_empty() {
        errors.push("missing 'Author-Harness:' declaration in PR body".to_string());
    } else {
        let mut parsed_authors = Vec::with_capacity(author_vals.len());
        let mut has_unknown = false;
        for raw in &author_vals {
            match canonical_harness(raw) {
                Some(c) => parsed_authors.push(c),
                None => {
                    has_unknown = true;
                    errors.push(format!(
                        "unknown or decorated 'Author-Harness:' value '{}': expected canonical token (dsh|agy|opencode|gemini|human|bot|claude)",
                        raw
                    ));
                }
            }
        }
        if !has_unknown {
            let first = parsed_authors[0];
            if parsed_authors.iter().any(|c| *c != first) {
                errors.push(format!(
                    "conflicting 'Author-Harness:' declarations: {:?}",
                    author_vals
                ));
            } else if !reviewer_canon.is_empty() && first == reviewer_canon {
                errors.push(format!(
                    "SELF_MERGE_BLOCKED: Author-Harness '{}' matches reviewer '{}'",
                    author_vals[0], cfg.reviewer
                ));
            } else {
                author_canon = first.to_string();
            }
        }
    }

    // 2. Review-Request check
    let req_vals = extract_header_values(body, "Review-Request");
    let req_expected = cfg.require_request.trim().to_ascii_lowercase();
    let has_request = req_vals.iter().any(|v| {
        v.split(',')
            .any(|item| item.trim().to_ascii_lowercase() == req_expected)
    });
    if !has_request {
        errors.push(format!(
            "missing 'Review-Request: {}' in PR body",
            cfg.require_request
        ));
    }

    // 3. Merge state check
    let merge_state = pr_json
        .get("mergeStateStatus")
        .and_then(Json::as_str)
        .unwrap_or("");
    if !matches!(merge_state, "CLEAN" | "HAS_HOOKS") {
        errors.push(format!(
            "mergeStateStatus is '{merge_state}', expected 'CLEAN' or 'HAS_HOOKS'"
        ));
    }

    // 4. CI statusCheckRollup check
    let checks = pr_json
        .get("statusCheckRollup")
        .and_then(Json::as_array)
        .unwrap_or(&[]);
    if checks.is_empty() && !cfg.allow_no_checks {
        errors.push(
            "statusCheckRollup is empty (pass --allow-no-checks only for repos without CI)"
                .to_string(),
        );
    }
    for (idx, item) in checks.iter().enumerate() {
        let typename = item.get("__typename").and_then(Json::as_str).unwrap_or("");
        match typename {
            "CheckRun" => {
                let name = item.get("name").and_then(Json::as_str).unwrap_or("unknown");
                let status = item.get("status").and_then(Json::as_str).unwrap_or("");
                let conclusion = item.get("conclusion").and_then(Json::as_str).unwrap_or("");
                if status != "COMPLETED" {
                    errors.push(format!(
                        "CheckRun '{name}' is not completed (status={status})"
                    ));
                } else if !matches!(conclusion, "SUCCESS" | "NEUTRAL" | "SKIPPED") {
                    errors.push(format!(
                        "CheckRun '{name}' failed (conclusion={conclusion})"
                    ));
                }
            }
            "StatusContext" => {
                let ctx = item
                    .get("context")
                    .and_then(Json::as_str)
                    .unwrap_or("unknown");
                let st = item.get("state").and_then(Json::as_str).unwrap_or("");
                if st != "SUCCESS" {
                    errors.push(format!("StatusContext '{ctx}' not passing (state={st})"));
                }
            }
            other => {
                errors.push(format!(
                    "unrecognized statusCheckRollup item #{idx} (__typename='{other}')"
                ));
            }
        }
    }

    // 5. Structured LGTM proof bound to current headRefOid (latest chronological verdict wins)
    struct ReviewEvent<'a> {
        timestamp: &'a str,
        order: usize,
        body: &'a str,
        review_state: Option<&'a str>,
        author_login: &'a str,
        author_assoc: &'a str,
    }

    let is_authorized = |login: &str, assoc: &str| -> bool {
        let assoc_ok = matches!(
            assoc.to_ascii_uppercase().as_str(),
            "OWNER" | "MEMBER" | "COLLABORATOR"
        );
        let login_norm = login.trim().to_ascii_lowercase();
        let allowlisted =
            !login_norm.is_empty() && cfg.allowed_authors.iter().any(|a| a == &login_norm);
        assoc_ok || allowlisted
    };

    let mut events: Vec<ReviewEvent<'_>> = Vec::new();
    if let Some(comments) = pr_json.get("comments").and_then(Json::as_array) {
        for c in comments {
            if let Some(b) = c.get("body").and_then(Json::as_str) {
                let ts = c.get("createdAt").and_then(Json::as_str).unwrap_or("");
                let author_login = c
                    .get("author")
                    .and_then(|a| a.get("login"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                let author_assoc = c
                    .get("authorAssociation")
                    .and_then(Json::as_str)
                    .unwrap_or("");
                let order = events.len();
                events.push(ReviewEvent {
                    timestamp: ts,
                    order,
                    body: b,
                    review_state: None,
                    author_login,
                    author_assoc,
                });
            }
        }
    }
    // Track latest effective review state per authorized reviewer (ignore DISMISSED/COMMENTED/PENDING).
    let mut latest_review_state_by_author: Vec<(String, String, usize, String)> = Vec::new();
    if let Some(reviews) = pr_json.get("reviews").and_then(Json::as_array) {
        for r in reviews {
            let state = r.get("state").and_then(Json::as_str).unwrap_or("");
            let author_login = r
                .get("author")
                .and_then(|a| a.get("login"))
                .and_then(Json::as_str)
                .unwrap_or("");
            let author_assoc = r
                .get("authorAssociation")
                .and_then(Json::as_str)
                .unwrap_or("");
            let ts = r
                .get("submittedAt")
                .and_then(Json::as_str)
                .or_else(|| r.get("createdAt").and_then(Json::as_str))
                .unwrap_or("");
            let order = events.len();
            if is_authorized(author_login, author_assoc) {
                let normalized = state.to_ascii_uppercase();
                if matches!(
                    normalized.as_str(),
                    "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
                ) {
                    let login_norm = author_login.trim().to_ascii_lowercase();
                    if !login_norm.is_empty() {
                        latest_review_state_by_author.push((
                            login_norm.clone(),
                            ts.to_string(),
                            order,
                            normalized.clone(),
                        ));
                    }
                }
            }
            if let Some(b) = r.get("body").and_then(Json::as_str) {
                events.push(ReviewEvent {
                    timestamp: ts,
                    order,
                    body: b,
                    review_state: Some(state),
                    author_login,
                    author_assoc,
                });
            }
        }
    }
    // Determine latest effective state per reviewer login.
    {
        let mut by_login: std::collections::BTreeMap<String, (String, usize, String)> =
            std::collections::BTreeMap::new();
        for (login, ts, order, st) in &latest_review_state_by_author {
            let replace = match by_login.get(login) {
                None => true,
                Some((prev_ts, prev_order, _)) => {
                    ts > prev_ts || (ts == prev_ts && *order >= *prev_order)
                }
            };
            if replace {
                by_login.insert(login.clone(), (ts.clone(), *order, st.clone()));
            }
        }
        for (login, (_, _, st)) in by_login {
            if st == "CHANGES_REQUESTED" {
                errors.push(format!(
                    "active GitHub review state is CHANGES_REQUESTED (author={login})"
                ));
            }
        }
    }
    events.sort_by(|a, b| {
        a.timestamp
            .cmp(b.timestamp)
            .then_with(|| a.order.cmp(&b.order))
    });

    let mut latest_verdict: Option<String> = None;
    for event in &events {
        let reviewers = extract_header_values(event.body, "Cross-Harness-Reviewer");
        let verdicts = extract_header_values(event.body, "Cross-Harness-Verdict");
        let commits = extract_header_values(event.body, "Reviewed-Commit");

        let reviewer_ok = !reviewer_canon.is_empty()
            && reviewers
                .iter()
                .any(|r| canonical_harness(r) == Some(reviewer_canon.as_str()));
        let commit_ok = !head_sha.is_empty()
            && commits.iter().any(|c| {
                let c_norm = c.trim().to_ascii_lowercase();
                is_hex_sha(&c_norm, 7, 40) && head_sha.starts_with(&c_norm)
            });

        if !(reviewer_ok && commit_ok) {
            continue;
        }
        if !is_authorized(event.author_login, event.author_assoc) {
            errors.push(format!(
                "LGTM proof author is not authorized (login='{}', association='{}')",
                event.author_login, event.author_assoc
            ));
            continue;
        }
        let mut normalized_verdicts: Vec<String> = Vec::new();
        for v in &verdicts {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                normalized_verdicts.push(trimmed.to_string());
            }
        }
        if normalized_verdicts.is_empty() {
            if event
                .review_state
                .is_some_and(|s| s.eq_ignore_ascii_case("CHANGES_REQUESTED"))
            {
                latest_verdict = Some("CHANGES_REQUESTED".to_string());
            }
            continue;
        }
        let first_norm = normalized_verdicts[0].to_ascii_uppercase();
        if normalized_verdicts
            .iter()
            .any(|v| v.to_ascii_uppercase() != first_norm)
        {
            errors.push(format!(
                "conflicting Cross-Harness-Verdict values in one review event: {:?}",
                normalized_verdicts
            ));
            latest_verdict = Some("CONFLICT".to_string());
            continue;
        }
        latest_verdict = Some(normalized_verdicts.last().cloned().unwrap());
    }

    match latest_verdict.as_deref() {
        Some(v) if v.eq_ignore_ascii_case("LGTM") => {}
        Some(v) => {
            errors.push(format!(
                "latest review verdict for head commit '{head_sha}' by '{}' is '{v}' (expected 'LGTM')",
                cfg.reviewer
            ));
        }
        None => {
            errors.push(format!(
                "missing valid LGTM review comment bound to head commit '{head_sha}' \
                 (required lines: 'Cross-Harness-Reviewer: {}', 'Cross-Harness-Verdict: LGTM', \
                 'Reviewed-Commit: <sha>')",
                cfg.reviewer
            ));
        }
    }

    if errors.is_empty() {
        let url = pr_json
            .get("url")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        Ok(GatePass {
            url,
            head_sha,
            author_harness: author_canon,
            reviewer_harness: reviewer_canon,
            checks_count: checks.len(),
        })
    } else {
        Err(errors)
    }
}

fn write_log(log_file: Option<&str>, msg: &str) {
    if let Some(path) = log_file {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{msg}");
        }
    }
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Config, String> {
    let mut repo: Option<String> = None;
    let mut pr: Option<u64> = None;
    let mut reviewer = "gemini".to_string();
    let mut require_request = "gemini-task".to_string();
    let mut dry_run = false;
    let mut allow_no_checks = false;
    let mut delete_branch = true;
    let mut log_file: Option<String> = None;
    let mut allowed_authors: Vec<String> = Vec::new();

    let mut it = args.into_iter().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--repo" => {
                repo = Some(it.next().ok_or("--repo requires a value")?);
            }
            "--pr" => {
                let v = it.next().ok_or("--pr requires a value")?;
                let n: u64 = v
                    .parse()
                    .map_err(|_| format!("invalid --pr number '{v}'"))?;
                if n == 0 {
                    return Err("--pr must be > 0".to_string());
                }
                pr = Some(n);
            }
            "--reviewer" => {
                reviewer = it.next().ok_or("--reviewer requires a value")?;
                if reviewer.trim().is_empty() {
                    return Err("--reviewer must not be empty".to_string());
                }
            }
            "--require-request" => {
                require_request = it.next().ok_or("--require-request requires a value")?;
                if require_request.trim().is_empty() {
                    return Err("--require-request must not be empty".to_string());
                }
            }
            "--dry-run" => dry_run = true,
            "--allow-no-checks" => allow_no_checks = true,
            "--no-delete-branch" => delete_branch = false,
            "--log-file" => {
                log_file = Some(it.next().ok_or("--log-file requires a value")?);
            }
            "--allowed-author" => {
                let v = it.next().ok_or("--allowed-author requires a value")?;
                if v.trim().is_empty() {
                    return Err("--allowed-author must not be empty".to_string());
                }
                allowed_authors.push(v.trim().to_ascii_lowercase());
            }
            "--help" | "-h" => {
                return Err(usage());
            }
            other => {
                return Err(format!("unknown argument '{other}'\n\n{}", usage()));
            }
        }
    }

    let repo = repo.ok_or_else(|| format!("missing --repo\n\n{}", usage()))?;
    validate_repo(&repo)?;
    let pr = pr.ok_or_else(|| format!("missing --pr\n\n{}", usage()))?;

    Ok(Config {
        repo,
        pr,
        reviewer,
        require_request,
        dry_run,
        allow_no_checks,
        delete_branch,
        log_file,
        allowed_authors,
    })
}

fn usage() -> String {
    "Usage: cross-harness-merge --repo <owner/repo> --pr <number> [OPTIONS]\n\
     Options:\n\
       --reviewer <name>         Reviewer harness name (default: gemini)\n\
       --require-request <tag>   Required Review-Request tag (default: gemini-task)\n\
       --dry-run                 Evaluate gate only, do not merge\n\
       --allow-no-checks         Allow empty statusCheckRollup\n\
       --no-delete-branch        Keep remote branch after squash merge\n\
       --log-file <path>         Append gate decisions to file
       --allowed-author <login>  Allow LGTM proof from this GitHub login (repeatable)"
        .to_string()
}

fn main() -> ExitCode {
    let cfg = match parse_args(env::args()) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let pr_str = cfg.pr.to_string();
    let view_out = Command::new("gh")
        .args([
            "pr",
            "view",
            &pr_str,
            "--repo",
            &cfg.repo,
            "--json",
            "number,title,state,isDraft,body,mergeStateStatus,statusCheckRollup,comments,reviews,headRefOid,url",
        ])
        .output();

    let view_out = match view_out {
        Ok(o) => o,
        Err(e) => {
            let msg = format!("ERROR: failed to execute gh pr view: {e}");
            write_log(cfg.log_file.as_deref(), &msg);
            eprintln!("{msg}");
            return ExitCode::from(1);
        }
    };

    if !view_out.status.success() {
        let stderr = String::from_utf8_lossy(&view_out.stderr);
        let msg = format!("ERROR: gh pr view failed: {}", stderr.trim());
        write_log(cfg.log_file.as_deref(), &msg);
        eprintln!("{msg}");
        return ExitCode::from(1);
    }

    let stdout = match String::from_utf8(view_out.stdout) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("ERROR: invalid UTF-8 from gh pr view: {e}");
            write_log(cfg.log_file.as_deref(), &msg);
            eprintln!("{msg}");
            return ExitCode::from(1);
        }
    };

    let pr_json = match JsonParser::new(&stdout).parse() {
        Ok(j) => j,
        Err(e) => {
            let msg = format!("ERROR: failed to parse PR JSON: {e}");
            write_log(cfg.log_file.as_deref(), &msg);
            eprintln!("{msg}");
            return ExitCode::from(1);
        }
    };

    let pass = match evaluate_pr(&pr_json, &cfg) {
        Ok(p) => p,
        Err(errs) => {
            let header = format!(
                "GATE_DENIED: {}#{} ({} violation(s))",
                cfg.repo,
                cfg.pr,
                errs.len()
            );
            write_log(cfg.log_file.as_deref(), &header);
            eprintln!("{header}");
            for err in &errs {
                let line = format!("  - {err}");
                write_log(cfg.log_file.as_deref(), &line);
                eprintln!("{line}");
            }
            return ExitCode::from(1);
        }
    };

    let summary = format!(
        "GATE_PASSED: {}#{} author={} reviewer={} checks={} head={} dry_run={}",
        cfg.repo,
        cfg.pr,
        pass.author_harness,
        pass.reviewer_harness,
        pass.checks_count,
        &pass.head_sha[..12],
        cfg.dry_run
    );
    write_log(cfg.log_file.as_deref(), &summary);

    if cfg.dry_run {
        println!("{summary}");
        return ExitCode::SUCCESS;
    }

    let mut merge_args = vec![
        "pr",
        "merge",
        &pr_str,
        "--repo",
        &cfg.repo,
        "--squash",
        "--match-head-commit",
        &pass.head_sha,
    ];
    if cfg.delete_branch {
        merge_args.push("--delete-branch");
    }

    let merge_out = match Command::new("gh").args(&merge_args).output() {
        Ok(o) => o,
        Err(e) => {
            let msg = format!("ERROR: failed to execute gh pr merge: {e}");
            write_log(cfg.log_file.as_deref(), &msg);
            eprintln!("{msg}");
            return ExitCode::from(1);
        }
    };

    if !merge_out.status.success() {
        let stderr = String::from_utf8_lossy(&merge_out.stderr);
        let msg = format!("MERGE_FAILED: {}", stderr.trim());
        write_log(cfg.log_file.as_deref(), &msg);
        eprintln!("{msg}");
        return ExitCode::from(1);
    }

    let done = format!("MERGED: {}#{} ({})", cfg.repo, cfg.pr, pass.url);
    write_log(cfg.log_file.as_deref(), &done);
    println!("{done}");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn base_cfg() -> Config {
        Config {
            repo: "<owner>/muse-hub-template".to_string(),
            pr: 42,
            reviewer: "gemini".to_string(),
            require_request: "gemini-task".to_string(),
            dry_run: true,
            allow_no_checks: false,
            delete_branch: true,
            log_file: None,
            allowed_authors: Vec::new(),
        }
    }

    fn make_pr_json(
        state: &str,
        is_draft: bool,
        body: &str,
        merge_state: &str,
        checks_json: &str,
        comment_body: &str,
    ) -> Json {
        let esc = |s: &str| {
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
        };
        let raw = format!(
            r#"{{
                "number": 42,
                "title": "feat: test",
                "state": "{state}",
                "isDraft": {is_draft},
                "body": "{}",
                "mergeStateStatus": "{merge_state}",
                "headRefOid": "{SHA}",
                "url": "https://github.com/<owner>/muse-hub-template/pull/42",
                "statusCheckRollup": {checks_json},
                "comments": [{{"body": "{}", "author": {{"login": "reviewer-bot"}}, "authorAssociation": "MEMBER", "createdAt": "2026-12-17T01:00:00Z"}}],
                "reviews": []
            }}"#,
            esc(body),
            esc(comment_body)
        );
        JsonParser::new(&raw).parse().expect("valid test json")
    }

    const GREEN_CHECK: &str =
        r#"[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}]"#;
    const VALID_BODY: &str = "Summary\n\nAuthor-Harness: dsh\nReview-Request: gemini-task\n";
    const VALID_LGTM: &str = "Looks good.\nCross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n";

    #[test]
    fn passes_when_all_gates_satisfied() {
        let pr = make_pr_json("OPEN", false, VALID_BODY, "CLEAN", GREEN_CHECK, VALID_LGTM);
        let res = evaluate_pr(&pr, &base_cfg()).expect("should pass");
        assert_eq!(res.author_harness, "dsh");
        assert_eq!(res.reviewer_harness, "gemini");
        assert_eq!(res.checks_count, 1);
    }

    #[test]
    fn blocks_self_merge_for_gemini_aliases() {
        for author in ["gemini", "Gemini-Task", "gemini-app", "GEMINI-CLI"] {
            let body = format!("Author-Harness: {author}\nReview-Request: gemini-task\n");
            let pr = make_pr_json("OPEN", false, &body, "CLEAN", GREEN_CHECK, VALID_LGTM);
            let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
            assert!(
                errs.iter().any(|e| e.contains("SELF_MERGE_BLOCKED")),
                "expected SELF_MERGE_BLOCKED for {author}, got {errs:?}"
            );
        }
    }

    #[test]
    fn blocks_missing_author_harness() {
        let body = "Review-Request: gemini-task\n";
        let pr = make_pr_json("OPEN", false, body, "CLEAN", GREEN_CHECK, VALID_LGTM);
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("Author-Harness")));
    }

    #[test]
    fn blocks_missing_review_request() {
        let body = "Author-Harness: dsh\n";
        let pr = make_pr_json("OPEN", false, body, "CLEAN", GREEN_CHECK, VALID_LGTM);
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("Review-Request")));
    }

    #[test]
    fn blocks_pending_or_failed_ci() {
        let pending =
            r#"[{"__typename":"CheckRun","name":"ci","status":"IN_PROGRESS","conclusion":""}]"#;
        let pr = make_pr_json("OPEN", false, VALID_BODY, "CLEAN", pending, VALID_LGTM);
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("not completed")));

        let failed = r#"[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"FAILURE"}]"#;
        let pr2 = make_pr_json("OPEN", false, VALID_BODY, "CLEAN", failed, VALID_LGTM);
        let errs2 = evaluate_pr(&pr2, &base_cfg()).unwrap_err();
        assert!(errs2.iter().any(|e| e.contains("failed")));
    }

    #[test]
    fn blocks_stale_commit_sha_toctou() {
        let stale = "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: deadbeef1234\n";
        let pr = make_pr_json("OPEN", false, VALID_BODY, "CLEAN", GREEN_CHECK, stale);
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("bound to head commit")));
    }

    #[test]
    fn blocks_draft_and_dirty_merge_state() {
        let pr = make_pr_json("OPEN", true, VALID_BODY, "DIRTY", GREEN_CHECK, VALID_LGTM);
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("Draft")));
        assert!(errs.iter().any(|e| e.contains("mergeStateStatus")));
    }

    #[test]
    fn validates_repo_format() {
        assert!(validate_repo("<owner>/muse-hub-template").is_ok());
        assert!(validate_repo("-bad/repo").is_err());
        assert!(validate_repo("no-slash").is_err());
        assert!(validate_repo("a/b/c").is_err());
        assert!(validate_repo("<owner>/muse-hub-template").is_err());
        assert!(validate_repo("").is_err());
        assert!(validate_repo("owner/").is_err());
        assert!(validate_repo("own$er/muse-hub").is_err());
    }

    #[test]
    fn blocks_when_later_changes_requested_overrides_earlier_lgtm() {
        for later_verdict in ["CHANGES_REQUESTED", "REQUEST_CHANGES"] {
            let raw = format!(
                r#"{{
                    "state": "OPEN",
                    "isDraft": false,
                    "body": "Summary\n\nAuthor-Harness: dsh\nReview-Request: gemini-task\n",
                    "mergeStateStatus": "CLEAN",
                    "headRefOid": "{SHA}",
                    "url": "https://github.com/<owner>/muse-hub-template/pull/42",
                    "statusCheckRollup": {GREEN_CHECK},
                    "comments": [
                        {{
                            "createdAt": "2026-12-17T01:00:00Z",
                            "author": {{"login":"reviewer-bot"}},
                            "authorAssociation": "MEMBER",
                            "body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n"
                        }}
                    ],
                    "reviews": [
                        {{
                            "submittedAt": "2026-12-17T01:05:00Z",
                            "state": "CHANGES_REQUESTED",
                            "author": {{"login":"reviewer-bot"}},
                            "authorAssociation": "MEMBER",
                            "body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: {later_verdict}\nReviewed-Commit: 0123456789ab\n"
                        }}
                    ]
                }}"#
            );
            let pr = JsonParser::new(&raw).parse().expect("valid test json");
            let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.contains(later_verdict) || e.contains("CHANGES_REQUESTED")),
                "expected latest verdict '{later_verdict}' to block merge, got {errs:?}"
            );
        }
    }

    #[test]
    fn blocks_when_active_changes_requested_review_exists_even_after_later_lgtm_comment() {
        let raw = format!(
            r#"{{
                "state": "OPEN",
                "isDraft": false,
                "body": "Summary\n\nAuthor-Harness: dsh\nReview-Request: gemini-task\n",
                "mergeStateStatus": "CLEAN",
                "headRefOid": "{SHA}",
                "url": "https://github.com/<owner>/muse-hub-template/pull/42",
                "statusCheckRollup": {GREEN_CHECK},
                "comments": [
                    {{
                        "createdAt": "2026-12-17T01:10:00Z",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n"
                    }}
                ],
                "reviews": [
                    {{
                        "submittedAt": "2026-12-17T01:05:00Z",
                        "state": "CHANGES_REQUESTED",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: REQUEST_CHANGES\nReviewed-Commit: 0123456789ab\n"
                    }}
                ]
            }}"#
        );
        let pr = JsonParser::new(&raw).parse().expect("valid test json");
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("CHANGES_REQUESTED")),
            "active CHANGES_REQUESTED review must block merge, got {errs:?}"
        );
    }

    #[test]
    fn canonical_harness_normalizes_aliases_and_rejects_unknown_or_decorated() {
        assert_eq!(canonical_harness("agy"), Some("agy"));
        assert_eq!(canonical_harness("antigravity"), Some("agy"));
        assert_eq!(canonical_harness("gemini-task"), Some("gemini"));
        assert_eq!(canonical_harness("deepseek-harness"), Some("dsh"));
        assert_eq!(canonical_harness("github-actions"), Some("bot"));
        assert_eq!(canonical_harness("claude-code"), Some("claude"));
        // Fail-closed against bypasses via markdown decoration or suffixes
        assert_eq!(canonical_harness("`gemini`"), None);
        assert_eq!(canonical_harness("gemini (VM)"), None);
        assert_eq!(canonical_harness("unknown-agent"), None);
    }

    #[test]
    fn blocks_decorated_or_unknown_author_harness_fail_closed() {
        for bad_author in ["`gemini`", "gemini (Gemini Task)", "unknown-harness"] {
            let body =
                format!("Summary\n\nAuthor-Harness: {bad_author}\nReview-Request: gemini-task\n");
            let pr = make_pr_json("OPEN", false, &body, "CLEAN", GREEN_CHECK, VALID_LGTM);
            let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| e.contains("unknown or decorated 'Author-Harness:'")),
                "expected fail-closed error for {bad_author}, got {errs:?}"
            );
        }
    }

    #[test]
    fn blocks_agy_antigravity_self_merge_equivalence() {
        let mut cfg = base_cfg();
        cfg.reviewer = "agy".to_string();
        let body = "Summary\n\nAuthor-Harness: antigravity\nReview-Request: gemini-task\n";
        let lgtm = "Cross-Harness-Reviewer: agy\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n";
        let pr = make_pr_json("OPEN", false, body, "CLEAN", GREEN_CHECK, lgtm);
        let errs = evaluate_pr(&pr, &cfg).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("SELF_MERGE_BLOCKED")));
    }

    #[test]
    fn ignores_lgtm_inside_fenced_or_quoted_blocks() {
        let lgtm = "```\nCross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n```\n> Cross-Harness-Reviewer: gemini\n> Cross-Harness-Verdict: LGTM\n> Reviewed-Commit: 0123456789ab\n";
        let pr = make_pr_json("OPEN", false, VALID_BODY, "CLEAN", GREEN_CHECK, lgtm);
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("missing valid LGTM review comment")),
            "got {errs:?}"
        );
    }

    #[test]
    fn blocks_unauthorized_comment_author() {
        let raw = format!(
            r#"{{
                "state": "OPEN",
                "isDraft": false,
                "body": "Summary\n\nAuthor-Harness: dsh\nReview-Request: gemini-task\n",
                "mergeStateStatus": "CLEAN",
                "headRefOid": "{SHA}",
                "url": "https://github.com/<owner>/muse-hub-template/pull/42",
                "statusCheckRollup": {GREEN_CHECK},
                "comments": [{{"body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n", "author": {{"login":"outsider"}}, "authorAssociation":"NONE", "createdAt":"2026-12-17T01:00:00Z"}}],
                "reviews": []
            }}"#
        );
        let pr = JsonParser::new(&raw).parse().expect("valid test json");
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("not authorized")),
            "got {errs:?}"
        );
    }

    #[test]
    fn blocks_conflicting_verdicts_in_same_comment() {
        let body = "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nCross-Harness-Verdict: REQUEST_CHANGES\nReviewed-Commit: 0123456789ab\n";
        let pr = make_pr_json("OPEN", false, VALID_BODY, "CLEAN", GREEN_CHECK, body);
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("conflicting Cross-Harness-Verdict")),
            "got {errs:?}"
        );
    }

    #[test]
    fn passes_when_changes_requested_review_is_later_approved_by_same_reviewer() {
        let raw = format!(
            r#"{{
                "state": "OPEN",
                "isDraft": false,
                "body": "Summary\n\nAuthor-Harness: dsh\nReview-Request: gemini-task\n",
                "mergeStateStatus": "CLEAN",
                "headRefOid": "{SHA}",
                "url": "https://github.com/<owner>/muse-hub-template/pull/42",
                "statusCheckRollup": {GREEN_CHECK},
                "comments": [
                    {{
                        "createdAt": "2026-12-17T01:10:00Z",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n"
                    }}
                ],
                "reviews": [
                    {{
                        "submittedAt": "2026-12-17T01:05:00Z",
                        "state": "CHANGES_REQUESTED",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": ""
                    }},
                    {{
                        "submittedAt": "2026-12-17T01:15:00Z",
                        "state": "APPROVED",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": ""
                    }}
                ]
            }}"#
        );
        let pr = JsonParser::new(&raw).parse().expect("valid test json");
        evaluate_pr(&pr, &base_cfg()).expect("later APPROVED should clear CHANGES_REQUESTED state");
    }

    #[test]
    fn passes_when_changes_requested_review_is_dismissed() {
        let raw = format!(
            r#"{{
                "state": "OPEN",
                "isDraft": false,
                "body": "Summary\n\nAuthor-Harness: dsh\nReview-Request: gemini-task\n",
                "mergeStateStatus": "CLEAN",
                "headRefOid": "{SHA}",
                "url": "https://github.com/<owner>/muse-hub-template/pull/42",
                "statusCheckRollup": {GREEN_CHECK},
                "comments": [
                    {{
                        "createdAt": "2026-12-17T01:10:00Z",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n"
                    }}
                ],
                "reviews": [
                    {{
                        "submittedAt": "2026-12-17T01:05:00Z",
                        "state": "CHANGES_REQUESTED",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": "needs fix"
                    }},
                    {{
                        "submittedAt": "2026-12-17T01:15:00Z",
                        "state": "DISMISSED",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": ""
                    }}
                ]
            }}"#
        );
        let pr = JsonParser::new(&raw).parse().expect("valid test json");
        evaluate_pr(&pr, &base_cfg()).expect("dismissed CHANGES_REQUESTED should not block");
    }

    #[test]
    fn blocks_when_latest_review_state_is_changes_requested_without_headers() {
        let raw = format!(
            r#"{{
                "state": "OPEN",
                "isDraft": false,
                "body": "Summary\n\nAuthor-Harness: dsh\nReview-Request: gemini-task\n",
                "mergeStateStatus": "CLEAN",
                "headRefOid": "{SHA}",
                "url": "https://github.com/<owner>/muse-hub-template/pull/42",
                "statusCheckRollup": {GREEN_CHECK},
                "comments": [
                    {{
                        "createdAt": "2026-12-17T01:00:00Z",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": "Cross-Harness-Reviewer: gemini\nCross-Harness-Verdict: LGTM\nReviewed-Commit: 0123456789ab\n"
                    }}
                ],
                "reviews": [
                    {{
                        "submittedAt": "2026-12-17T01:05:00Z",
                        "state": "CHANGES_REQUESTED",
                        "author": {{"login":"reviewer-bot"}},
                        "authorAssociation": "MEMBER",
                        "body": ""
                    }}
                ]
            }}"#
        );
        let pr = JsonParser::new(&raw).parse().expect("valid test json");
        let errs = evaluate_pr(&pr, &base_cfg()).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("CHANGES_REQUESTED")),
            "got {errs:?}"
        );
    }
}
