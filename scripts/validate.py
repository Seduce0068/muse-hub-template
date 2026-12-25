#!/usr/bin/env python3
"""index.md のパス存在、records の重複・型・URL検証、tools の参照整合を機械検証する。"""
import json
import pathlib
import re
import sys
import urllib.parse

REQUIRED_RECORD_KEYS = {
    "tweet_id", "url", "captured_at", "kind", "target", "signal_quality",
    "verification_stage", "action_status", "summary",
}
KINDS = {"artifact", "catalog", "pattern", "evidence", "noise"}
QUALITIES = {"primary", "curated", "unverified", "slop"}
STAGES = {"none", "post_fetched", "api_verified", "primary_verified"}
STATUSES = {"triage", "candidate", "measuring", "active", "distilled", "archived"}


def is_safe_http_url(value):
    """http/https スキーム・ホストあり・制御文字/空白なしの URL のみ許可する。"""
    if not isinstance(value, str) or not value:
        return False
    if any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value):
        return False
    try:
        parsed = urllib.parse.urlsplit(value)
        _ = parsed.port
    except ValueError:
        return False
    return parsed.scheme in ("http", "https") and bool(parsed.hostname)


def load_jsonl(path, errors):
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


def validate_repo(root: pathlib.Path):
    """リポジトリ配下の index.md と x-knowledge/*.jsonl を検証し (errors, counts) を返す。"""
    root = root.resolve()
    errors = []

    # 1. index.md に書かれたパスが存在するか
    try:
        index = (root / "index.md").read_text(encoding="utf-8")
    except OSError as e:
        errors.append(f"読めない: index.md ({e.strerror or e})")
        index = ""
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

    # 2. records.jsonl の必須キーと重複・型・URL検証
    seen = set()
    recs = []
    for idx, r in enumerate(load_jsonl(root / "x-knowledge/records.jsonl", errors), 1):
        if not isinstance(r, dict):
            errors.append(f"records:{idx}: レコードがオブジェクトでない: {type(r).__name__}")
            continue
        recs.append(r)
        missing = REQUIRED_RECORD_KEYS - set(r)
        if missing:
            errors.append(f"records:{idx} ({r.get('tweet_id')}): キー不足 {missing}")
        if "tweet_id" not in r:
            continue
        tid = r["tweet_id"]
        if not isinstance(tid, str) or not tid.strip():
            errors.append(f"records:{idx}: tweet_id が非空文字列でない: {type(tid).__name__}")
            continue
        if tid in seen:
            errors.append(f"{tid}: tweet_id 重複")
        seen.add(tid)
        if "url" in r and not is_safe_http_url(r.get("url")):
            errors.append(f"{tid}: url が不正な http(s) URL")
        if r.get("kind") not in KINDS:
            errors.append(f"{tid}: kind が不正 {r.get('kind')}")
        if r.get("signal_quality") not in QUALITIES:
            errors.append(f"{tid}: signal_quality が不正 {r.get('signal_quality')}")
        if r.get("verification_stage") not in STAGES:
            errors.append(f"{tid}: verification_stage が不正 {r.get('verification_stage')}")
        if r.get("action_status") not in STATUSES:
            errors.append(f"{tid}: action_status が不正 {r.get('action_status')}")
        if not isinstance(r.get("target"), list):
            errors.append(f"{tid}: target が配列でない")
        if "extracted_urls" in r:
            urls = r.get("extracted_urls")
            if not isinstance(urls, list):
                errors.append(f"{tid}: extracted_urls が配列でない")
            else:
                for u in urls:
                    if not is_safe_http_url(u):
                        errors.append(f"{tid}: extracted_urls に不正な http(s) URL")
                        break
        # primary_verified なのに一次URL が無いものはエラー
        if r.get("verification_stage") == "primary_verified" and not r.get("extracted_urls"):
            errors.append(f"{tid}: primary_verified なのに extracted_urls が空")

    # 3. tools.jsonl の source_tweet_ids と url を検証
    tids = {
        r["tweet_id"]
        for r in recs
        if isinstance(r, dict) and isinstance(r.get("tweet_id"), str) and r["tweet_id"].strip()
    }
    tools = load_jsonl(root / "x-knowledge/tools.jsonl", errors)
    for idx, t in enumerate(tools, 1):
        if not isinstance(t, dict):
            errors.append(f"tools:{idx}: レコードがオブジェクトでない: {type(t).__name__}")
            continue
        if "url" in t and not is_safe_http_url(t.get("url")):
            errors.append(f"{t.get('repo', f'tools:{idx}')}: url が不正な http(s) URL")
        src_ids = t.get("source_tweet_ids", [])
        if not isinstance(src_ids, list):
            errors.append(f"{t.get('repo')}: source_tweet_ids が配列でない")
            continue
        for tid in src_ids:
            if not isinstance(tid, str) or not tid.strip():
                errors.append(f"{t.get('repo')}: source_tweet_id が非空文字列でない: {type(tid).__name__}")
                continue
            if tid not in tids:
                errors.append(f"{t.get('repo')}: source_tweet_id {tid} が records に無い")

    # 4. rejected.jsonl が records と混ざっていないか・重複がないか
    rej = load_jsonl(root / "x-knowledge/rejected.jsonl", errors)
    rej_seen = set()
    for idx, r in enumerate(rej, 1):
        if not isinstance(r, dict):
            errors.append(f"rejected:{idx}: レコードがオブジェクトでない: {type(r).__name__}")
            continue
        tid = r.get("tweet_id")
        if not isinstance(tid, str) or not tid.strip():
            errors.append(f"rejected:{idx}: tweet_id が非空文字列でない")
            continue
        if tid in seen:
            errors.append(f"{tid}: records と rejected に重複")
        if tid in rej_seen:
            errors.append(f"{tid}: rejected 内で tweet_id 重複")
        rej_seen.add(tid)

    return errors, (len(recs), len(tools), len(rej))


def main() -> int:
    root = pathlib.Path(__file__).resolve().parent.parent
    errors, (n_recs, n_tools, n_rej) = validate_repo(root)
    if errors:
        print(f"NG: {len(errors)} 件", file=sys.stderr)
        for e in errors[:20]:
            print(f"  {e}", file=sys.stderr)
        return 1
    print(f"OK: records {n_recs} / tools {n_tools} / rejected {n_rej}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
