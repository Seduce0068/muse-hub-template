//! X リンクの取り込み。GitHub Issue のコメントから x.com の URL を拾い、
//! X 公式 oEmbed API (`https://publish.x.com/oembed`) で本文を取得し、
//! 利用可能なら `gemini-decision` で `kind` を自動分類して muse-hub の records.jsonl へ追記する。
//!
//! std のみ。外部クレートを使わない。

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REPO: &str = "<owner>/muse-hub-template";
const ISSUE_TITLE: &str = "x-inbox";
const DEFAULT_KIND: &str = "pattern";
const TRIAGE_MIN_CONFIDENCE: f64 = 0.6;
const MAX_HTTP_BYTES: usize = 2 * 1024 * 1024;
const VALID_KINDS: [&str; 5] = ["artifact", "catalog", "pattern", "evidence", "noise"];
const TRIAGE_QUESTIONS_JSON: &str = r#"{"kind":{"type":"choice","instructions":"このX投稿を最も適切な1カテゴリに分類せよ","criteria":{"artifact":"具体的なツール・ライブラリ・CLI・リポジトリ・製品リリース紹介","catalog":"複数ツールやリソースの一覧・まとめ・比較リスト","pattern":"設計パターン・運用ノウハウ・プロンプト/ワークフロー手法","evidence":"ベンチマーク・実測データ・障害事例・検証レポート","noise":"挨拶・雑談・宣伝のみ・技術的価値が薄い投稿"}}}"#;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => {
            let no_triage = args.iter().skip(1).any(|a| a == "--no-triage")
                || std::env::var("X_INGEST_NO_TRIAGE")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
            match run(!no_triage) {
                Ok(report) => {
                    println!("{}", report);
                    std::process::exit(exit_code_for_report(&report));
                }
                Err(e) => {
                    eprintln!("x-ingest: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some("doctor") => doctor(),
        _ => {
            eprintln!("usage: x-ingest <run [--no-triage]|doctor>");
            std::process::exit(2);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Report {
    new_count: usize,
    triaged: usize,
    skipped: usize,
    failed: usize,
}

fn exit_code_for_report(report: &Report) -> i32 {
    if report.failed > 0 {
        1
    } else {
        0
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FetchError {
    Transient(String),
    Permanent(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Transient(msg) | FetchError::Permanent(msg) => f.write_str(msg),
        }
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "new={} triaged={} skipped={} failed={}",
            self.new_count, self.triaged, self.skipped, self.failed
        )
    }
}

fn run(enable_triage: bool) -> Result<Report, String> {
    let root = hub_root()?;
    let records_path = root.join("x-knowledge/records.jsonl");
    let rejected_path = root.join("x-knowledge/rejected.jsonl");
    let mut known = load_known_ids(&[&records_path, &rejected_path])?;
    let decision_bin = if enable_triage {
        find_gemini_decision()
    } else {
        None
    };

    let issue_urls = fetch_issue_urls()?;
    let (report, appended) =
        ingest_urls(
            &issue_urls,
            &mut known,
            fetch_tweet,
            |text| match decision_bin.as_deref() {
                Some(bin) if !text.trim().is_empty() => classify_kind(bin, text),
                _ => None,
            },
        );

    if !appended.is_empty() {
        let mut f = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&records_path)
            .map_err(|e| format!("open records: {e}"))?;
        let needs_leading_newline = match f.metadata() {
            Ok(meta) if meta.len() > 0 => {
                let mut last = [0u8; 1];
                f.seek(SeekFrom::End(-1)).is_ok()
                    && f.read_exact(&mut last).is_ok()
                    && last[0] != b'\n'
            }
            _ => false,
        };
        if needs_leading_newline {
            writeln!(f).map_err(|e| format!("append newline: {e}"))?;
        }
        for line in &appended {
            writeln!(f, "{line}").map_err(|e| format!("append: {e}"))?;
        }
    }
    Ok(report)
}

fn ingest_urls<F, C>(
    issue_urls: &[String],
    known: &mut HashSet<String>,
    mut fetcher: F,
    mut classifier: C,
) -> (Report, Vec<String>)
where
    F: FnMut(&str) -> Result<String, FetchError>,
    C: FnMut(&str) -> Option<&'static str>,
{
    let mut report = Report {
        new_count: 0,
        triaged: 0,
        skipped: 0,
        failed: 0,
    };
    let mut appended = Vec::new();

    for url in issue_urls {
        let Some(tweet_id) = extract_tweet_id(url) else {
            continue;
        };
        if known.contains(&tweet_id) {
            report.skipped += 1;
            continue;
        }
        known.insert(tweet_id.clone());
        match fetcher(url) {
            Ok(text) => {
                let kind = match classifier(&text) {
                    Some(k) => {
                        report.triaged += 1;
                        k
                    }
                    None => DEFAULT_KIND,
                };
                appended.push(record_line_with_kind(&tweet_id, url, &text, kind));
                report.new_count += 1;
            }
            Err(FetchError::Transient(err)) => {
                eprintln!(
                    "x-ingest: transient fetch failure for tweet {tweet_id} (will retry): {err}"
                );
                report.failed += 1;
            }
            Err(FetchError::Permanent(err)) => {
                eprintln!("x-ingest: fetch failed for tweet {tweet_id}: {err}");
                appended.push(record_line_with_stage(
                    &tweet_id,
                    url,
                    "",
                    DEFAULT_KIND,
                    "none",
                ));
                report.failed += 1;
            }
        }
    }
    (report, appended)
}

fn find_gemini_decision() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("GEMINI_DECISION") {
        let p = PathBuf::from(v);
        if p.is_file() {
            return Some(p);
        }
    }
    let home = std::env::var_os("HOME")?;
    let default_bin = PathBuf::from(home).join(".local/bin/gemini-decision");
    if default_bin.is_file() {
        Some(default_bin)
    } else {
        None
    }
}

/// `gemini-decision` で投稿本文の `kind` を自動分類する。
/// 失敗・低信頼度時は `None` を返し、呼び出し側で `DEFAULT_KIND` へフォールバックする。
fn classify_kind(bin: &Path, text: &str) -> Option<&'static str> {
    let mut child = Command::new(bin)
        .args(["--stdin", "--questions-json", TRIAGE_QUESTIONS_JSON])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_decision_kind(&stdout, TRIAGE_MIN_CONFIDENCE)
}

fn parse_decision_kind(json: &str, min_confidence: f64) -> Option<&'static str> {
    let choice = json_field(json, "choice")?;
    let canonical = VALID_KINDS.iter().copied().find(|&k| k == choice)?;
    if let Some(conf) = first_float_field(json, "confidence") {
        if conf < min_confidence {
            return None;
        }
    }
    Some(canonical)
}

fn first_float_field(json: &str, key: &str) -> Option<f64> {
    let needle = format!("\"{key}\"");
    let idx = json.find(&needle)?;
    let after_key = &json[idx + needle.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();
    let token: String = after_colon
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
        .collect();
    token.parse::<f64>().ok()
}

fn hub_root() -> Result<PathBuf, String> {
    if let Ok(v) = std::env::var("MUSE_HUB") {
        return Ok(PathBuf::from(v));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join("muse-hub"))
}

fn load_known_ids(paths: &[&Path]) -> Result<HashSet<String>, String> {
    let mut ids = HashSet::new();
    for path in paths {
        let f = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("open {}: {e}", path.display())),
        };
        for line in BufReader::new(f).lines() {
            let line = line.map_err(|e| format!("read {}: {e}", path.display()))?;
            if let Some(id) = json_field(&line, "tweet_id") {
                ids.insert(id);
            }
        }
    }
    Ok(ids)
}

/// `gh issue list` で x-inbox を探し、コメント本文から URL を拾う。
fn fetch_issue_urls() -> Result<Vec<String>, String> {
    let out = Command::new("gh")
        .args([
            "issue",
            "list",
            "-R",
            REPO,
            "--search",
            ISSUE_TITLE,
            "--state",
            "all",
            "--limit",
            "5",
            "--json",
            "number,title",
        ])
        .output()
        .map_err(|e| format!("gh issue list: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gh issue list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let title_marker = format!("\"title\":\"{}\"", ISSUE_TITLE);
    let Some(title_idx) = listing.find(&title_marker) else {
        return Ok(Vec::new());
    };
    let object_start = listing[..title_idx].rfind('{').unwrap_or(0);
    let object_end = listing[title_idx..]
        .find('}')
        .map(|i| title_idx + i)
        .unwrap_or(listing.len());
    let object = &listing[object_start..object_end];
    let number = first_number_field(object, "number");
    let Some(number) = number else {
        return Ok(Vec::new());
    };

    let out = Command::new("gh")
        .args(["issue", "view", &number, "-R", REPO, "--json", "comments"])
        .output()
        .map_err(|e| format!("gh issue view: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first_line = stderr.lines().next().unwrap_or("unknown error").trim();
        return Err(format!("gh issue view failed: {first_line}"));
    }
    let body = String::from_utf8_lossy(&out.stdout);
    Ok(extract_x_urls(&body))
}

fn first_number_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let idx = json.find(&needle)?;
    let rest = &json[idx + needle.len()..];
    let digits: String = rest
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

fn extract_x_urls(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        // JSON 本文では `"body":"https://...\nhttps://..."` のように複数 URL が
        // 空白なしで連なるため、文字列全体から全出現を前方スキャンする。
        let next_pos = [
            rest.find("https://x.com/"),
            rest.find("https://twitter.com/"),
        ]
        .into_iter()
        .flatten()
        .min();
        let Some(start) = next_pos else { break };
        let candidate = &rest[start..];
        // 終端は区切り文字と JSON エスケープ開始 (`\`)。`.` は x.com のドットを壊すので含めない。
        let end = candidate
            .find(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '\\' | ',' | '(' | ')' | '[' | ']' | '<' | '>' | '。' | '、'
                ) || c.is_whitespace()
                    || c.is_control()
            })
            .unwrap_or(candidate.len());
        // 末尾に残る句読点だけ落とす。
        let url = candidate[..end].trim_end_matches(['.', ',', ';', ':']);
        if extract_tweet_id(url).is_some() {
            out.push(url.to_string());
        }
        rest = &candidate[end.max(1)..];
    }
    out.sort();
    out.dedup();
    out
}

fn extract_tweet_id(url: &str) -> Option<String> {
    let idx = url.find("/status/")?;
    let rest = &url[idx + "/status/".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

fn percent_encode_query_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// X 公式 oEmbed API (`https://publish.x.com/oembed`) で投稿本文を取る。
/// 非公式プロキシやスクレイピングは使用しない。
fn canonical_tweet_url(url: &str) -> Result<String, String> {
    let Some(tweet_id) = extract_tweet_id(url) else {
        return Err("no tweet id".into());
    };
    let raw_user = url
        .strip_prefix("https://x.com/")
        .or_else(|| url.strip_prefix("https://twitter.com/"))
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("");
    let user = if !raw_user.is_empty()
        && raw_user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        raw_user
    } else {
        "i"
    };
    Ok(format!("https://x.com/{user}/status/{tweet_id}"))
}

fn fetch_tweet(url: &str) -> Result<String, FetchError> {
    let canonical = canonical_tweet_url(url).map_err(FetchError::Permanent)?;
    let encoded = percent_encode_query_value(&canonical);
    let api = format!("https://publish.x.com/oembed?url={encoded}&omit_script=true");

    let body = http_get(&api, Duration::from_secs(20))?;
    parse_oembed_text(&body)
}

fn parse_oembed_text(oembed_json: &str) -> Result<String, FetchError> {
    if json_field(oembed_json, "error").is_some() {
        return Err(FetchError::Permanent("oembed returned error".into()));
    }
    let html = json_field(oembed_json, "html")
        .ok_or_else(|| FetchError::Transient("oembed missing html field".into()))?;
    Ok(extract_oembed_paragraph(&html))
}

/// oEmbed の `html` フィールド内の `<p ...>...</p>` からプレーンテキストを抽出する。
fn extract_oembed_paragraph(html: &str) -> String {
    let Some(p_start) = html.find("<p") else {
        return String::new();
    };
    let after_p = &html[p_start..];
    let Some(gt_offset) = after_p.find('>') else {
        return String::new();
    };
    let content_start = &after_p[gt_offset + 1..];
    let raw = match content_start.find("</p>") {
        Some(end) => &content_start[..end],
        None => content_start,
    };

    // `<br>` / `<br/>` は空白へ変換し、その他の HTML タグを除去する。
    let mut stripped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                tag.push(tc);
            }
            let tag_norm = tag.trim().to_ascii_lowercase();
            if tag_norm == "br" || tag_norm == "br/" || tag_norm == "br /" {
                stripped.push(' ');
            }
        } else {
            stripped.push(c);
        }
    }

    decode_html_entities(&stripped).trim().to_string()
}

fn decode_html_entities(s: &str) -> String {
    // `&amp;` は最後にデコードし、`&amp;lt;` が `<` に二重デコードされるのを防ぐ。
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&mdash;", "—")
        .replace("&amp;", "&")
}

/// `curl` に委譲する。TLS と HTTP/2 を自前で実装しないため。
fn http_get(url: &str, timeout: Duration) -> Result<String, FetchError> {
    if !url.starts_with("https://") || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(FetchError::Permanent(
            "refusing non-HTTPS or malformed URL".into(),
        ));
    }
    let max_filesize = MAX_HTTP_BYTES.to_string();
    let timeout_secs = timeout.as_secs().to_string();
    let out = Command::new("curl")
        .args([
            "-q",
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "10",
            "--max-redirs",
            "5",
            "--max-time",
            &timeout_secs,
            "--max-filesize",
            &max_filesize,
            "-H",
            "Accept: application/json",
            "--",
            url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| FetchError::Transient(format!("curl: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(classify_curl_failure(out.status.code(), &stderr));
    }
    if out.stdout.len() > MAX_HTTP_BYTES {
        return Err(FetchError::Permanent(format!(
            "response exceeded {MAX_HTTP_BYTES} byte limit"
        )));
    }
    String::from_utf8(out.stdout).map_err(|e| FetchError::Transient(format!("read: {e}")))
}

fn classify_curl_failure(exit_code: Option<i32>, stderr: &str) -> FetchError {
    let first_line = stderr.lines().next().unwrap_or("curl failed").trim();
    let msg = format!("curl failed: {first_line}");
    match exit_code {
        Some(22) => match extract_http_status_from_curl_stderr(stderr) {
            Some(status) if (400..500).contains(&status) && status != 408 && status != 429 => {
                FetchError::Permanent(msg)
            }
            _ => FetchError::Transient(msg),
        },
        Some(3 | 63) => FetchError::Permanent(msg),
        _ => FetchError::Transient(msg),
    }
}

fn extract_http_status_from_curl_stderr(stderr: &str) -> Option<u16> {
    let marker = "returned error:";
    let idx = stderr.find(marker)?;
    let rest = stderr[idx + marker.len()..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() == 3 {
        digits.parse::<u16>().ok()
    } else {
        None
    }
}

/// JSON 文字列フィールドを取り出す。文字列リテラルをスキップする簡易スキャナにより、
/// 他の文字列値内の `"<key>"` に誤一致しない。`\"`・`\uXXXX`・UTF-16 サロゲートペアを復元する。
fn json_field(json: &str, key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] != b'"' {
            pos += 1;
            continue;
        }
        let (token, consumed) = parse_json_string(&json[pos..])?;
        pos += consumed;

        let mut next = pos;
        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        if next < bytes.len() && bytes[next] == b':' {
            next += 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if token == key && next < bytes.len() && bytes[next] == b'"' {
                let (val, _) = parse_json_string(&json[next..])?;
                return Some(val);
            }
            pos = next;
        }
    }
    None
}

fn parse_json_string(s: &str) -> Option<(String, usize)> {
    let rest = s.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, c)) = chars.next() {
        match c {
            '"' => return Some((out, 1 + idx + 1)),
            '\\' => match chars.next() {
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                Some((_, '/')) => out.push('/'),
                Some((_, 'b')) => out.push('\u{0008}'),
                Some((_, 'f')) => out.push('\u{000C}'),
                Some((_, 'n')) => out.push('\n'),
                Some((_, 'r')) => out.push('\r'),
                Some((_, 't')) => out.push('\t'),
                Some((_, 'u')) => {
                    let code = parse_hex4(&mut chars)?;
                    if (0xD800..=0xDBFF).contains(&code) {
                        let mut lookahead = chars.clone();
                        if matches!(lookahead.next(), Some((_, '\\')))
                            && matches!(lookahead.next(), Some((_, 'u')))
                        {
                            if let Some(low) = parse_hex4(&mut lookahead) {
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let combined = 0x10000
                                        + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                    if let Some(ch) = char::from_u32(combined) {
                                        out.push(ch);
                                    }
                                    chars = lookahead;
                                    continue;
                                }
                            }
                        }
                        out.push('\u{FFFD}');
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        out.push('\u{FFFD}');
                    } else if let Some(ch) = char::from_u32(code as u32) {
                        out.push(ch);
                    }
                }
                Some((_, other)) => out.push(other),
                None => return None,
            },
            other => out.push(other),
        }
    }
    None
}

fn parse_hex4(chars: &mut std::str::CharIndices<'_>) -> Option<u16> {
    let mut val: u16 = 0;
    for _ in 0..4 {
        let (_, ch) = chars.next()?;
        let digit = ch.to_digit(16)? as u16;
        val = (val << 4) | digit;
    }
    Some(val)
}

/// JSON 文字列の中身として安全な形へエスケープする（制御文字を含む）。
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn record_line_with_kind(tweet_id: &str, url: &str, text: &str, kind: &str) -> String {
    record_line_with_stage(tweet_id, url, text, kind, "post_fetched")
}

fn record_line_with_stage(
    tweet_id: &str,
    url: &str,
    text: &str,
    kind: &str,
    verification_stage: &str,
) -> String {
    let safe_kind = VALID_KINDS
        .iter()
        .copied()
        .find(|&k| k == kind)
        .unwrap_or(DEFAULT_KIND);
    let safe_stage = match verification_stage {
        "none" | "post_fetched" | "api_verified" | "primary_verified" => verification_stage,
        _ => "none",
    };
    let truncated: String = text.chars().take(80).collect();
    let summary = json_escape(&truncated);
    let url_escaped = json_escape(url);
    format!(
        r#"{{"tweet_id":"{tweet_id}","url":"{url_escaped}","published_at":null,"captured_at":"{}","kind":"{safe_kind}","target":["shared"],"signal_quality":"unverified","verification_stage":"{safe_stage}","action_status":"triage","summary":"{summary}","extracted_urls":[],"linked_tools":[],"duplicate_of":null}}"#,
        now_iso()
    )
}

/// 外部 `date` コマンドに依存しない UTC RFC 3339 タイムスタンプ生成（Linux/macOS/BSD 共通）。
fn now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_rfc3339(secs)
}

fn format_unix_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00")
}

fn doctor() {
    let checks: [(&str, &str); 4] = [
        ("curl", "--version"),
        ("gh", "--version"),
        ("git", "--version"),
        ("python3", "--version"),
    ];
    let mut ok = true;
    for (name, arg) in checks {
        let found = Command::new(name)
            .arg(arg)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        println!("{name}: {}", if found { "OK" } else { "NG" });
        if !found {
            ok = false;
        }
    }
    match find_gemini_decision() {
        Some(p) => println!("gemini-decision: OK ({})", p.display()),
        None => println!("gemini-decision: 未導入（kind は既定値 {DEFAULT_KIND} で記録）"),
    }
    match hub_root() {
        Ok(root) => {
            let records = root.join("x-knowledge/records.jsonl");
            println!(
                "hub: {} ({})",
                root.display(),
                if records.exists() {
                    "records あり"
                } else {
                    "records なし"
                }
            );
        }
        Err(e) => {
            println!("hub: NG ({e})");
            ok = false;
        }
    }
    std::process::exit(if ok { 0 } else { 1 });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_a_tweet_id() {
        assert_eq!(
            extract_tweet_id("https://x.com/foo/status/2128685734072861126").as_deref(),
            Some("2128685734072861126")
        );
    }

    #[test]
    fn rejects_a_url_without_status() {
        assert!(extract_tweet_id("https://x.com/foo").is_none());
    }

    #[test]
    fn extracts_x_urls_from_free_text() {
        let text = "see https://x.com/a/status/123 and (https://twitter.com/b/status/456).";
        let urls = extract_x_urls(text);
        assert_eq!(urls.len(), 2);
    }

    #[test]
    fn extracts_x_urls_from_issue_json() {
        // gh issue view の実際の形。前置きがあっても拾えること。
        let json =
            r#"{"comments":[{"body":"https://x.com/kalipusitkk/status/2128768773981131181"}]}"#;
        let urls = extract_x_urls(json);
        assert_eq!(urls.len(), 1);
        assert_eq!(
            urls[0],
            "https://x.com/kalipusitkk/status/2128768773981131181"
        );
    }

    #[test]
    fn reads_a_json_string_field() {
        let json = r#"{"tweet":{"text":"hello \"world\"","id":"1"}}"#;
        assert_eq!(json_field(json, "text").as_deref(), Some("hello \"world\""));
    }

    #[test]
    fn reads_a_field_with_a_space_after_the_colon() {
        let json = r#"{"tweet_id": "2128768773981131181", "kind": "pattern"}"#;
        assert_eq!(
            json_field(json, "tweet_id").as_deref(),
            Some("2128768773981131181")
        );
    }

    #[test]
    fn json_field_survives_surrounding_fields() {
        let line = r#"{"tweet_id": "2128768773981131181", "url": "https://x.com/a/status/2128768773981131181", "kind": "pattern"}"#;
        assert_eq!(
            json_field(line, "tweet_id").as_deref(),
            Some("2128768773981131181"),
            "keys before tweet_id must not confuse the scan"
        );
    }

    #[test]
    fn parses_official_oembed_response() {
        let sample = r#"{"url":"https:\/\/x.com\/jack\/status\/20","author_name":"jack","html":"\u003Cblockquote class=\"twitter-tweet\"\u003E\u003Cp lang=\"en\" dir=\"ltr\"\u003Ejust setting up &amp; testing\u003Cbr\u003E\u003Ca href=\"https:\/\/t.co\/x\"\u003Elink\u003C\/a\u003E\u003C\/p\u003E&mdash; jack\u003C\/blockquote\u003E","provider_name":"X"}"#;
        let text = parse_oembed_text(sample).expect("oembed should parse");
        assert_eq!(text, "just setting up & testing link");
    }

    #[test]
    fn decode_html_entities_does_not_double_decode_amp() {
        assert_eq!(decode_html_entities("&amp;lt;tag&amp;gt;"), "&lt;tag&gt;");
        assert_eq!(decode_html_entities("a &amp; b &lt; c"), "a & b < c");
    }

    #[test]
    fn rejects_oembed_error_payload() {
        let sample = r#"{"error":"Sorry, you are not authorized to see this status."}"#;
        assert!(parse_oembed_text(sample).is_err());
    }

    #[test]
    fn builds_a_valid_record_line() {
        let line = record_line_with_kind(
            "123",
            "https://x.com/a/status/123",
            "summary text",
            DEFAULT_KIND,
        );
        assert!(line.contains("\"tweet_id\":\"123\""));
        assert!(line.contains("\"captured_at\":\"20"));
        assert_eq!(
            json_field(&line, "verification_stage").as_deref(),
            Some("post_fetched")
        );
    }

    #[test]
    fn record_line_with_stage_records_failed_fetch_as_none() {
        let line = record_line_with_stage(
            "123",
            "https://x.com/a/status/123",
            "",
            DEFAULT_KIND,
            "none",
        );
        assert_eq!(
            json_field(&line, "verification_stage").as_deref(),
            Some("none")
        );
    }

    #[test]
    fn format_unix_rfc3339_produces_portable_utc_timestamps() {
        assert_eq!(format_unix_rfc3339(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(
            format_unix_rfc3339(1_765_977_600),
            "2025-12-17T13:20:00+00:00"
        );
    }

    #[test]
    fn http_get_rejects_non_https_urls() {
        assert!(http_get("http://publish.x.com/oembed", Duration::from_secs(1)).is_err());
        assert!(http_get("file:///etc/passwd", Duration::from_secs(1)).is_err());
    }

    #[test]
    fn record_line_with_kind_accepts_valid_and_falls_back_on_invalid() {
        let ok = record_line_with_kind("123", "https://x.com/a/status/123", "cli tool", "artifact");
        assert_eq!(json_field(&ok, "kind").as_deref(), Some("artifact"));
        let bad = record_line_with_kind("123", "https://x.com/a/status/123", "cli tool", "bogus");
        assert_eq!(json_field(&bad, "kind").as_deref(), Some("pattern"));
    }

    #[test]
    fn parses_gemini_decision_choice_with_confidence_threshold() {
        let high =
            r#"{"answers":{"kind":{"choice":"artifact","confidence":0.91,"type":"choice"}}}"#;
        assert_eq!(parse_decision_kind(high, 0.6), Some("artifact"));

        let low = r#"{"answers":{"kind":{"choice":"noise","confidence":0.42,"type":"choice"}}}"#;
        assert_eq!(parse_decision_kind(low, 0.6), None);

        let unknown =
            r#"{"answers":{"kind":{"choice":"other","confidence":0.95,"type":"choice"}}}"#;
        assert_eq!(parse_decision_kind(unknown, 0.6), None);
    }

    #[test]
    fn record_line_truncates_before_escaping() {
        let mut raw = "a".repeat(79);
        raw.push('"');
        raw.push_str("tail");
        let line = record_line_with_kind("123", "https://x.com/a/status/123", &raw, DEFAULT_KIND);
        let expected = format!("{}\"", "a".repeat(79));
        assert_eq!(
            json_field(&line, "summary").as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn record_line_escapes_control_chars() {
        let raw = "a\\b\"c\rd\te\nf";
        let line = record_line_with_kind("123", "https://x.com/a/status/123", raw, DEFAULT_KIND);
        assert!(line.contains(r#""summary":"a\\b\"c\rd\te\nf""#));
        assert_eq!(json_field(&line, "summary").as_deref(), Some(raw));
    }

    #[test]
    fn load_known_ids_reads_records_and_rejected() {
        let dir = std::env::temp_dir().join(format!("x_ingest_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("records.jsonl");
        let rej = dir.join("rejected.jsonl");
        let missing = dir.join("missing.jsonl");
        fs::write(&rec, "{\"tweet_id\": \"111\"}\n").unwrap();
        fs::write(&rej, "{\"tweet_id\": \"222\"}\n").unwrap();

        let ids = load_known_ids(&[&rec, &rej, &missing]).unwrap();
        assert!(ids.contains("111"));
        assert!(ids.contains("222"));
        assert_eq!(ids.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_multiple_json_newline_separated_x_urls() {
        let json = r#"{"comments":[{"body":"first https://x.com/alice/status/111\nhttps://twitter.com/bob/status/222\ntrailing text"}]}"#;
        let urls = extract_x_urls(json);
        assert_eq!(
            urls,
            vec![
                "https://twitter.com/bob/status/222",
                "https://x.com/alice/status/111",
            ]
        );
    }

    #[test]
    fn canonical_tweet_url_sanitizes_invalid_handles() {
        assert_eq!(
            canonical_tweet_url("https://x.com/alice_1/status/12345").unwrap(),
            "https://x.com/alice_1/status/12345"
        );
        assert_eq!(
            canonical_tweet_url("https://x.com/..bad/status/12345").unwrap(),
            "https://x.com/i/status/12345"
        );
        assert_eq!(
            canonical_tweet_url("https://x.com//status/12345").unwrap(),
            "https://x.com/i/status/12345"
        );
    }

    #[test]
    fn record_line_with_stage_matches_validate_schema() {
        for stage in ["none", "post_fetched", "api_verified", "primary_verified"] {
            let line =
                record_line_with_stage("123", "https://x.com/a/status/123", "ok", "pattern", stage);
            assert_eq!(
                json_field(&line, "verification_stage").as_deref(),
                Some(stage)
            );
        }
        let invalid = record_line_with_stage(
            "123",
            "https://x.com/a/status/123",
            "ok",
            "pattern",
            "hands_on",
        );
        assert_eq!(
            json_field(&invalid, "verification_stage").as_deref(),
            Some("none")
        );
    }

    #[test]
    fn json_field_decodes_utf16_surrogate_pairs() {
        let json = r#"{"text":"ship \uD83D\uDE80 and \uD83C\uDF89!"}"#;
        assert_eq!(
            json_field(json, "text").as_deref(),
            Some("ship \u{1F680} and \u{1F389}!")
        );
    }

    #[test]
    fn json_field_handles_unpaired_surrogates_without_losing_following_text() {
        let json = r#"{"text":"a\uD83Db\uDE80c"}"#;
        assert_eq!(
            json_field(json, "text").as_deref(),
            Some("a\u{FFFD}b\u{FFFD}c")
        );
    }

    #[test]
    fn json_field_ignores_key_occurrences_inside_string_values() {
        let json =
            r#"{"summary":"quoted \"tweet_id\":\"fake\" inside value","tweet_id":"real-999"}"#;
        assert_eq!(json_field(json, "tweet_id").as_deref(), Some("real-999"));
    }

    #[test]
    fn parse_oembed_text_does_not_mistake_error_text_in_html_for_error_field() {
        let sample = r#"{"html":"<p>fixing \"error\": \"timeout\" in prod</p>"}"#;
        assert_eq!(
            parse_oembed_text(sample).unwrap(),
            r#"fixing "error": "timeout" in prod"#
        );
    }

    #[test]
    fn exit_code_is_nonzero_when_any_fetch_failed() {
        assert_eq!(
            exit_code_for_report(&Report {
                new_count: 2,
                triaged: 1,
                skipped: 0,
                failed: 0,
            }),
            0
        );
        assert_eq!(
            exit_code_for_report(&Report {
                new_count: 2,
                triaged: 1,
                skipped: 0,
                failed: 1,
            }),
            1
        );
        assert_eq!(
            exit_code_for_report(&Report {
                new_count: 0,
                triaged: 0,
                skipped: 3,
                failed: 1,
            }),
            1
        );
    }

    #[test]
    fn classify_curl_failure_distinguishes_transient_and_permanent() {
        assert!(matches!(
            classify_curl_failure(Some(28), "curl: (28) Operation timed out"),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_curl_failure(Some(7), "curl: (7) Failed to connect"),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_curl_failure(Some(6), "curl: (6) Could not resolve host"),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_curl_failure(Some(22), "curl: (22) The requested URL returned error: 429"),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_curl_failure(Some(22), "curl: (22) The requested URL returned error: 503"),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_curl_failure(Some(22), "curl: (22) The requested URL returned error: 408"),
            FetchError::Transient(_)
        ));
        assert!(matches!(
            classify_curl_failure(Some(22), "curl: (22) The requested URL returned error: 404"),
            FetchError::Permanent(_)
        ));
        assert!(matches!(
            classify_curl_failure(Some(22), "curl: (22) The requested URL returned error: 403"),
            FetchError::Permanent(_)
        ));
    }

    #[test]
    fn ingest_urls_does_not_append_transient_failures_but_appends_permanent_ones() {
        let urls = vec![
            "https://x.com/a/status/101".to_string(),
            "https://x.com/a/status/102".to_string(),
            "https://x.com/a/status/103".to_string(),
        ];
        let mut known = HashSet::new();
        let (report, appended) = ingest_urls(
            &urls,
            &mut known,
            |url| {
                if url.ends_with("101") {
                    Ok("useful rust cli".to_string())
                } else if url.ends_with("102") {
                    Err(FetchError::Transient("curl failed: 429".into()))
                } else {
                    Err(FetchError::Permanent("curl failed: 404".into()))
                }
            },
            |_| Some("artifact"),
        );

        assert_eq!(
            report,
            Report {
                new_count: 1,
                triaged: 1,
                skipped: 0,
                failed: 2,
            }
        );
        assert_eq!(appended.len(), 2);
        assert_eq!(json_field(&appended[0], "tweet_id").as_deref(), Some("101"));
        assert_eq!(
            json_field(&appended[0], "verification_stage").as_deref(),
            Some("post_fetched")
        );
        assert_eq!(json_field(&appended[1], "tweet_id").as_deref(), Some("103"));
        assert_eq!(
            json_field(&appended[1], "verification_stage").as_deref(),
            Some("none")
        );
    }
}
