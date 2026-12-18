#!/usr/bin/env python3
"""tools.jsonl から tool-candidates.md を生成する。手書きを廃止してドリフトを防ぐ。"""
import json, pathlib, sys
from datetime import datetime, timezone, timedelta

root = pathlib.Path(__file__).resolve().parent.parent
tools = []
try:
    _tools_text = (root / "x-knowledge/tools.jsonl").read_text(encoding="utf-8")
except OSError as e:
    print(f"tools.jsonl が読めない: {e}", file=sys.stderr)
    sys.exit(1)
for _lineno, _line in enumerate(_tools_text.split("\n"), 1):
    if not _line.strip():
        continue
    try:
        tools.append(json.loads(_line))
    except json.JSONDecodeError as e:
        print(f"tools.jsonl:{_lineno}: JSON不正 ({e.msg})", file=sys.stderr)
        sys.exit(1)

health_jp = {"viable": "健全", "caution": "注意", "blocked": "不可"}
decision_jp = {
    "adopt_trial": "試用", "candidate": "候補", "already_installed": "導入済み",
    "watch": "監視", "reject": "却下",
}

lines = [
    "---",
    'type: Reference',
    'title: "X から拾ったツール候補の一次情報台帳"',
    'description: "tools.jsonl から自動生成した台帳。手で編集しない"',
    "tags:",
    "  - muse",
    "  - tool-catalog",
    "  - x-knowledge",
    "generated:",
    "  by: scripts/render-tools.py",
    f'  at: "{datetime.now(timezone(timedelta(hours=9))).isoformat(timespec="seconds")}"',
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
for t in sorted(tools, key=lambda x: (-x["stars"], x["repo"])):
    lines.append(
        f"| [{t['repo']}]({t['url']}) | {t['integration_type']} | {t['stars']} | "
        f"{t['license']} | {t['pushed_at']} | {health_jp.get(t['health'], t['health'])} | "
        f"{decision_jp.get(t['decision'], t['decision'])} | {t['inspection_level']} | {t['notes'].replace('|', chr(92) + '|')} |"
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

out_path = root / "x-knowledge/tool-candidates.md"
rendered = "\n".join(lines)

if "--check" in sys.argv[1:]:
    def strip_generated_at(text: str) -> str:
        return "\n".join(
            line for line in text.splitlines()
            if not line.startswith('  at: "')
        )

    if not out_path.exists():
        print(f"NG: {out_path.relative_to(root)} が存在しません。`python3 scripts/render-tools.py` を実行してください。", file=sys.stderr)
        sys.exit(1)
    current = out_path.read_text(encoding="utf-8")
    if strip_generated_at(current) != strip_generated_at(rendered):
        print(f"NG: {out_path.relative_to(root)} が tools.jsonl と乖離しています。`python3 scripts/render-tools.py` を再実行してください。", file=sys.stderr)
        sys.exit(1)
    print(f"OK: {out_path.relative_to(root)} は最新 ({len(tools)} 件)")
else:
    out_path.write_text(rendered, encoding="utf-8")
    print(f"生成: {len(tools)} 件")
