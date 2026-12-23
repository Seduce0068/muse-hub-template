#![forbid(unsafe_code)]
#![deny(warnings)]

//! Generate `x-knowledge/tool-candidates.md` from `x-knowledge/tools.jsonl`.
//!
//! Pure Rust port of `scripts/render-tools.py` using only the standard library.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

const REQUIRED_KEYS: [&str; 10] = [
    "repo",
    "url",
    "integration_type",
    "stars",
    "license",
    "pushed_at",
    "health",
    "decision",
    "inspection_level",
    "notes",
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

fn parse_tools(text: &str) -> Result<Vec<Json>, String> {
    let mut tools = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        let lineno = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let value = match parse_json(line) {
            Ok(value) => value,
            Err(message) => {
                return Err(format!("tools.jsonl:{lineno}: JSON不正 ({message})"));
            }
        };
        let object = match &value {
            Json::Object(map) => map,
            _ => {
                return Err(format!(
                    "tools.jsonl:{lineno}: オブジェクトでない ({})",
                    json_type_name(&value)
                ));
            }
        };
        let missing = REQUIRED_KEYS
            .iter()
            .copied()
            .filter(|key| !object.contains_key(*key))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(format!(
                "tools.jsonl:{lineno}: 必須キー不足 ({})",
                missing.join(", ")
            ));
        }
        tools.push(value);
    }
    Ok(tools)
}

fn get_or_null<'a>(object: &'a BTreeMap<String, Json>, key: &str) -> &'a Json {
    static NULL: Json = Json::Null;
    object.get(key).unwrap_or(&NULL)
}

fn cell(value: &Json) -> String {
    py_str(value)
        .replace('\r', " ")
        .replace('\n', " ")
        .replace('|', "\\|")
}

fn localized(value: &Json, mapping: &[(&str, &str)]) -> String {
    if let Json::String(key) = value {
        if let Some((_, label)) = mapping.iter().find(|(name, _)| name == key) {
            return (*label).to_string();
        }
    }
    py_str(value)
}

fn row_for_tool(tool: &Json) -> Result<String, String> {
    let Json::Object(object) = tool else {
        return Err(format!(
            "tools.jsonl: オブジェクトでない ({})",
            json_type_name(tool)
        ));
    };
    let stars = get_or_null(object, "stars");
    let stars_number = match stars {
        Json::Number(raw) => raw
            .parse::<f64>()
            .map_err(|_| format!("tools.jsonl: stars が数値でない ({raw})"))?,
        _ => {
            return Err(format!(
                "tools.jsonl: stars が数値でない ({})",
                py_str(stars)
            ));
        }
    };
    if !stars_number.is_finite() {
        return Err(format!(
            "tools.jsonl: stars が有限数でない ({})",
            py_str(stars)
        ));
    }
    let health_map = [("viable", "健全"), ("caution", "注意"), ("blocked", "不可")];
    let decision_map = [
        ("adopt_trial", "試用"),
        ("candidate", "候補"),
        ("already_installed", "導入済み"),
        ("watch", "監視"),
        ("reject", "却下"),
    ];
    Ok(format!(
        "| [{}]({}) | {} | {} | {} | {} | {} | {} | {} | {} |",
        cell(get_or_null(object, "repo")),
        py_str(get_or_null(object, "url")),
        cell(get_or_null(object, "integration_type")),
        py_str(stars),
        cell(get_or_null(object, "license")),
        cell(get_or_null(object, "pushed_at")),
        cell(&Json::String(localized(
            get_or_null(object, "health"),
            &health_map
        ))),
        cell(&Json::String(localized(
            get_or_null(object, "decision"),
            &decision_map
        ))),
        cell(get_or_null(object, "inspection_level")),
        cell(get_or_null(object, "notes")),
    ))
}

fn render_document(tools: &[Json], generated_at: &str) -> Result<String, String> {
    let mut entries = Vec::with_capacity(tools.len());
    for tool in tools {
        let Json::Object(object) = tool else {
            return Err(format!(
                "tools.jsonl: オブジェクトでない ({})",
                json_type_name(tool)
            ));
        };
        let stars = match get_or_null(object, "stars") {
            Json::Number(raw) => raw
                .parse::<f64>()
                .map_err(|_| format!("tools.jsonl: stars が数値でない ({raw})"))?,
            other => {
                return Err(format!(
                    "tools.jsonl: stars が数値でない ({})",
                    py_str(other)
                ));
            }
        };
        if !stars.is_finite() {
            return Err(format!(
                "tools.jsonl: stars が有限数でない ({})",
                py_str(get_or_null(object, "stars"))
            ));
        }
        let repo = py_str(get_or_null(object, "repo"));
        entries.push((tool, stars, repo));
    }
    entries.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

    let mut lines = vec![
        "---".to_string(),
        "type: Reference".to_string(),
        "title: \"X から拾ったツール候補の一次情報台帳\"".to_string(),
        "description: \"tools.jsonl から自動生成した台帳。手で編集しない\"".to_string(),
        "tags:".to_string(),
        "  - muse".to_string(),
        "  - tool-catalog".to_string(),
        "  - x-knowledge".to_string(),
        "generated:".to_string(),
        "  by: scripts/render-tools.rs".to_string(),
        format!("  at: \"{generated_at}\""),
        "status: \"draft\"".to_string(),
        "---".to_string(),
        String::new(),
        "## 概要".to_string(),
        String::new(),
        "`x-knowledge/tools.jsonl` を正本とし、このファイルは自動生成される。手で編集しない。"
            .to_string(),
        String::new(),
        "## ツール候補（実測値）".to_string(),
        String::new(),
        "| リポジトリ | 導入形態 | ★ | ライセンス | 最終push | 健全性 | 導入判定 | 監査 | 用途 |"
            .to_string(),
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- |".to_string(),
    ];
    for (tool, _, _) in &entries {
        lines.push(row_for_tool(tool)?);
    }
    lines.extend([
        String::new(),
        "## 判定基準".to_string(),
        String::new(),
        "| 健全性 | 条件 |".to_string(),
        "| --- | --- |".to_string(),
        "| 健全 | ライセンスあり、アーカイブでない、★ 100 以上 |".to_string(),
        "| 注意 | ライセンスなし、または ★ 100 未満 |".to_string(),
        "| 不可 | アーカイブ済み |".to_string(),
        String::new(),
        "| 導入判定 | 意味 |".to_string(),
        "| --- | --- |".to_string(),
        "| 候補 | ★ 1000 以上。試用を検討する |".to_string(),
        "| 試用 | 導入を試行する段階 |".to_string(),
        "| 監視 | ★ 100〜999。成熟を待つ |".to_string(),
        "| 導入済み | 既に動作している |".to_string(),
        "| 却下 | ライセンスなし、または ★ 100 未満 |".to_string(),
        String::new(),
        "## 監査水準".to_string(),
        String::new(),
        "`api_only` は GitHub API のメタデータだけを見た状態。`readme_read` は README を読み、"
            .to_string(),
        "`code_audited` はコードまで確認した状態。**`api_only` のまま「使える」と断定しない。**"
            .to_string(),
        String::new(),
    ]);
    Ok(lines.join("\n"))
}

fn content_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| !line.starts_with("  at: \"") && !line.starts_with("  by: "))
        .collect()
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn format_jst_from_epoch(epoch_seconds: i64) -> String {
    let local = epoch_seconds + 9 * 3600;
    let days = local.div_euclid(86_400);
    let remainder = local.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3600;
    let minute = (remainder % 3600) / 60;
    let second = remainder % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+09:00")
}

fn format_jst_now() -> String {
    let epoch_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    format_jst_from_epoch(epoch_seconds)
}

fn is_repo_root(directory: &Path) -> bool {
    directory.join("index.md").is_file() && directory.join("x-knowledge").is_dir()
}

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

fn run(check: bool) -> Result<usize, String> {
    let root = repo_root();
    let input_path = root.join("x-knowledge/tools.jsonl");
    let text = fs::read_to_string(&input_path)
        .map_err(|error| format!("tools.jsonl が読めない: {error}"))?;
    let tools = parse_tools(&text)?;
    let document = render_document(&tools, &format_jst_now())?;
    let output_path = root.join("x-knowledge/tool-candidates.md");
    if check {
        let current = match fs::read_to_string(&output_path) {
            Ok(current) => current,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(
                    "NG: x-knowledge/tool-candidates.md が存在しません。`scripts/render-tools.rs` を実行してください。"
                        .to_string(),
                );
            }
            Err(error) => {
                return Err(format!(
                    "NG: x-knowledge/tool-candidates.md が読めない: {error}"
                ));
            }
        };
        if content_lines(&current) != content_lines(&document) {
            return Err(
                "NG: x-knowledge/tool-candidates.md が tools.jsonl と乖離しています。`scripts/render-tools.rs` を再実行してください。"
                    .to_string(),
            );
        }
    } else {
        fs::write(&output_path, document)
            .map_err(|error| format!("書き込み失敗: {} ({error})", output_path.display()))?;
    }
    Ok(tools.len())
}

fn main() -> ExitCode {
    let check = env::args().skip(1).any(|argument| argument == "--check");
    match run(check) {
        Ok(count) if check => {
            println!("OK: x-knowledge/tool-candidates.md は最新 ({count} 件)");
            ExitCode::SUCCESS
        }
        Ok(count) => {
            println!("生成: {count} 件");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded_string(value: &str) -> String {
        let mut out = String::from("\"");
        for ch in value.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    fn tool_json_with_notes(repo: &str, stars: u64, notes: &str) -> String {
        format!(
            "{{\"repo\":{},\"url\":{},\"integration_type\":{},\"stars\":{stars},\"license\":{},\"pushed_at\":{},\"health\":\"viable\",\"decision\":\"candidate\",\"inspection_level\":{},\"notes\":{}}}",
            encoded_string(repo),
            encoded_string(&format!("https://github.com/{repo}")),
            encoded_string("cli"),
            encoded_string("MIT"),
            encoded_string("2026-12-01"),
            encoded_string("readme_read"),
            encoded_string(notes),
        )
    }

    #[test]
    fn parse_tools_reports_json_and_missing_key_line_errors() {
        let err = parse_tools("{bad}\n").unwrap_err();
        assert!(err.starts_with("tools.jsonl:1: JSON不正"), "{err}");
        let missing = parse_tools("{\"repo\":\"a/b\"}\n").unwrap_err();
        assert!(
            missing.starts_with("tools.jsonl:1: 必須キー不足 ("),
            "{missing}"
        );
        assert!(missing.contains("url"), "{missing}");
    }

    #[test]
    fn render_sorts_by_stars_desc_then_repo_and_escapes_cells() {
        let text = [
            tool_json_with_notes("z/tie", 10, "a|b"),
            tool_json_with_notes("a/tie", 10, "line1\nline2\rx"),
            tool_json_with_notes("top/repo", 100, "ok"),
        ]
        .join("\n");
        let tools = parse_tools(&text).unwrap();
        let rendered = render_document(&tools, "2026-01-02T03:04:05+09:00").unwrap();
        let top = rendered.find("[top/repo]").unwrap();
        let a_tie = rendered.find("[a/tie]").unwrap();
        let z_tie = rendered.find("[z/tie]").unwrap();
        assert!(top < a_tie && a_tie < z_tie);
        assert!(rendered.contains("by: scripts/render-tools.rs"));
        assert!(rendered.contains("a\\|b"));
        assert!(rendered.contains("line1 line2 x"));
        assert!(!rendered.contains("line1\nline2"));
        assert!(rendered.ends_with('\n'));
    }

    #[test]
    fn format_jst_from_epoch_uses_plus_nine_hours() {
        assert_eq!(format_jst_from_epoch(0), "1970-01-01T09:00:00+09:00");
        assert_eq!(
            format_jst_from_epoch(1_767_225_600),
            "2026-01-01T09:00:00+09:00"
        );
    }

    #[test]
    fn content_lines_ignores_generated_metadata_but_not_content() {
        let a = "x\ngenerated:\n  by: scripts/render-tools.py\n  at: \"1\"\ny\n";
        let b = "x\ngenerated:\n  by: scripts/render-tools.rs\n  at: \"2\"\ny";
        assert_eq!(content_lines(a), content_lines(b));
        assert_ne!(content_lines(a), content_lines(&b.replace("y", "z")));
    }
}
