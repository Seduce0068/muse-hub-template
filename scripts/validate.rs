#![forbid(unsafe_code)]
#![deny(warnings)]

//! Validate `index.md` path references and the JSONL ledger files under
//! `x-knowledge/` (records, tools, rejected).
//!
//! Pure Rust port of `scripts/validate.py` using only the standard library.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const REQUIRED_RECORD_KEYS: [&str; 9] = [
    "tweet_id",
    "url",
    "captured_at",
    "kind",
    "target",
    "signal_quality",
    "verification_stage",
    "action_status",
    "summary",
];
const KINDS: [&str; 5] = ["artifact", "catalog", "pattern", "evidence", "noise"];
const QUALITIES: [&str; 4] = ["primary", "curated", "unverified", "slop"];
const STAGES: [&str; 4] = ["none", "post_fetched", "api_verified", "primary_verified"];
const STATUSES: [&str; 6] = [
    "triage",
    "candidate",
    "measuring",
    "active",
    "distilled",
    "archived",
];

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

struct JsonParser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn parse(mut self) -> Result<Json, String> {
        self.skip_ws();
        let value = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err("Extra data".to_string());
        }
        Ok(value)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos += 1;
        Some(byte)
    }

    fn parse_value(&mut self) -> Result<Json, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal("null", Json::Null),
            Some(b't') => self.parse_literal("true", Json::Bool(true)),
            Some(b'f') => self.parse_literal("false", Json::Bool(false)),
            Some(b'N') => self.parse_literal("NaN", Json::Number("NaN".to_string())),
            Some(b'I') => self.parse_literal("Infinity", Json::Number("Infinity".to_string())),
            Some(b'-') => {
                if self.input[self.pos..].starts_with("-Infinity") {
                    self.parse_literal("-Infinity", Json::Number("-Infinity".to_string()))
                } else {
                    self.parse_number()
                }
            }
            Some(b'"') => self.parse_string().map(Json::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'0'..=b'9') => self.parse_number(),
            _ => Err("Expecting value".to_string()),
        }
    }

    fn parse_literal(&mut self, literal: &str, value: Json) -> Result<Json, String> {
        if self.bytes.get(self.pos..self.pos + literal.len()) == Some(literal.as_bytes()) {
            self.pos += literal.len();
            Ok(value)
        } else {
            Err("Expecting value".to_string())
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
            _ => return Err("Expecting value".to_string()),
        }
        if self.peek() == Some(b'.') && matches!(self.peek_at(1), Some(b'0'..=b'9')) {
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let prefix_len = if matches!(self.peek_at(1), Some(b'+' | b'-')) {
                2
            } else {
                1
            };
            if matches!(self.peek_at(prefix_len), Some(b'0'..=b'9')) {
                self.pos += prefix_len;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
        }
        Ok(Json::Number(self.input[start..self.pos].to_string()))
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let byte = self
                .next_byte()
                .ok_or_else(|| "Invalid \\uXXXX escape".to_string())?;
            let digit = match byte {
                b'0'..=b'9' => u16::from(byte - b'0'),
                b'a'..=b'f' => u16::from(byte - b'a' + 10),
                b'A'..=b'F' => u16::from(byte - b'A' + 10),
                _ => return Err("Invalid \\uXXXX escape".to_string()),
            };
            value = (value << 4) | digit;
        }
        Ok(value)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.next_byte() != Some(b'"') {
            return Err("Expecting value".to_string());
        }
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err("Unterminated string starting at".to_string());
            };
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(escape) = self.next_byte() else {
                        return Err("Unterminated string starting at".to_string());
                    };
                    match escape {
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
                                if self.next_byte() != Some(b'\\') || self.next_byte() != Some(b'u')
                                {
                                    return Err("Invalid \\uXXXX surrogate pair".to_string());
                                }
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err("Invalid \\uXXXX surrogate pair".to_string());
                                }
                                let combined = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                let ch = char::from_u32(combined)
                                    .ok_or_else(|| "Invalid \\uXXXX surrogate pair".to_string())?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err("Invalid \\uXXXX surrogate pair".to_string());
                            } else {
                                let ch = char::from_u32(u32::from(code))
                                    .ok_or_else(|| "Invalid \\uXXXX escape".to_string())?;
                                out.push(ch);
                            }
                        }
                        _ => return Err("Invalid \\escape".to_string()),
                    }
                }
                _ if byte < 0x20 => return Err("Invalid control character at".to_string()),
                _ => {
                    let ch = self.input[self.pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| "Unterminated string starting at".to_string())?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<Json, String> {
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        return Err("Illegal trailing comma before end of array".to_string());
                    }
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err("Expecting ',' delimiter".to_string()),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Json, String> {
        self.pos += 1;
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Json::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("Expecting property name enclosed in double quotes".to_string());
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("Expecting ':' delimiter".to_string());
            }
            self.pos += 1;
            let value = self.parse_value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        return Err("Illegal trailing comma before end of object".to_string());
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Object(map));
                }
                _ => return Err("Expecting ',' delimiter".to_string()),
            }
        }
    }
}

fn parse_json(input: &str) -> Result<Json, String> {
    JsonParser::new(input).parse()
}

fn json_type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "NoneType",
        Json::Bool(_) => "bool",
        Json::Number(raw) => {
            if number_is_float(raw) {
                "float"
            } else {
                "int"
            }
        }
        Json::String(_) => "str",
        Json::Array(_) => "list",
        Json::Object(_) => "dict",
    }
}

fn number_is_float(raw: &str) -> bool {
    matches!(raw, "NaN" | "Infinity" | "-Infinity")
        || raw.bytes().any(|b| matches!(b, b'.' | b'e' | b'E'))
}

fn python_number_repr(raw: &str) -> String {
    match raw {
        "NaN" => return "nan".to_string(),
        "Infinity" => return "inf".to_string(),
        "-Infinity" => return "-inf".to_string(),
        _ => {}
    }
    if raw.bytes().any(|b| matches!(b, b'.' | b'e' | b'E')) {
        match raw.parse::<f64>() {
            Ok(number) => {
                let mut rendered = number.to_string();
                if !rendered.contains('.') && !rendered.contains('e') && !rendered.contains('E') {
                    rendered.push_str(".0");
                }
                rendered
            }
            Err(_) => raw.to_string(),
        }
    } else {
        raw.parse::<i128>()
            .map(|number| number.to_string())
            .unwrap_or_else(|_| raw.to_string())
    }
}

fn py_quote(text: &str) -> String {
    let mut out = String::from("'");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn py_repr(value: &Json) -> String {
    match value {
        Json::Null => "None".to_string(),
        Json::Bool(true) => "True".to_string(),
        Json::Bool(false) => "False".to_string(),
        Json::Number(raw) => python_number_repr(raw),
        Json::String(text) => py_quote(text),
        Json::Array(items) => {
            let inner = items.iter().map(py_repr).collect::<Vec<_>>().join(", ");
            format!("[{inner}]")
        }
        Json::Object(map) => {
            let inner = map
                .iter()
                .map(|(key, val)| format!("{}: {}", py_quote(key), py_repr(val)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
    }
}

fn py_str(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        _ => py_repr(value),
    }
}

fn python_set_repr(items: &BTreeSet<String>) -> String {
    let inner = items
        .iter()
        .map(|item| py_quote(item))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{{inner}}}")
}

fn is_truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(raw) => {
            if matches!(raw.as_str(), "NaN" | "Infinity" | "-Infinity") {
                true
            } else if number_is_float(raw) {
                raw.parse::<f64>()
                    .map(|number| number != 0.0)
                    .unwrap_or(true)
            } else {
                raw.parse::<i128>()
                    .map(|number| number != 0)
                    .unwrap_or(true)
            }
        }
        Json::String(text) => !text.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(map) => !map.is_empty(),
    }
}

/// Python `is_safe_http_url`: only http(s), a hostname, and no control/space chars.
pub fn is_safe_http_url_str(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    if value
        .chars()
        .any(|ch| ch.is_whitespace() || (ch as u32) < 0x20 || (ch as u32) == 0x7F)
    {
        return false;
    }
    let Some((scheme, rest)) = split_scheme(value) else {
        return false;
    };
    if scheme != "http" && scheme != "https" {
        return false;
    }
    let Some(after_slashes) = rest.strip_prefix("//") else {
        return false;
    };
    let netloc_end = after_slashes
        .find(|ch| matches!(ch, '/' | '?' | '#'))
        .unwrap_or(after_slashes.len());
    let netloc = &after_slashes[..netloc_end];
    if netloc_has_nfkc_delimiter(netloc) {
        return false;
    }

    let has_open = netloc.contains('[');
    let has_close = netloc.contains(']');
    if has_open != has_close {
        return false;
    }
    if has_open && !check_bracketed_netloc(netloc) {
        return false;
    }
    let hostinfo = match netloc.rfind('@') {
        Some(index) => &netloc[index + 1..],
        None => netloc,
    };

    let (hostname, port) = if let Some(open_index) = hostinfo.find('[') {
        if open_index != 0 {
            return false;
        }
        let bracketed = &hostinfo[1..];
        let Some(close_index) = bracketed.find(']') else {
            return false;
        };
        let hostname = &bracketed[..close_index];
        let after = &bracketed[close_index + 1..];
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        let port = after.strip_prefix(':').unwrap_or("");
        (hostname, port)
    } else {
        match hostinfo.find(':') {
            Some(index) => (&hostinfo[..index], &hostinfo[index + 1..]),
            None => (hostinfo, ""),
        }
    };

    if hostname.is_empty() {
        return false;
    }
    if !port.is_empty() {
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        match port.parse::<u32>() {
            Ok(number) if number <= 65535 => {}
            _ => return false,
        }
    }
    true
}

fn split_scheme(value: &str) -> Option<(String, &str)> {
    let colon = value.find(':')?;
    if colon == 0 {
        return None;
    }
    let prefix = &value[..colon];
    let mut bytes = prefix.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return None;
    }
    Some((prefix.to_ascii_lowercase(), &value[colon + 1..]))
}

fn check_bracketed_netloc(netloc: &str) -> bool {
    let hostinfo = match netloc.rfind('@') {
        Some(index) => &netloc[index + 1..],
        None => netloc,
    };
    let Some(open_index) = hostinfo.find('[') else {
        return false;
    };
    if open_index != 0 {
        return false;
    }
    let bracketed = &hostinfo[1..];
    let Some(close_index) = bracketed.find(']') else {
        return false;
    };
    let hostname = &bracketed[..close_index];
    let after = &bracketed[close_index + 1..];
    if !after.is_empty() && !after.starts_with(':') {
        return false;
    }
    is_valid_bracketed_host(hostname)
}

fn is_valid_bracketed_host(hostname: &str) -> bool {
    if let Some(rest) = hostname.strip_prefix('v') {
        let Some((version, tail)) = rest.split_once('.') else {
            return false;
        };
        return !version.is_empty()
            && version.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !tail.is_empty();
    }
    if let Some((address, zone)) = hostname.split_once('%') {
        if zone.is_empty() || zone.contains('%') {
            return false;
        }
        return address.parse::<std::net::Ipv6Addr>().is_ok();
    }
    hostname.parse::<std::net::Ipv6Addr>().is_ok()
}

fn netloc_has_nfkc_delimiter(netloc: &str) -> bool {
    if netloc.is_ascii() {
        return false;
    }
    netloc
        .chars()
        .filter(|ch| !matches!(ch, '/' | '?' | '#' | '@' | ':'))
        .any(|ch| {
            matches!(
                ch,
                '\u{2047}'
                    | '\u{2048}'
                    | '\u{2049}'
                    | '\u{2100}'
                    | '\u{2101}'
                    | '\u{2105}'
                    | '\u{2106}'
                    | '\u{2A74}'
                    | '\u{FE13}'
                    | '\u{FE16}'
                    | '\u{FE55}'
                    | '\u{FE56}'
                    | '\u{FE5F}'
                    | '\u{FE6B}'
                    | '\u{FF03}'
                    | '\u{FF0F}'
                    | '\u{FF1A}'
                    | '\u{FF1F}'
                    | '\u{FF20}'
            )
        })
}

fn is_safe_http_url(value: &Json) -> bool {
    match value {
        Json::String(text) => is_safe_http_url_str(text),
        _ => false,
    }
}

fn io_error_message(error: &std::io::Error) -> String {
    let rendered = error.to_string();
    match rendered.rsplit_once(" (os error ") {
        Some((prefix, suffix)) if suffix.ends_with(')') => prefix.to_string(),
        _ => rendered,
    }
}

fn load_jsonl(path: &Path, errors: &mut Vec<String>) -> Vec<Json> {
    let mut records = Vec::new();
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            errors.push(format!(
                "読めない: {} ({})",
                path.display(),
                io_error_message(&error)
            ));
            return records;
        }
    };
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    for (index, line) in text.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_json(line) {
            Ok(value) => records.push(value),
            Err(message) => errors.push(format!("{name}:{}: JSON不正 ({message})", index + 1)),
        }
    }
    records
}

fn extract_index_refs(index: &str) -> Vec<String> {
    let bytes = index.as_bytes();
    let mut refs = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        if bytes[start] == b'`' {
            if let Some(offset) = bytes[start + 1..].iter().position(|&byte| byte == b'`') {
                let end = start + 1 + offset;
                let content = &index[start + 1..end];
                if is_index_ref(content) {
                    refs.push(content.to_string());
                    start = end + 1;
                    continue;
                }
            }
        }
        start += 1;
    }
    refs
}

fn is_index_ref(content: &str) -> bool {
    if content.is_empty()
        || !content
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-'))
    {
        return false;
    }
    [".md", ".jsonl", ".py", ".rs"]
        .iter()
        .any(|suffix| content.ends_with(suffix) && content.len() > suffix.len())
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn resolve_root(root: &Path) -> PathBuf {
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(root))
            .unwrap_or_else(|_| root.to_path_buf())
    };
    fs::canonicalize(&absolute).unwrap_or_else(|_| normalize_path(&absolute))
}

fn is_allowed_value(value: Option<&Json>, allowed: &[&str]) -> bool {
    matches!(value, Some(Json::String(text)) if allowed.contains(&text.as_str()))
}

/// Validate index references and JSONL ledgers under `root`.
pub fn validate_repo(root: &Path) -> (Vec<String>, (usize, usize, usize)) {
    let root = resolve_root(root);
    let mut errors = Vec::new();

    let index = match fs::read_to_string(root.join("index.md")) {
        Ok(text) => text,
        Err(error) => {
            errors.push(format!("読めない: index.md ({})", io_error_message(&error)));
            String::new()
        }
    };
    for reference in extract_index_refs(&index) {
        if !reference.contains('/') {
            continue;
        }
        let candidate = normalize_path(&root.join(Path::new(&reference)));
        let resolved = if candidate.exists() {
            fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone())
        } else {
            candidate
        };
        if !resolved.starts_with(&root) {
            errors.push(format!("index.md の参照がリポジトリ範囲外: {reference}"));
            continue;
        }
        if !resolved.exists() {
            errors.push(format!("index.md の参照先が無い: {reference}"));
        }
    }

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut recs_count = 0usize;
    let record_path = root.join("x-knowledge/records.jsonl");
    for (index, record) in load_jsonl(&record_path, &mut errors).iter().enumerate() {
        let object = match record {
            Json::Object(map) => map,
            _ => {
                errors.push(format!(
                    "records:{}: レコードがオブジェクトでない: {}",
                    index + 1,
                    json_type_name(record)
                ));
                continue;
            }
        };
        recs_count += 1;
        let missing: BTreeSet<String> = REQUIRED_RECORD_KEYS
            .iter()
            .filter(|key| !object.contains_key(**key))
            .map(|key| (*key).to_string())
            .collect();
        if !missing.is_empty() {
            errors.push(format!(
                "records:{} ({}): キー不足 {}",
                index + 1,
                py_str(object.get("tweet_id").unwrap_or(&Json::Null)),
                python_set_repr(&missing)
            ));
        }
        let Some(tid_value) = object.get("tweet_id") else {
            continue;
        };
        let Json::String(tid) = tid_value else {
            errors.push(format!(
                "records:{}: tweet_id が非空文字列でない: {}",
                index + 1,
                json_type_name(tid_value)
            ));
            continue;
        };
        if tid.trim().is_empty() {
            errors.push(format!(
                "records:{}: tweet_id が非空文字列でない: {}",
                index + 1,
                json_type_name(tid_value)
            ));
            continue;
        }
        if !seen.insert(tid.clone()) {
            errors.push(format!("{tid}: tweet_id 重複"));
        }
        if let Some(url) = object.get("url") {
            if !is_safe_http_url(url) {
                errors.push(format!("{tid}: url が不正な http(s) URL"));
            }
        }
        if !is_allowed_value(object.get("kind"), &KINDS) {
            errors.push(format!(
                "{tid}: kind が不正 {}",
                py_str(object.get("kind").unwrap_or(&Json::Null))
            ));
        }
        if !is_allowed_value(object.get("signal_quality"), &QUALITIES) {
            errors.push(format!(
                "{tid}: signal_quality が不正 {}",
                py_str(object.get("signal_quality").unwrap_or(&Json::Null))
            ));
        }
        if !is_allowed_value(object.get("verification_stage"), &STAGES) {
            errors.push(format!(
                "{tid}: verification_stage が不正 {}",
                py_str(object.get("verification_stage").unwrap_or(&Json::Null))
            ));
        }
        if !is_allowed_value(object.get("action_status"), &STATUSES) {
            errors.push(format!(
                "{tid}: action_status が不正 {}",
                py_str(object.get("action_status").unwrap_or(&Json::Null))
            ));
        }
        if !matches!(object.get("target"), Some(Json::Array(_))) {
            errors.push(format!("{tid}: target が配列でない"));
        }
        if let Some(urls_value) = object.get("extracted_urls") {
            match urls_value {
                Json::Array(urls) => {
                    for url in urls {
                        if !is_safe_http_url(url) {
                            errors.push(format!("{tid}: extracted_urls に不正な http(s) URL"));
                            break;
                        }
                    }
                }
                _ => errors.push(format!("{tid}: extracted_urls が配列でない")),
            }
        }
        let primary_verified = matches!(
            object.get("verification_stage"),
            Some(Json::String(stage)) if stage == "primary_verified"
        );
        if primary_verified && !object.get("extracted_urls").map(is_truthy).unwrap_or(false) {
            errors.push(format!(
                "{tid}: primary_verified なのに extracted_urls が空"
            ));
        }
    }

    let tools = load_jsonl(&root.join("x-knowledge/tools.jsonl"), &mut errors);
    let tools_count = tools.len();
    for (index, tool) in tools.iter().enumerate() {
        let object = match tool {
            Json::Object(map) => map,
            _ => {
                errors.push(format!(
                    "tools:{}: レコードがオブジェクトでない: {}",
                    index + 1,
                    json_type_name(tool)
                ));
                continue;
            }
        };
        let repo_label = match object.get("repo") {
            Some(value) => py_str(value),
            None => format!("tools:{}", index + 1),
        };
        if let Some(url) = object.get("url") {
            if !is_safe_http_url(url) {
                errors.push(format!("{repo_label}: url が不正な http(s) URL"));
            }
        }
        let source_ids: &[Json] = match object.get("source_tweet_ids") {
            Some(Json::Array(items)) => items,
            Some(_) => {
                errors.push(format!("{repo_label}: source_tweet_ids が配列でない"));
                continue;
            }
            None => &[],
        };
        for tid_value in source_ids {
            match tid_value {
                Json::String(tid) if !tid.trim().is_empty() => {
                    if !seen.contains(tid) {
                        errors.push(format!(
                            "{repo_label}: source_tweet_id {tid} が records に無い"
                        ));
                    }
                }
                _ => errors.push(format!(
                    "{repo_label}: source_tweet_id が非空文字列でない: {}",
                    json_type_name(tid_value)
                )),
            }
        }
    }

    let rejected = load_jsonl(&root.join("x-knowledge/rejected.jsonl"), &mut errors);
    let rejected_count = rejected.len();
    let mut rejected_seen: BTreeSet<String> = BTreeSet::new();
    for (index, record) in rejected.iter().enumerate() {
        let object = match record {
            Json::Object(map) => map,
            _ => {
                errors.push(format!(
                    "rejected:{}: レコードがオブジェクトでない: {}",
                    index + 1,
                    json_type_name(record)
                ));
                continue;
            }
        };
        let tid = match object.get("tweet_id") {
            Some(Json::String(tid)) if !tid.trim().is_empty() => tid,
            _ => {
                errors.push(format!(
                    "rejected:{}: tweet_id が非空文字列でない",
                    index + 1
                ));
                continue;
            }
        };
        if seen.contains(tid) {
            errors.push(format!("{tid}: records と rejected に重複"));
        }
        if !rejected_seen.insert(tid.clone()) {
            errors.push(format!("{tid}: rejected 内で tweet_id 重複"));
        }
    }

    (errors, (recs_count, tools_count, rejected_count))
}

#[cfg(not(test))]
fn is_repo_root(directory: &Path) -> bool {
    directory.join("index.md").is_file() && directory.join("x-knowledge").is_dir()
}

#[cfg(not(test))]
fn repo_root() -> PathBuf {
    if let Ok(cwd) = env::current_dir() {
        let script = Path::new(file!());
        let absolute = if script.is_absolute() {
            script.to_path_buf()
        } else {
            cwd.join(script)
        };
        if let Some(root) = absolute.parent().and_then(|parent| parent.parent()) {
            if is_repo_root(root) {
                return root.to_path_buf();
            }
        }
        for ancestor in cwd.ancestors() {
            if is_repo_root(ancestor) {
                return ancestor.to_path_buf();
            }
        }
        cwd
    } else {
        PathBuf::from(".")
    }
}

#[cfg(not(test))]
fn main() -> std::process::ExitCode {
    let root = repo_root();
    let (errors, (n_recs, n_tools, n_rej)) = validate_repo(&root);
    if !errors.is_empty() {
        eprintln!("NG: {} 件", errors.len());
        for error in errors.iter().take(20) {
            eprintln!("  {error}");
        }
        return std::process::ExitCode::from(1);
    }
    println!("OK: records {n_recs} / tools {n_tools} / rejected {n_rej}");
    std::process::ExitCode::SUCCESS
}
