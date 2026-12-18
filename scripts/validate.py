#!/usr/bin/env python3
"""index.md のパス存在、records の重複・型、tools の参照整合を機械検証する。"""
import json, pathlib, re, sys

root = pathlib.Path(__file__).resolve().parent.parent
errors = []


def load_jsonl(path):
    """JSONL を行単位で読み、不正行は例外でなく errors へ記録して継続する。"""
    records = []
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as e:
        errors.append(f"読めない: {path} ({e.strerror or e})")
        return records
    for lineno, line in enumerate(text.split("\n"), 1):
        if not line.strip():
            continue
        try:
            records.append(json.loads(line))
        except json.JSONDecodeError as e:
            errors.append(f"{path.name}:{lineno}: JSON不正 ({e.msg})")
    return records


# 1. index.md に書かれたパスが存在するか
index = (root / "index.md").read_text(encoding="utf-8")
for m in re.finditer(r"`([a-zA-Z0-9_./-]+\.(?:md|jsonl|py|rs))`", index):
    ref = m.group(1)
    # パス区切りを含むものだけ実ファイル参照として検査する（表内のファイル名は文脈依存）
    if "/" not in ref:
        continue
    p = (root / ref).resolve()
    if not p.is_relative_to(root):
        errors.append(f"index.md の参照がリポジトリ範囲外: {ref}")
        continue
    if not p.exists():
        errors.append(f"index.md の参照先が無い: {ref}")

# 2. records.jsonl の必須キーと重複
required = {"tweet_id", "url", "captured_at", "kind", "target", "signal_quality",
            "verification_stage", "action_status", "summary"}
kinds = {"artifact", "catalog", "pattern", "evidence", "noise"}
qualities = {"primary", "curated", "unverified", "slop"}
stages = {"none", "post_fetched", "api_verified", "primary_verified"}
statuses = {"triage", "candidate", "measuring", "active", "distilled", "archived"}
seen = set()
recs = []
for r in load_jsonl(root / "x-knowledge/records.jsonl"):
    if not isinstance(r, dict):
        errors.append(f"records: レコードがオブジェクトでない: {type(r).__name__}")
        continue
    recs.append(r)
    missing = required - set(r)
    if missing:
        errors.append(f"{r.get('tweet_id')}: キー不足 {missing}")
    if "tweet_id" not in r:
        continue
    if r["tweet_id"] in seen:
        errors.append(f"{r['tweet_id']}: tweet_id 重複")
    seen.add(r["tweet_id"])
    if r.get("kind") not in kinds:
        errors.append(f"{r['tweet_id']}: kind が不正 {r.get('kind')}")
    if r.get("signal_quality") not in qualities:
        errors.append(f"{r['tweet_id']}: signal_quality が不正 {r.get('signal_quality')}")
    if r.get("verification_stage") not in stages:
        errors.append(f"{r['tweet_id']}: verification_stage が不正 {r.get('verification_stage')}")
    if r.get("action_status") not in statuses:
        errors.append(f"{r['tweet_id']}: action_status が不正 {r.get('action_status')}")
    if not isinstance(r.get("target"), list):
        errors.append(f"{r['tweet_id']}: target が配列でない")
    if "extracted_urls" in r and not isinstance(r.get("extracted_urls"), list):
        errors.append(f"{r['tweet_id']}: extracted_urls が配列でない")
    # primary_verified なのに一次URL が無いものはエラー
    if r.get("verification_stage") == "primary_verified" and not r.get("extracted_urls"):
        errors.append(f"{r['tweet_id']}: primary_verified なのに extracted_urls が空")

# 3. tools.jsonl の source_tweet_ids が records に存在するか
tids = {r["tweet_id"] for r in recs if isinstance(r, dict) and "tweet_id" in r}
tools = load_jsonl(root / "x-knowledge/tools.jsonl")
for idx, t in enumerate(tools, 1):
    if not isinstance(t, dict):
        errors.append(f"tools:{idx}: レコードがオブジェクトでない: {type(t).__name__}")
        continue
    src_ids = t.get("source_tweet_ids", [])
    if not isinstance(src_ids, list):
        errors.append(f"{t.get('repo')}: source_tweet_ids が配列でない")
        continue
    for tid in src_ids:
        if tid not in tids:
            errors.append(f"{t.get('repo')}: source_tweet_id {tid} が records に無い")

# 4. rejected.jsonl が records と混ざっていないか
rej = load_jsonl(root / "x-knowledge/rejected.jsonl")
for idx, r in enumerate(rej, 1):
    if not isinstance(r, dict):
        errors.append(f"rejected:{idx}: レコードがオブジェクトでない: {type(r).__name__}")
        continue
    tid = r.get("tweet_id")
    if not tid:
        errors.append(f"rejected:{idx}: tweet_id が無い")
        continue
    if tid in seen:
        errors.append(f"{tid}: records と rejected に重複")

if errors:
    print(f"NG: {len(errors)} 件", file=sys.stderr)
    for e in errors[:20]:
        print(f"  {e}", file=sys.stderr)
    sys.exit(1)

print(f"OK: records {len(recs)} / tools {len(tools)} / rejected {len(rej)}")
