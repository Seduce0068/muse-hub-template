# x-ingest

GitHub Issue のコメントから X の URL を拾い、FxTwitter API で本文を取得して
`x-knowledge/records.jsonl` に追記する。std のみ・外部クレートなし・unsafe なし。

## 使い方

```bash
# 前提の確認
x-ingest doctor

# 取り込み
MUSE_HUB=$HOME/muse-hub x-ingest run
```

## 仕組み

1. `gh issue list -R <owner>/muse-hub-template --search x-inbox` で Issue を探す
2. `gh issue view <n> --json comments` でコメントを取得
3. 本文中の `x.com` / `twitter.com` の `/status/<id>` を抽出
4. `records.jsonl` の `tweet_id` と照合し、未取り込みだけ処理
5. `api.fxtwitter.com` で本文を取得（失敗しても空の summary で記録）
6. `records.jsonl` に追記

## 実測（2026-12-06）

| 項目 | 結果 |
| --- | --- |
| 初回 | `new=1 skipped=0 failed=0` |
| 2 回目 | `new=0 skipped=1 failed=0`（重複排除が機能） |
| テスト | **8 件通過** |
| clippy | 0 |
| timer | 毎日 19:10 |

## 自動化

`dsh-x-ingest.timer` が毎日 19:10 に実行する（`~/.config/systemd/user/`）。

## 既知の制限

- `gh` の認証が切れると Issue を読めない。
- FxTwitter が落ちていると本文は空になるが、URL は記録される。
- 保護アカウント・削除済みの投稿は本文を取れない（`summary` が空）。
