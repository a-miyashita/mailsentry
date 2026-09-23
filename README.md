# mailsentry

IMAP 接続でメールを分類 (迷惑メール等) し、カテゴリごとにフォルダへ振り分ける
ツール。分類には TypeSafe AI の Jev を使用する。

- 仕様: [`docs/specs/`](docs/specs/)
- 実装プラン: [`docs/plans/`](docs/plans/)
- 設計判断の記録 (ADR): [`docs/adrs/`](docs/adrs/)

## 構成

Cargo workspace として以下の crate に分割している ([ADR-0002](docs/adrs/0002-crate-split.md))。

- `mailsentry-core` — 共通ライブラリ (設定ストア・DB・シークレット管理・
  IMAP/Jev クライアント・振り分けパイプライン)
- `mailsentry-sorter` — 振り分けプログラム (スケジューラから起動されるバッチ)
- `mailsentry-cli` — 設定プログラム (CUI)

設定は `~/.mailsentry/mailsentry.db` (SQLite, `rusqlite` の `bundled` feature
で静的リンク) に保存する。

## ビルド・テスト

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

## 使い方 (現状の実装範囲)

```sh
# アカウント・カテゴリ・Jev API キーの登録
cargo run -p mailsentry-cli -- account add --name work --host imap.example.com --username user@example.com
cargo run -p mailsentry-cli -- category add --name newsletter --target-folder Newsletters --instructions "..."
cargo run -p mailsentry-cli -- jev set-key

# 登録内容の確認
cargo run -p mailsentry-cli -- account list
cargo run -p mailsentry-cli -- category list

# IMAP 疎通確認 (TLS 接続・ログイン・フォルダ一覧取得)
cargo run -p mailsentry-cli -- account test work

# Jev 疎通確認 (サンプルメールを分類してみる)
cargo run -p mailsentry-cli -- jev test

# 振り分けを手動で1回実行 (--dry-run で移動せず確認のみ)
cargo run -p mailsentry-cli -- run --once --dry-run
cargo run -p mailsentry-sorter -- --dry-run   # スケジューラから起動されるのと同じバイナリ

# スケジューラへの登録 (Linux: crontab / Windows: schtasks)
cargo run -p mailsentry-cli -- schedule install --print-only   # 内容確認のみ
cargo run -p mailsentry-cli -- schedule install                # 確認プロンプトの後、実際に登録
cargo run -p mailsentry-cli -- schedule status
cargo run -p mailsentry-cli -- schedule uninstall
```

MVP のコマンド一式は実装済み。実アカウントに対する IMAP 疎通確認の手順は
[docs/specs/06-imap-manual-verification.md](docs/specs/06-imap-manual-verification.md)
を参照。Jev の実際の API スキーマは未検証のため、実運用前に
[docs/specs/03-classification-jev.md](docs/specs/03-classification-jev.md)
の注意書きに従って公式ドキュメントと突合すること。`schedule install` の
実際の登録 (crontab への書き込み・Windows での動作) は開発環境では
未検証のため、利用前に一度お手元の環境で動作確認すること。
