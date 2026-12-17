#!/usr/bin/env python3
"""tools.jsonl から tool-candidates.md を生成する。手書きを廃止してドリフトを防ぐ。"""
import argparse
import json
import pathlib
import sys


def _stars(t):
    v = t.get("stars", 0)
    return v if isinstance(v, (int, float)) and not isinstance(v, bool) else 0


def render(tools):
    health_jp = {"viable": "健全", "caution": "注意", "blocked": "不可"}
    decision_jp = {
        "adopt_trial": "試用", "candidate": "候補", "already_installed": "導入済み",
        "watch": "監視", "reject": "却下",
    }

    lines = [
        "---",
        "type: Reference",
        'title: "X から拾ったツール候補の一次情報台帳"',
        'description: "tools.jsonl から自動生成した台帳。手で編集しない"',
        "tags:",
        "  - muse",
        "  - tool-catalog",
        "  - x-knowledge",
        "generated:",
        "  by: scripts/render-tools.py",
        '  at: "2026-12-06T18:30:00+09:00"',
        'status: "draft"',
        "---",
        "",
        "## 概要",
        "",
        "`x-knowledge/tools.jsonl` を正本とし、このファイルは自動生成される。手で編集しない。",
        "",
        "## ツール候補（実測値）",
        "",
        "| リポジトリ | 導入形態 | ★ | ライセンス | 最終push | 健全性 | 導入判定 | 監査 | 用途 |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for t in sorted(tools, key=lambda x: -_stars(x)):
        notes = str(t.get("notes", "")).replace("|", "\\|")
        health = t.get("health", "")
        decision = t.get("decision", "")
        lines.append(
            f"| [{t.get('repo', '?')}]({t.get('url', '')}) | {t.get('integration_type', '')} | {_stars(t)} | "
            f"{t.get('license', '')} | {t.get('pushed_at', '')} | {health_jp.get(health, health)} | "
            f"{decision_jp.get(decision, decision)} | {t.get('inspection_level', '')} | {notes} |"
        )

    lines += [
        "",
        "## 判定基準",
        "",
        "| 健全性 | 条件 |",
        "| --- | --- |",
        "| 健全 | ライセンスあり、アーカイブでない、★ 100 以上 |",
        "| 注意 | ライセンスなし、または ★ 100 未満 |",
        "| 不可 | アーカイブ済み |",
        "",
        "| 導入判定 | 意味 |",
        "| --- | --- |",
        "| 候補 | ★ 1000 以上。試用を検討する |",
        "| 試用 | 導入を試行する段階 |",
        "| 監視 | ★ 100〜999。成熟を待つ |",
        "| 導入済み | 既に動作している |",
        "| 却下 | ライセンスなし、または ★ 100 未満 |",
        "",
        "## 監査水準",
        "",
        "`api_only` は GitHub API のメタデータだけを見た状態。`readme_read` は README を読み、",
        "`code_audited` はコードまで確認した状態。**`api_only` のまま「使える」と断定しない。**",
        "",
    ]
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description="Render x-knowledge/tool-candidates.md from tools.jsonl")
    parser.add_argument("--check", action="store_true", help="Fail without writing if output differs")
    args = parser.parse_args()

    root = pathlib.Path(__file__).resolve().parent.parent
    tools = []
    try:
        tools_text = (root / "x-knowledge/tools.jsonl").read_text(encoding="utf-8")
    except OSError as e:
        print(f"tools.jsonl が読めない: {e}", file=sys.stderr)
        sys.exit(1)
    for lineno, line in enumerate(tools_text.split("\n"), 1):
        if not line.strip():
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError as e:
            print(f"tools.jsonl:{lineno}: JSON不正 ({e.msg})", file=sys.stderr)
            sys.exit(1)
        if isinstance(rec, dict):
            tools.append(rec)
        else:
            print(f"tools.jsonl:{lineno}: オブジェクトでないレコードをスキップします", file=sys.stderr)

    rendered = render(tools)
    out_path = root / "x-knowledge/tool-candidates.md"
    if args.check:
        try:
            current = out_path.read_text(encoding="utf-8")
        except OSError as e:
            print(f"tool-candidates.md が読めない: {e}", file=sys.stderr)
            sys.exit(1)
        if current != rendered:
            print("tool-candidates.md が最新ではありません。scripts/render-tools.py を再実行してください。", file=sys.stderr)
            sys.exit(1)
        print(f"OK: {len(tools)} 件")
        return

    out_path.write_text(rendered, encoding="utf-8")
    print(f"生成: {len(tools)} 件")


if __name__ == "__main__":
    main()
