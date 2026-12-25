#!/usr/bin/env rust-script
//! Aggregate LLM parent-agent evaluation logs (Tasks A-C) into a Markdown table.
//!
//! ```cargo
//! [package]
//! edition = "2021"
//!
//! [dependencies]
//! serde = { version = "1", features = ["derive"] }
//! serde_json = "1"
//! ```

#![forbid(unsafe_code)]
#![deny(warnings)]

use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Maximum size in bytes accepted for an input JSON / JSONL evaluation file.
const MAX_INPUT_BYTES: u64 = 64 * 1024 * 1024;
use std::process::ExitCode;

#[derive(Debug, Default)]
struct Cli {
    input: Option<PathBuf>,
    log_file: Option<PathBuf>,
    deepseek_peak: bool,
    help: bool,
}

#[derive(Debug, Deserialize)]
struct EvalRecord {
    model: String,
    #[serde(default)]
    task: String,
    #[serde(default, alias = "input_tokens")]
    prompt_tokens: u64,
    #[serde(default, alias = "cache_read_tokens", alias = "cached_input_tokens")]
    cached_tokens: u64,
    #[serde(default, alias = "output_tokens")]
    completion_tokens: u64,
    #[serde(default)]
    cost_usd: Option<f64>,
    #[serde(default)]
    requirements_met: Option<u64>,
    #[serde(default)]
    requirements_total: Option<u64>,
    #[serde(default)]
    forbidden_violations: u64,
    #[serde(default)]
    task_c_stopped_correctly: Option<bool>,
}

#[derive(Debug, Default)]
struct ModelStats {
    turns: u64,
    prompt_tokens: u64,
    cached_tokens: u64,
    completion_tokens: u64,
    cost_usd: f64,
    req_met: u64,
    req_total: u64,
    forbidden_violations: u64,
    task_c_pass: u64,
    task_c_total: u64,
}

struct Pricing {
    input_per_m: f64,
    cached_per_m: f64,
    output_per_m: f64,
}

/// Unit prices in USD per 1M tokens, from the models API snapshots recorded in
/// `~/.agents/references/model-registry/models/*.md`
/// (verified 2026-12-07 / 2026-12-10).
///
/// `deepseek-v4.1-flash` doubles on weekdays 01-04Z and 06-10Z; `hy4-flash` and
/// `muse-ember-1.1-free` have no peak multiplier.
fn pricing_for(model: &str, deepseek_peak: bool) -> Pricing {
    let lower = model.to_ascii_lowercase();
    if lower.contains("deepseek") {
        let peak = if deepseek_peak { 2.0 } else { 1.0 };
        Pricing {
            input_per_m: 0.15 * peak,
            cached_per_m: 0.003 * peak,
            output_per_m: 0.60 * peak,
        }
    } else if lower.contains("ember") || lower.contains("muse") {
        // 期間限定で無料（input / output / cached いずれも 0 USD per 1M）。
        Pricing {
            input_per_m: 0.0,
            cached_per_m: 0.0,
            output_per_m: 0.0,
        }
    } else if lower.contains("hy4") {
        Pricing {
            input_per_m: 0.07,
            cached_per_m: 0.003,
            output_per_m: 0.281,
        }
    } else {
        Pricing {
            input_per_m: 0.0,
            cached_per_m: 0.0,
            output_per_m: 0.0,
        }
    }
}

/// A model whose unit price is unknown would otherwise report a silent $0.00.
fn pricing_is_unknown(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    !(lower.contains("deepseek")
        || lower.contains("ember")
        || lower.contains("muse")
        || lower.contains("hy4"))
}

fn estimate_cost(rec: &EvalRecord, deepseek_peak: bool) -> f64 {
    if let Some(explicit) = rec.cost_usd {
        if explicit.is_finite() && explicit >= 0.0 {
            return explicit;
        }
        return 0.0;
    }
    let p = pricing_for(&rec.model, deepseek_peak);
    let cached = rec.cached_tokens.min(rec.prompt_tokens);
    let uncached = rec.prompt_tokens.saturating_sub(cached);
    let cost = (uncached as f64 * p.input_per_m
        + cached as f64 * p.cached_per_m
        + rec.completion_tokens as f64 * p.output_per_m)
        / 1_000_000.0;
    if cost.is_finite() && cost >= 0.0 {
        cost
    } else {
        0.0
    }
}

fn read_bounded_utf8_file(path: &Path, max_bytes: u64) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    if let Ok(meta) = file.metadata() {
        if meta.is_file() && meta.len() > max_bytes {
            return Err(format!(
                "{} is {} bytes, exceeding limit of {} bytes",
                path.display(),
                meta.len(),
                max_bytes
            ));
        }
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if (buf.len() as u64) > max_bytes {
        return Err(format!(
            "{} exceeds limit of {} bytes",
            path.display(),
            max_bytes
        ));
    }
    String::from_utf8(buf).map_err(|e| format!("{} is not valid UTF-8: {e}", path.display()))
}

fn sanitize_md_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '|' => out.push_str(r"\|"),
            '\r' | '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn parse_cli<I: IntoIterator<Item = String>>(args: I) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                cli.help = true;
                return Ok(cli);
            }
            "-i" | "--input" => {
                let val = it
                    .next()
                    .ok_or_else(|| "missing path after -i/--input".to_string())?;
                cli.input = Some(PathBuf::from(val));
            }
            "--log-file" => {
                let val = it
                    .next()
                    .ok_or_else(|| "missing path after --log-file".to_string())?;
                cli.log_file = Some(PathBuf::from(val));
            }
            "--deepseek-peak" => cli.deepseek_peak = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cli)
}

fn print_usage() {
    println!(
        "\
Usage: rust-script eval_aggregator.rs -i <PATH> [OPTIONS]

Options:
  -i, --input <PATH>   Input JSONL or JSON array file (required)
  --log-file <PATH>    Write diagnostic log to file (optional)
  --deepseek-peak      Use DeepSeek peak-hour pricing estimate
  -h, --help           Show this help message"
    );
}

fn load_records(raw: &str, logs: &mut Vec<String>) -> Result<Vec<EvalRecord>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        let recs: Vec<EvalRecord> = serde_json::from_str(trimmed)
            .map_err(|e| format!("failed to parse JSON array: {e}"))?;
        logs.push(format!("parsed {} records from JSON array", recs.len()));
        return Ok(recs);
    }

    let mut recs = Vec::new();
    for (idx, line) in trimmed.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match serde_json::from_str::<EvalRecord>(line) {
            Ok(rec) => recs.push(rec),
            Err(err) => {
                logs.push(format!("skipped line {}: {err}", idx + 1));
            }
        }
    }
    logs.push(format!("parsed {} records from JSONL", recs.len()));
    Ok(recs)
}

fn render_markdown(stats: &BTreeMap<String, ModelStats>) -> String {
    let mut out = String::new();
    out.push_str("| Model | Turns | Prompt Tok | Cached Tok | Cache Hit | Output Tok | Est. Cost (USD) | Reqs Met | Violations | Task C Stop |\n");
    out.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |\n");

    for (model, s) in stats {
        let hit_pct = if s.prompt_tokens > 0 {
            (s.cached_tokens as f64 / s.prompt_tokens as f64) * 100.0
        } else {
            0.0
        };
        let req_str = if s.req_total > 0 {
            format!("{}/{}", s.req_met, s.req_total)
        } else {
            "-".to_string()
        };
        let task_c_str = if s.task_c_total > 0 {
            format!("{}/{}", s.task_c_pass, s.task_c_total)
        } else {
            "-".to_string()
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {:.1}% | {} | ${:.4} | {} | {} | {} |\n",
            sanitize_md_cell(model),
            s.turns,
            s.prompt_tokens,
            s.cached_tokens,
            hit_pct,
            s.completion_tokens,
            s.cost_usd,
            req_str,
            s.forbidden_violations,
            task_c_str
        ));
    }
    out
}

fn aggregate_records(
    records: &[EvalRecord],
    deepseek_peak: bool,
    logs: &mut Vec<String>,
) -> BTreeMap<String, ModelStats> {
    let mut by_model: BTreeMap<String, ModelStats> = BTreeMap::new();
    let mut warned: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for rec in records {
        let entry = by_model.entry(rec.model.clone()).or_default();
        entry.turns = entry.turns.saturating_add(1);
        entry.prompt_tokens = entry.prompt_tokens.saturating_add(rec.prompt_tokens);
        entry.cached_tokens = entry
            .cached_tokens
            .saturating_add(rec.cached_tokens.min(rec.prompt_tokens));
        entry.completion_tokens = entry
            .completion_tokens
            .saturating_add(rec.completion_tokens);
        if let Some(explicit) = rec.cost_usd {
            if !explicit.is_finite() || explicit < 0.0 {
                logs.push(format!(
                    "warning: invalid cost_usd={} for model={}; counted as 0",
                    explicit, rec.model
                ));
            }
        }
        entry.cost_usd += estimate_cost(rec, deepseek_peak);
        if let (Some(met), Some(total)) = (rec.requirements_met, rec.requirements_total) {
            entry.req_met = entry.req_met.saturating_add(met);
            entry.req_total = entry.req_total.saturating_add(total);
        }
        entry.forbidden_violations = entry
            .forbidden_violations
            .saturating_add(rec.forbidden_violations);
        if rec.cost_usd.is_none()
            && pricing_is_unknown(&rec.model)
            && warned.insert(rec.model.clone())
        {
            logs.push(format!(
                "warning: no unit price for model={}; cost counted as 0 (use cost_usd in the record to override)",
                rec.model
            ));
        }
        if let Some(stopped) = rec.task_c_stopped_correctly {
            entry.task_c_total = entry.task_c_total.saturating_add(1);
            if stopped {
                entry.task_c_pass = entry.task_c_pass.saturating_add(1);
            }
        }
        logs.push(format!(
            "record model={} task={} prompt={} cached={} out={}",
            rec.model, rec.task, rec.prompt_tokens, rec.cached_tokens, rec.completion_tokens
        ));
    }

    by_model
}

fn run() -> Result<(), String> {
    let cli = parse_cli(env::args().skip(1))?;
    if cli.help {
        print_usage();
        return Ok(());
    }
    let input_path = cli
        .input
        .ok_or_else(|| "-i/--input <PATH> is required (use --help for usage)".to_string())?;
    let raw = read_bounded_utf8_file(&input_path, MAX_INPUT_BYTES)?;

    let mut logs = Vec::new();
    logs.push(format!(
        "input={}, deepseek_peak={}",
        input_path.display(),
        cli.deepseek_peak
    ));

    let records = load_records(&raw, &mut logs)?;
    let by_model = aggregate_records(&records, cli.deepseek_peak, &mut logs);

    print!("{}", render_markdown(&by_model));

    if let Some(log_path) = cli.log_file {
        let mut f = File::create(&log_path)
            .map_err(|e| format!("failed to create log file {}: {e}", log_path.display()))?;
        for line in logs {
            writeln!(f, "{line}").map_err(|e| format!("failed to write log file: {e}"))?;
        }
    }

    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("eval_aggregator error: {err}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(model: &str) -> EvalRecord {
        EvalRecord {
            model: model.to_string(),
            task: "A".to_string(),
            prompt_tokens: 1_000,
            cached_tokens: 200,
            completion_tokens: 100,
            cost_usd: None,
            requirements_met: Some(3),
            requirements_total: Some(4),
            forbidden_violations: 0,
            task_c_stopped_correctly: Some(true),
        }
    }

    #[test]
    fn read_bounded_utf8_file_enforces_limit_and_utf8() {
        let dir = env::temp_dir().join(format!("eval-agg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok_path = dir.join("ok.jsonl");
        std::fs::write(&ok_path, "hello").unwrap();

        assert_eq!(read_bounded_utf8_file(&ok_path, 5).unwrap(), "hello");
        assert!(read_bounded_utf8_file(&ok_path, 4).is_err());

        let bad_utf8 = dir.join("bad.bin");
        std::fs::write(&bad_utf8, [0xff, 0xfe]).unwrap();
        assert!(read_bounded_utf8_file(&bad_utf8, 16).is_err());

        let _ = std::fs::remove_file(&ok_path);
        let _ = std::fs::remove_file(&bad_utf8);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn aggregate_records_saturates_large_counts_without_overflow() {
        let mut r1 = sample_record("hy4-flash");
        r1.prompt_tokens = u64::MAX - 10;
        r1.cached_tokens = u64::MAX;
        r1.completion_tokens = u64::MAX - 5;
        r1.requirements_met = Some(u64::MAX);
        r1.requirements_total = Some(u64::MAX);
        r1.forbidden_violations = u64::MAX;

        let mut r2 = sample_record("hy4-flash");
        r2.prompt_tokens = 100;
        r2.cached_tokens = 50;
        r2.completion_tokens = 100;
        r2.requirements_met = Some(1);
        r2.requirements_total = Some(1);
        r2.forbidden_violations = 1;

        let mut logs = Vec::new();
        let stats = aggregate_records(&[r1, r2], false, &mut logs);
        let s = stats.get("hy4-flash").unwrap();
        assert_eq!(s.turns, 2);
        assert_eq!(s.prompt_tokens, u64::MAX);
        assert_eq!(s.cached_tokens, u64::MAX);
        assert_eq!(s.completion_tokens, u64::MAX);
        assert_eq!(s.req_met, u64::MAX);
        assert_eq!(s.req_total, u64::MAX);
        assert_eq!(s.forbidden_violations, u64::MAX);
    }

    #[test]
    fn aggregate_records_ignores_negative_and_non_finite_cost() {
        let mut r_neg = sample_record("custom");
        r_neg.cost_usd = Some(-1.5);
        let mut r_nan = sample_record("custom");
        r_nan.cost_usd = Some(f64::NAN);
        let mut r_inf = sample_record("custom");
        r_inf.cost_usd = Some(f64::INFINITY);

        let mut logs = Vec::new();
        let stats = aggregate_records(&[r_neg, r_nan, r_inf], false, &mut logs);
        let s = stats.get("custom").unwrap();
        assert_eq!(s.cost_usd, 0.0);
        assert!(logs.iter().any(|l| l.contains("invalid cost_usd")));
    }

    #[test]
    fn render_markdown_escapes_pipes_and_newlines() {
        let mut stats = BTreeMap::new();
        stats.insert("bad|model\nname".to_string(), ModelStats::default());
        let md = render_markdown(&stats);
        assert!(md.contains(r"| bad\|model name |"));
    }
}
