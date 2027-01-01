#![forbid(unsafe_code)]
#![deny(warnings)]

//! Unit tests for `scripts/validate.rs` URL, type, and duplicate hardening.

#[path = "validate.rs"]
mod validate;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("muse-hub-validate-{}-{}-{}", std::process::id(), id, label);
        let mut path = env::temp_dir().join(&name);
        if fs::create_dir_all(&path).is_err() {
            path = PathBuf::from("/tmp").join(&name);
            fs::create_dir_all(&path).expect("create temp dir");
        }
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn json_string(value: &str) -> String {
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

fn valid_record_full(tweet_id_json: &str, url: &str, extracted_urls_json: &str) -> String {
    format!(
        "{{\"tweet_id\": {tweet_id_json}, \"url\": {}, \"captured_at\": \"2026-12-19T00:00:00Z\", \"kind\": \"artifact\", \"target\": [\"agent\"], \"signal_quality\": \"primary\", \"verification_stage\": \"api_verified\", \"action_status\": \"triage\", \"summary\": \"sample\", \"extracted_urls\": {extracted_urls_json}}}",
        json_string(url)
    )
}

fn record_with_urls(tweet_id_json: &str, url: &str, urls: &[&str]) -> String {
    let extracted_urls_json = format!(
        "[{}]",
        urls.iter()
            .map(|url| json_string(url))
            .collect::<Vec<_>>()
            .join(", ")
    );
    valid_record_full(tweet_id_json, url, &extracted_urls_json)
}

fn write_repo(root: &Path, index: &str, records: &[String], tools: &[String], rejected: &[String]) {
    fs::write(root.join("index.md"), index).expect("write index.md");
    let xk = root.join("x-knowledge");
    fs::create_dir_all(&xk).expect("create x-knowledge");
    let files: [(&str, &[String]); 3] = [
        ("records.jsonl", records),
        ("tools.jsonl", tools),
        ("rejected.jsonl", rejected),
    ];
    for (name, items) in files {
        let mut content = String::new();
        for item in items {
            content.push_str(item);
            content.push('\n');
        }
        fs::write(xk.join(name), content).expect("write jsonl");
    }
}

#[test]
fn test_valid_repo_passes() {
    let temp = TempDir::new("valid");
    write_repo(
        temp.path(),
        "`x-knowledge/records.jsonl`\n",
        &[valid_record_full(
            "\"1001\"",
            "https://x.com/user/status/1001",
            "[\"https://example.com/doc\"]",
        )],
        &[
            "{\"repo\": \"org/tool\", \"url\": \"https://github.com/org/tool\", \"source_tweet_ids\": [\"1001\"]}"
                .to_string(),
        ],
        &["{\"tweet_id\": \"2002\"}".to_string()],
    );
    let (errors, counts) = validate::validate_repo(temp.path());
    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(counts, (1, 1, 1));
}

#[test]
fn test_rejects_unsafe_url_schemes_and_control_chars() {
    let temp = TempDir::new("unsafe-url");
    let records = vec![
        record_with_urls("\"1\"", "javascript:alert(1)", &[]),
        record_with_urls(
            "\"2\"",
            "https://x.com/user/status/2",
            &["file:///etc/passwd"],
        ),
        record_with_urls(
            "\"3\"",
            "https://x.com/user/status/3",
            &["https://example.com/a\nb"],
        ),
    ];
    let tools = vec![
        "{\"repo\": \"org/bad\", \"url\": \"data:text/html,hi\", \"source_tweet_ids\": [\"1\"]}"
            .to_string(),
    ];
    write_repo(temp.path(), "", &records, &tools, &[]);
    let (errors, _) = validate::validate_repo(temp.path());
    let has = |needle: &str| errors.iter().any(|error| error.contains(needle));
    assert!(has("1: url"), "{:?}", errors);
    assert!(has("2: extracted_urls"), "{:?}", errors);
    assert!(has("3: extracted_urls"), "{:?}", errors);
    assert!(has("org/bad: url"), "{:?}", errors);
}

#[test]
fn test_unhashable_tweet_id_does_not_crash() {
    let temp = TempDir::new("unhashable");
    let record = valid_record_full("[\"unhashable\"]", "https://x.com/user/status/1001", "[]");
    let tools = vec![
        "{\"repo\": \"org/tool\", \"url\": \"https://github.com/org/tool\", \"source_tweet_ids\": [[\"bad\"]]}"
            .to_string(),
    ];
    let rejected = vec!["{\"tweet_id\": {\"bad\": 1}}".to_string()];
    write_repo(temp.path(), "", &[record], &tools, &rejected);
    let (errors, _) = validate::validate_repo(temp.path());
    assert_eq!(errors.len(), 3, "{:?}", errors);
}

#[test]
fn test_duplicate_rejected_tweet_id_reported() {
    let temp = TempDir::new("duplicate-rejected");
    let rejected = vec![
        "{\"tweet_id\": \"9001\"}".to_string(),
        "{\"tweet_id\": \"9001\"}".to_string(),
    ];
    write_repo(temp.path(), "", &[], &[], &rejected);
    let (errors, _) = validate::validate_repo(temp.path());
    assert!(
        errors
            .iter()
            .any(|error| error.contains("rejected 内で tweet_id 重複")),
        "{:?}",
        errors
    );
}

#[test]
fn test_is_safe_http_url_rejects_malformed_ipv6_and_hostless() {
    for bad in [
        "http://[::1",
        "http://[bad]/x",
        "https://@/x",
        "https://:443",
        "https://example.com:99999/x",
    ] {
        assert!(
            !validate::is_safe_http_url_str(bad),
            "expected reject: {}",
            bad
        );
    }
    assert!(validate::is_safe_http_url_str("https://[::1]:8443/ok"));
}

#[test]
fn test_index_reference_outside_root_and_missing() {
    let temp = TempDir::new("index-refs");
    write_repo(
        temp.path(),
        "`missing/file.py` `../outside.md` `scripts/missing.rs`\n",
        &[],
        &[],
        &[],
    );
    let (errors, _) = validate::validate_repo(temp.path());
    let has = |needle: &str| errors.iter().any(|error| error.contains(needle));
    assert!(
        has("index.md の参照先が無い: missing/file.py"),
        "{:?}",
        errors
    );
    assert!(
        has("index.md の参照がリポジトリ範囲外: ../outside.md"),
        "{:?}",
        errors
    );
    assert!(
        has("index.md の参照先が無い: scripts/missing.rs"),
        "{:?}",
        errors
    );
}

#[test]
fn test_url_validation_rejects_nfkc_delimiters_and_accepts_ipvfuture() {
    assert!(!validate::is_safe_http_url_str(
        "http://exa\u{2100}mple.com/x"
    ));
    assert!(!validate::is_safe_http_url_str(
        "https://ex\u{FF0F}ample.com/x"
    ));
    assert!(validate::is_safe_http_url_str("https://[v1.fe80::1]/x"));
    assert!(validate::is_safe_http_url_str("https://例え.jp/x"));
}

#[test]
fn test_malformed_jsonl_reports_line_errors() {
    let temp = TempDir::new("malformed-jsonl");
    let cases = [
        "{\"tweet_id\": \"1\"",                // unterminated object
        "{\"tweet_id\": \"1\"} trailing",     // trailing garbage
        "{\"a\": \"\\q\"}",                   // invalid escape
        "{\"a\": \"\\uD800\"}",               // lone surrogate
        "{\"a\": 1,}",                        // trailing comma
        "[1,2,]",                             // trailing comma in array
    ];
    for (i, bad) in cases.iter().enumerate() {
        let root = temp.path().join(format!("case-{i}"));
        fs::create_dir_all(&root).unwrap();
        write_repo(
            &root,
            "`x-knowledge/records.jsonl`\n",
            &[bad.to_string()],
            &[],
            &[],
        );
        let (errors, _) = validate::validate_repo(&root);
        assert!(
            errors.iter().any(|e| e.contains("records.jsonl:1: JSON不正")),
            "case {} should report JSON不正, got: {:?}",
            i,
            errors
        );
    }
}

#[test]
fn test_jsonl_skips_blank_lines() {
    let temp = TempDir::new("blank-lines");
    let xk = temp.path().join("x-knowledge");
    fs::create_dir_all(&xk).unwrap();
    fs::write(temp.path().join("index.md"), "`x-knowledge/records.jsonl`\n").unwrap();
    let content = format!("\n{}\n\n", valid_record_full("\"1001\"", "https://x.com/user/status/1001", "[]"));
    fs::write(xk.join("records.jsonl"), content).unwrap();
    fs::write(xk.join("tools.jsonl"), "").unwrap();
    fs::write(xk.join("rejected.jsonl"), "").unwrap();
    let (errors, counts) = validate::validate_repo(temp.path());
    assert_eq!(errors, Vec::<String>::new());
    assert_eq!(counts, (1, 0, 0));
}
