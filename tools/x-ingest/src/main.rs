//! X リンクの取り込み。GitHub Issue のコメントから x.com の URL を拾い、
//! FxTwitter API で本文を取得し、muse-hub の records.jsonl へ追記する。
//!
//! std のみ。外部クレートを使わない。

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const REPO: &str = "<owner>/muse-hub-template";
const ISSUE_TITLE: &str = "x-inbox";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => match run() {
            Ok(report) => {
                println!("{}", report);
                if report.new_count > 0 {
                    std::process::exit(0);
                }
            }
            Err(e) => {
                eprintln!("x-ingest: {e}");
                std::process::exit(1);
            }
        },
        Some("doctor") => doctor(),
        _ => {
            eprintln!("usage: x-ingest <run|doctor>");
            std::process::exit(2);
        }
    }
}

struct Report {
    new_count: usize,
    skipped: usize,
    failed: usize,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "new={} skipped={} failed={}",
            self.new_count, self.skipped, self.failed
        )
    }
}

fn run() -> Result<Report, String> {
    let root = hub_root()?;
    let records_path = root.join("x-knowledge/records.jsonl");
    let rejected_path = root.join("x-knowledge/rejected.jsonl");
    let known = load_known_ids(&[&records_path, &rejected_path])?;

    let issue_urls = fetch_issue_urls()?;
    let mut report = Report {
        new_count: 0,
        skipped: 0,
        failed: 0,
    };
    let mut appended = Vec::new();

    for url in issue_urls {
        let Some(tweet_id) = extract_tweet_id(&url) else {
            continue;
        };
        if known.contains(&tweet_id) {
            report.skipped += 1;
            continue;
        }
        match fetch_tweet(&url) {
            Ok(text) => {
                appended.push(record_line(&tweet_id, &url, &text));
                report.new_count += 1;
            }
            Err(_) => {
                appended.push(record_line(&tweet_id, &url, ""));
                report.failed += 1;
            }
        }
    }

    if !appended.is_empty() {
        if let Some(parent) = records_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&records_path)
            .map_err(|e| format!("open records: {e}"))?;
        for line in &appended {
            writeln!(f, "{line}").map_err(|e| format!("append: {e}"))?;
        }
    }
    Ok(report)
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
fn repo_slug() -> String {
    std::env::var("MUSE_HUB_REPO").unwrap_or_else(|_| REPO.to_string())
}

fn fetch_issue_urls() -> Result<Vec<String>, String> {
    let out = Command::new("gh")
        .args([
            "issue",
            "list",
            "-R",
            &repo_slug(),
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
    let Some(number) = first_number_field(&listing, "number") else {
        return Ok(Vec::new());
    };

    let out = Command::new("gh")
        .args([
            "issue",
            "view",
            &number,
            "-R",
            &repo_slug(),
            "--json",
            "comments",
        ])
        .output()
        .map_err(|e| format!("gh issue view: {e}"))?;
    if !out.status.success() {
        return Err("gh issue view failed".into());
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
    for token in text.split_whitespace() {
        // JSON 本文では `"body":"https://..."` のように前置きが付く。
        // 先頭一致ではなく、URL の開始位置を探して切り出す。
        let start = token
            .find("https://x.com/")
            .or_else(|| token.find("https://twitter.com/"));
        let Some(start) = start else { continue };
        let candidate = &token[start..];
        // 終端は区切り文字だけ。`.` は x.com のドットを壊すので含めない。
        let end = candidate
            .find(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | ',' | '(' | ')' | '[' | ']' | '<' | '>' | '。' | '、'
                ) || c.is_whitespace()
            })
            .unwrap_or(candidate.len());
        // 末尾に残る句読点だけ落とす。
        let url = candidate[..end].trim_end_matches(['.', ',', ';', ':']);
        if url.contains("/status/") {
            out.push(url.to_string());
        }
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

/// FxTwitter で投稿本文を取る。失敗したら空文字。
fn fetch_tweet(url: &str) -> Result<String, String> {
    let Some(tweet_id) = extract_tweet_id(url) else {
        return Err("no tweet id".into());
    };
    let user = url
        .trim_start_matches("https://x.com/")
        .trim_start_matches("https://twitter.com/")
        .split('/')
        .next()
        .unwrap_or("i");
    let api = format!("https://api.fxtwitter.com/{user}/status/{tweet_id}");

    let body = http_get(&api, Duration::from_secs(20))?;
    if !body.contains("\"code\":200") {
        return Err("fxtwitter did not return 200".into());
    }
    Ok(json_field(&body, "text").unwrap_or_default())
}

/// `curl` に委譲する。TLS と HTTP/2 を自前で実装しないため。
fn http_get(url: &str, timeout: Duration) -> Result<String, String> {
    let out = Command::new("curl")
        .args([
            "-s",
            "--max-time",
            &timeout.as_secs().to_string(),
            "-H",
            "Accept: application/json",
            url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err("curl failed".into());
    }
    let mut s = String::new();
    std::io::Cursor::new(out.stdout)
        .read_to_string(&mut s)
        .map_err(|e| format!("read: {e}"))?;
    Ok(s)
}

/// JSON 文字列フィールドを取り出す。`\"` を復元する。
fn json_field(json: &str, key: &str) -> Option<String> {
    // `"key":"v"` と `"key": "v"` の両方を受ける。手書き JSONL はスペース入りが多い。
    let key_needle = format!("\"{key}\"");
    let key_idx = json.find(&key_needle)?;
    let after_key = &json[key_idx + key_needle.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();
    let rest = after_colon.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Ok(n) = u32::from_str_radix(&hex, 16) {
                        if let Some(ch) = char::from_u32(n) {
                            out.push(ch);
                        }
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    None
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn record_line(tweet_id: &str, url: &str, text: &str) -> String {
    let truncated: String = text.chars().take(80).collect();
    let summary = json_escape(&truncated);
    let tweet_id = json_escape(tweet_id);
    let url = json_escape(url);
    format!(
        r#"{{"tweet_id":"{tweet_id}","url":"{url}","published_at":null,"captured_at":"{}","kind":"pattern","target":["shared"],"signal_quality":"unverified","verification_stage":"post_fetched","action_status":"triage","summary":"{summary}","extracted_urls":[],"linked_tools":[],"duplicate_of":null}}"#,
        now_iso()
    )
}

fn now_iso() -> String {
    let out = Command::new("date")
        .arg("+%Y-%m-%dT%H:%M:%S%:z")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00+00:00".into());
    out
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
    fn record_line_escapes_control_characters() {
        let line = record_line(
            "123",
            "https://x.com/a/status/123",
            "a\u{7}b\u{1}c\td\"e\\f",
        );
        assert!(!line.chars().any(|c| (c as u32) < 0x20), "{line}");
        assert!(line.contains("\\u0007"), "{line}");
        assert!(line.contains("\\u0001"), "{line}");
    }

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
        // records.jsonl は手書き由来でスペースが入る。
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
    fn builds_a_valid_record_line() {
        let line = record_line("123", "https://x.com/a/status/123", "summary text");
        assert!(line.contains("\"tweet_id\":\"123\""));
        assert!(line.contains("\"captured_at\":\"20"));
    }

    #[test]
    fn record_line_truncates_before_escaping() {
        let mut raw = "a".repeat(79);
        raw.push('"');
        raw.push_str("tail");
        let line = record_line("123", "https://x.com/a/status/123", &raw);
        let expected = format!("{}\"", "a".repeat(79));
        assert_eq!(
            json_field(&line, "summary").as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn record_line_escapes_control_chars() {
        let raw = "a\\b\"c\rd\te\nf";
        let line = record_line("123", "https://x.com/a/status/123", raw);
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
}
