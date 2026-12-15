#!/usr/bin/env python3
"""index.md のパス存在、records の重複・型、tools の参照整合を機械検証する。"""
import json, pathlib, re, sys

root = pathlib.Path(__file__).resolve().parent.parent
errors = []

# 1. index.md に書かれたパスが存在するか
index = (root / "index.md").read_text(encoding="utf-8")
for m in re.finditer(r"`([a-zA-Z0-9_./-]+\.(?:md|jsonl|py))`", index):
    ref = m.group(1)
    # パス区切りを含むものだけ実ファイル参照として検査する（表内のファイル名は文脈依存）
    if "/" not in ref:
        continue
    p = root / ref
    if not p.exists():
        errors.append(f"index.md の参照先が無い: {ref}")

# 2. records.jsonl の必須キーと重複
required = {"tweet_id", "url", "captured_at", "kind", "target", "signal_quality",
            "verification_stage", "action_status", "summary"}
kinds = {"artifact", "catalog", "pattern", "evidence", "noise"}
stages = {"none", "post_fetched", "api_verified", "primary_verified"}
seen = set()
recs = []
for line in (root / "x-knowledge/records.jsonl").read_text(encoding="utf-8").split("\n"):
    if not line.strip():
        continue
    r = json.loads(line)
    recs.append(r)
    missing = required - set(r)
    if missing:
        errors.append(f"{r.get('tweet_id')}: キー不足 {missing}")
    if r["tweet_id"] in seen:
        errors.append(f"{r['tweet_id']}: tweet_id 重複")
    seen.add(r["tweet_id"])
    if r["kind"] not in kinds:
        errors.append(f"{r['tweet_id']}: kind が不正 {r['kind']}")
    if r["verification_stage"] not in stages:
        errors.append(f"{r['tweet_id']}: verification_stage が不正 {r['verification_stage']}")
    if not isinstance(r["target"], list):
        errors.append(f"{r['tweet_id']}: target が配列でない")
    # primary_verified なのに一次URL が無いものはエラー
    if r["verification_stage"] == "primary_verified" and not r.get("extracted_urls"):
        errors.append(f"{r['tweet_id']}: primary_verified なのに extracted_urls が空")

# 3. tools.jsonl の source_tweet_ids が records に存在するか
tids = {r["tweet_id"] for r in recs}
tools = [json.loads(l) for l in (root / "x-knowledge/tools.jsonl").read_text(encoding="utf-8").split("\n") if l.strip()]
for t in tools:
    for tid in t.get("source_tweet_ids", []):
        if tid not in tids:
            errors.append(f"{t['repo']}: source_tweet_id {tid} が records に無い")

# 4. rejected.jsonl が records と混ざっていないか
rej = [json.loads(l) for l in (root / "x-knowledge/rejected.jsonl").read_text(encoding="utf-8").split("\n") if l.strip()]
for r in rej:
    if r["tweet_id"] in seen:
        errors.append(f"{r['tweet_id']}: records と rejected に重複")

if errors:
    print(f"NG: {len(errors)} 件", file=sys.stderr)
    for e in errors[:20]:
        print(f"  {e}", file=sys.stderr)
    sys.exit(1)

print(f"OK: records {len(recs)} / tools {len(tools)} / rejected {len(rej)}")
