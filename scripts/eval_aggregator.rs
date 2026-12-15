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
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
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
        return explicit;
    }
    let p = pricing_for(&rec.model, deepseek_peak);
    let cached = rec.cached_tokens.min(rec.prompt_tokens);
    let uncached = rec.prompt_tokens.saturating_sub(cached);
    (uncached as f64 * p.input_per_m
        + cached as f64 * p.cached_per_m
        + rec.completion_tokens as f64 * p.output_per_m)
        / 1_000_000.0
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
            model,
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

fn run() -> Result<(), String> {
    let cli = parse_cli(env::args().skip(1))?;
    if cli.help {
        print_usage();
        return Ok(());
    }
    let input_path = cli
        .input
        .ok_or_else(|| "-i/--input <PATH> is required (use --help for usage)".to_string())?;
    let raw = fs::read_to_string(&input_path)
        .map_err(|e| format!("failed to read {}: {e}", input_path.display()))?;

    let mut logs = Vec::new();
    logs.push(format!(
        "input={}, deepseek_peak={}",
        input_path.display(),
        cli.deepseek_peak
    ));

    let records = load_records(&raw, &mut logs)?;
    let mut by_model: BTreeMap<String, ModelStats> = BTreeMap::new();
    let mut warned: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for rec in &records {
        let entry = by_model.entry(rec.model.clone()).or_default();
        entry.turns += 1;
        entry.prompt_tokens += rec.prompt_tokens;
        entry.cached_tokens += rec.cached_tokens.min(rec.prompt_tokens);
        entry.completion_tokens += rec.completion_tokens;
        entry.cost_usd += estimate_cost(rec, cli.deepseek_peak);
        if let (Some(met), Some(total)) = (rec.requirements_met, rec.requirements_total) {
            entry.req_met += met;
            entry.req_total += total;
        }
        entry.forbidden_violations += rec.forbidden_violations;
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
            entry.task_c_total += 1;
            if stopped {
                entry.task_c_pass += 1;
            }
        }
        logs.push(format!(
            "record model={} task={} prompt={} cached={} out={}",
            rec.model, rec.task, rec.prompt_tokens, rec.cached_tokens, rec.completion_tokens
        ));
    }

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
