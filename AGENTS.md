# AGENTS.md — muse-hub-template

## Tier 0 Public Template Boundary

- **Repository:** `muse-hub-template` — sanitized Tier 0 public template for
  multi-harness shared context, skills, and companion tools (`pc-cli`,
  `remote-mcp`, `x-ingest`).
- **Sanitization rules:** never commit personal knowledge entries, real
  domains, Tailscale hostnames/IPs, local absolute paths, or credentials. Keep
  placeholders such as `<owner>` intact.
- Private knowledge-base records and host-specific state belong exclusively in
  downstream private forks (Tier 1+), never in this repository.

## Repository Layout

- `index.md` / `context.md` — curated entry index and shared multi-harness context
- `scripts/` — validation (`validate.py`), rendering (`render-tools.py`), and
  Rust/shell companion CLIs (`pc-cli.rs`, `remote-mcp.rs`, `eval_aggregator.rs`, `cross-harness-merge.rs`)
- `skills/` — reusable agent skill definitions (`skills/last30days/`)
- `tools/x-ingest/` — Rust ingestion utility and sample systemd units
- `x-knowledge/` — JSONL schemas/stores (`records.jsonl`, `tools.jsonl`,
  `rejected.jsonl`) and generated `tool-candidates.md`

## Local Validation Commands

Run these before opening a PR:

```bash
# Validate index.md paths and x-knowledge JSONL integrity
python3 scripts/validate.py

# Verify x-knowledge/tool-candidates.md is up to date
python3 scripts/render-tools.py --check
```

## CI Workflows

- `.github/workflows/docs.yml` — runs shell/Python syntax checks, `validate.py`, and `render-tools.py --check`
  on PRs and pushes to `master`.
- `.github/workflows/secret-scan.yml` — runs pinned `betterleaks` commit scan on
  PRs and pushes to `master`.
