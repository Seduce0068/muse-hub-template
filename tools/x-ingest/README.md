# x-ingest

GitHub Issue のコメントから X の URL を拾い、X 公式 oEmbed API（`https://publish.x.com/oembed`）で本文を取得して
`x-knowledge/records.jsonl` に追記する。std のみ・外部クレートなし・unsafe なし。

非公式プロキシ（FxTwitter 等）やセッション Cookie を用いたスクレイピングは使用しない。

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
4. `records.jsonl` / `rejected.jsonl` の `tweet_id` と照合し、未取り込みだけ処理
5. `https://publish.x.com/oembed?url=...&omit_script=true`（X 公式公開エンドポイント）で本文を取得（失敗しても空の summary で記録）
6. `records.jsonl` に追記

## 自動化

`dsh-x-ingest.timer` が毎日 19:10 に実行する（`~/.config/systemd/user/`）。

## 既知の制限

- `gh` の認証が切れると Issue を読めない。
- 保護アカウント・削除済みの投稿、または oEmbed 非公開の投稿は本文を取れない（`summary` が空）。
- 長文記事やスレッド全文は oEmbed の仕様上、先頭投稿の抜粋のみとなる。

## インストール

```bash
cargo build --release --manifest-path tools/x-ingest/Cargo.toml
install -m 0755 tools/x-ingest/target/release/x-ingest ~/.local/bin/x-ingest
mkdir -p ~/.config/systemd/user
cp tools/x-ingest/dsh-x-ingest.service tools/x-ingest/dsh-x-ingest.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now dsh-x-ingest.timer
```

timer は毎日 19:10 に起動します（`RandomizedDelaySec=600` のため最大10分遅れることがあります）。
