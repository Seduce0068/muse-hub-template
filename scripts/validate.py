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
try:
    index = (root / "index.md").read_text(encoding="utf-8")
except OSError as e:
    errors.append(f"読めない: index.md ({e.strerror or e})")
    index = ""
for m in re.finditer(r"`([a-zA-Z0-9_./-]+\.(?:md|jsonl|py))`", index):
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
stages = {"none", "post_fetched", "api_verified", "primary_verified"}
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
    tid_val = r["tweet_id"]
    if not isinstance(tid_val, (str, int)) or isinstance(tid_val, bool):
        errors.append(f"records: tweet_id が文字列または整数でない: {type(tid_val).__name__}")
        continue
    if tid_val in seen:
        errors.append(f"{tid_val}: tweet_id 重複")
    seen.add(tid_val)
    kind_val = r.get("kind")
    if not isinstance(kind_val, str) or kind_val not in kinds:
        errors.append(f"{tid_val}: kind が不正 {kind_val}")
    stage_val = r.get("verification_stage")
    if not isinstance(stage_val, str) or stage_val not in stages:
        errors.append(f"{tid_val}: verification_stage が不正 {stage_val}")
    if not isinstance(r.get("target"), list):
        errors.append(f"{tid_val}: target が配列でない")
    # primary_verified なのに一次URL が無いものはエラー
    if stage_val == "primary_verified" and not r.get("extracted_urls"):
        errors.append(f"{tid_val}: primary_verified なのに extracted_urls が空")

# 3. tools.jsonl の source_tweet_ids が records に存在するか
tids = {
    r["tweet_id"]
    for r in recs
    if isinstance(r, dict)
    and isinstance(r.get("tweet_id"), (str, int))
    and not isinstance(r.get("tweet_id"), bool)
}
tools = load_jsonl(root / "x-knowledge/tools.jsonl")
for t in tools:
    if not isinstance(t, dict):
        continue
    source_ids = t.get("source_tweet_ids", [])
    if not isinstance(source_ids, list):
        errors.append(f"{t.get('repo')}: source_tweet_ids が配列でない")
        continue
    for tid in source_ids:
        if not isinstance(tid, (str, int)) or isinstance(tid, bool):
            errors.append(f"{t.get('repo')}: source_tweet_id が不正な型 ({type(tid).__name__})")
            continue
        if tid not in tids:
            errors.append(f"{t.get('repo')}: source_tweet_id {tid} が records に無い")

# 4. rejected.jsonl が records と混ざっていないか
rej = load_jsonl(root / "x-knowledge/rejected.jsonl")
for r in rej:
    if not isinstance(r, dict):
        continue
    rej_tid = r.get("tweet_id")
    if not isinstance(rej_tid, (str, int)) or isinstance(rej_tid, bool):
        continue
    if rej_tid in seen:
        errors.append(f"{rej_tid}: records と rejected に重複")

if errors:
    print(f"NG: {len(errors)} 件", file=sys.stderr)
    for e in errors[:20]:
        print(f"  {e}", file=sys.stderr)
    sys.exit(1)

print(f"OK: records {len(recs)} / tools {len(tools)} / rejected {len(rej)}")
