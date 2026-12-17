# last30days（外部から取得したスキル）

> **注意**: このディレクトリには `SKILL.md` とこの README のみを同梱しています。SKILL.md が要求する `references/` と `scripts/`（エンジン）は含まれていないため、Muse への導入手順としては使えません。参照用として扱ってください。

**出典**: [mvanhorn/last30days-skill](https://github.com/mvanhorn/last30days-skill)（MIT）
**取得日**: 2026-12-06
**版**: v4.9.0
**取得元コミット**: `gh api` で `skills/last30days/SKILL.md` を取得した時点の HEAD

このディレクトリの `SKILL.md` は上流の複製。改変しない。更新するときは上流から取り直す。

## Muse での使い方

`github` コネクタで `skills/last30days/SKILL.md` を読み、手順に従う。

## 動作条件（SKILL.md の frontmatter より）

| 項目 | 値 |
| --- | --- |
| 必須の実行環境 | `node` / `python3` |
| 必須の環境変数 | **なし**（`env: []`） |
| 主力となる API キー | `SCRAPECREATORS_API_KEY`（任意） |
| その他の任意キー | `OPENAI_API_KEY` / `XAI_API_KEY` / `X_BEARER_TOKEN` / `OPENROUTER_API_KEY` / `PERPLEXITY_API_KEY` / `PARALLEL_API_KEY` / `BRAVE_API_KEY` / `APIFY_API_TOKEN` / `AUTH_TOKEN` / `CT0` / `BSKY_*` / `TRUTHSOCIAL_TOKEN` / `XIAOHONGSHU_API_BASE` |

**キーなしで動く範囲**: Reddit / Hacker News / Polymarket / GitHub。
**キーが要る範囲**: X / YouTube / TikTok / arXiv / Techmeme など。

## 注意

- このスキルは外部の Web サイトを巡回する。利用規約とレート制限を守る。
- `AUTH_TOKEN` / `CT0` は X のログインセッション。**Muse の VM に置かない**。
- 上流の README にある `npx skills add` は DSH のスキル形式とは別物。DSH には入れない。
