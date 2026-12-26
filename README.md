# muse-hub-template

## 概要

Muse を含む複数の AI エージェント環境（マルチハーネス）で共有する
コンテキストとツール群のテンプレート（Tier 0 公開版）です。精選されたコンテキスト文書、
`pc-cli`、`remote-mcp`、`x-ingest` 関連のツールを含みます。

## クイックスタート

```bash
git clone https://github.com/Seduce0068/muse-hub-template
cd muse-hub-template

# 1. OKF インデックスと JSONL 整合性を検証
python3 scripts/validate.py

# 2. 生成物（x-knowledge/tool-candidates.md）の最新性を検証
python3 scripts/render-tools.py --check
```

## 構成と導線

| パス | 内容 | 入口 |
| --- | --- | --- |
| `AGENTS.md` | エージェント向け指示・Tier 0 境界・ローカル検証手順 | [AGENTS.md](AGENTS.md) |
| `index.md` / `context.md` | 共有コンテキストと索引 | [index.md](index.md) / [context.md](context.md) |
| `scripts/` | 検証・描画・運用スクリプト群（`pc-cli`, `remote-mcp` 等） | `scripts/validate.py` |
| `skills/` | 再利用可能なスキル定義 | [skills/last30days/README.md](skills/last30days/README.md) |
| `tools/` | 補助ツール群（`x-ingest`） | [tools/x-ingest/README.md](tools/x-ingest/README.md) |
| `x-knowledge/` | 構造化 JSONL とツール候補一覧 | [x-knowledge/tool-candidates.md](x-knowledge/tool-candidates.md) |

## サニタイズ方針

- 私的な知識ベースや個人の文脈は対象に含めず、実ドメイン、個人を
  特定する情報、ローカルの絶対パス、秘密情報は除去または
  プレースホルダ化しています。
- 導入時はプレースホルダ（`<owner>` 等）を自身の値へ置換して
  ください。秘密情報はコードに埋め込まず、環境変数や secret 管理に
  置いてください。
- `.env` 等の秘密ファイルはコミットしないでください。

## ライセンス

`AGPL-3.0-or-later`（[LICENSE](LICENSE) を参照）。ただし `skills/last30days/` は
上流 MIT スキルの複製であり、本リポジトリのライセンスの対象外です（上流 MIT
文面は同梱されていません）。
