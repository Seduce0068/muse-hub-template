#!/usr/bin/env python3
"""tools.jsonl から tool-candidates.md を生成する。手書きを廃止してドリフトを防ぐ。"""
import argparse
import json
import pathlib
import sys
from datetime import datetime, timedelta, timezone

REQUIRED_KEYS = (
    "repo",
    "url",
    "integration_type",
    "stars",
    "license",
    "pushed_at",
    "health",
    "decision",
    "inspection_level",
    "notes",
)

HEALTH_JP = {"viable": "健全", "caution": "注意", "blocked": "不可"}
DECISION_JP = {
    "adopt_trial": "試用",
    "candidate": "候補",
    "already_installed": "導入済み",
    "watch": "監視",
    "reject": "却下",
}


def _cell(value: object) -> str:
    return str(value).replace("\r", " ").replace("\n", " ").replace("|", "\\|")


def parse_tools(text: str) -> list[dict]:
    tools: list[dict] = []
    for lineno, line in enumerate(text.split("\n"), 1):
        if not line.strip():
            continue
        try:
            item = json.loads(line)
        except json.JSONDecodeError as e:
            raise ValueError(f"tools.jsonl:{lineno}: JSON不正 ({e.msg})") from e
        if not isinstance(item, dict):
            raise ValueError(
                f"tools.jsonl:{lineno}: オブジェクトでない ({type(item).__name__})"
            )
        missing = [k for k in REQUIRED_KEYS if k not in item]
        if missing:
            raise ValueError(
                f"tools.jsonl:{lineno}: 必須キー不足 ({', '.join(missing)})"
            )
        tools.append(item)
    return tools


def render_document(tools: list[dict], generated_at: str | None = None) -> str:
    if generated_at is None:
        generated_at = datetime.now(timezone(timedelta(hours=9))).isoformat(
            timespec="seconds"
        )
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
        f'  at: "{generated_at}"',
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
            f"| [{_cell(t['repo'])}]({t['url']}) | {_cell(t['integration_type'])} | {t['stars']} | "
            f"{_cell(t['license'])} | {_cell(t['pushed_at'])} | {_cell(HEALTH_JP.get(t['health'], t['health']))} | "
            f"{_cell(DECISION_JP.get(t['decision'], t['decision']))} | {_cell(t['inspection_level'])} | {_cell(t['notes'])} |"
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


def normalize_for_check(text: str) -> str:
    in_frontmatter = False
    normalized: list[str] = []
    for idx, line in enumerate(text.split("\n")):
        if idx == 0 and line == "---":
            in_frontmatter = True
            normalized.append(line)
        elif in_frontmatter and line == "---":
            in_frontmatter = False
            normalized.append(line)
        elif in_frontmatter:
            if line.startswith("  at:"):
                normalized.append("  at: <volatile>")
            elif line in ("  by: scripts/render-tools.py", "  by: scripts/render-tools.rs"):
                normalized.append("  by: scripts/render-tools")
            else:
                normalized.append(line)
        else:
            normalized.append(line)
    return "\n".join(normalized)


def run(root: pathlib.Path, check: bool = False) -> int:
    try:
        tools_text = (root / "x-knowledge/tools.jsonl").read_text(encoding="utf-8")
    except OSError as e:
        print(f"tools.jsonl が読めない: {e}", file=sys.stderr)
        return 1
    try:
        tools = parse_tools(tools_text)
    except ValueError as e:
        print(str(e), file=sys.stderr)
        return 1

    document = render_document(tools)
    output_path = root / "x-knowledge/tool-candidates.md"

    if check:
        try:
            existing = output_path.read_text(encoding="utf-8")
        except OSError as e:
            print(f"tool-candidates.md が読めない: {e}", file=sys.stderr)
            return 1
        if normalize_for_check(existing) != normalize_for_check(document):
            print(
                "差分あり: x-knowledge/tool-candidates.md が古いため scripts/render-tools.py を再実行してください",
                file=sys.stderr,
            )
            return 1
        print(f"最新: {len(tools)} 件")
        return 0

    output_path.write_text(document, encoding="utf-8")
    print(f"生成: {len(tools)} 件")
    return 0


def main(argv: list[str] | None = None, root: pathlib.Path | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="tools.jsonl から tool-candidates.md を生成または鮮度検証する。"
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="既存の x-knowledge/tool-candidates.md を上書きせず鮮度のみ検証する",
    )
    args = parser.parse_args(argv)
    target_root = root if root is not None else pathlib.Path(__file__).resolve().parent.parent
    return run(target_root, check=args.check)


if __name__ == "__main__":
    sys.exit(main())
