# mailsentry

IMAP 接続でメールを分類 (迷惑メール等) し、カテゴリごとにフォルダへ振り分ける
ツール。分類には TypeSafe AI の Jev を使用する。

- 仕様: [`docs/specs/`](docs/specs/)
- 実装プラン: [`docs/plans/`](docs/plans/)
- 設計判断の記録 (ADR): [`docs/adrs/`](docs/adrs/)
- 利用者向けセットアップ手順 (ビルド不要、配布バイナリを使う場合):
  [`docs/specs/07-user-guide.md`](docs/specs/07-user-guide.md)

## 構成

Cargo workspace として以下の crate に分割している ([ADR-0002](docs/adrs/0002-crate-split.md))。

- `mailsentry-core` — 共通ライブラリ (設定ストア・DB・シークレット管理・
  IMAP/Jev クライアント・振り分けパイプライン)
- `mailsentry-sorter` — 振り分けプログラム (スケジューラから起動されるバッチ)
- `mailsentry-cli` — 設定プログラム (CUI)
- `mailsentry-lambda` — 振り分けプログラムの AWS Lambda 版
  ([`docs/specs/09-lambda.md`](docs/specs/09-lambda.md))

設定は `~/.mailsentry/mailsentry.db` (SQLite, `rusqlite` の `bundled` feature
で静的リンク) に保存する。

## ビルド・テスト

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

`cargo build --release --workspace` でビルドしたバイナリは、Linux では
`libc`/`libm`/`libgcc_s` 以外の動的ライブラリに依存しない (`ldd` で確認済み。
SQLite・TLS とも静的リンク、[ADR-0001](docs/adrs/0001-storage-engine.md))。

## リリース

`Cargo.toml` の `version` と同じ番号のタグ (`v0.1.0` など) を push すると、
`.github/workflows/release.yml` が次のファイルをビルドし、GitHub Releases に公開する。
手動実行ではビルドだけを行う。

| ファイル | 内容 |
|---|---|
| `mailsentry-linux-x86_64.tar.gz` / `mailsentry-windows-x86_64.zip` | ローカル実行用の `mailsentry-sorter` と `mailsentry-cli` |
| `mailsentry-lambda-arm64.zip` | AWS Lambda 用。関数のコードにそのまま指定できる |
| `mailsentry-cli-aws-linux-x86_64.tar.gz` | DynamoDB に対応した `mailsentry-cli` (静的リンク) |
| `SHA256SUMS` | 各ファイルの SHA-256 |

各ファイルには、依存ライブラリのライセンス一覧 (`THIRD_PARTY_LICENSES.txt`) を同梱する。
使えるライセンスは [`about.toml`](about.toml) で管理する。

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

# 今あるメールを分類せずに処理済みにする (以後に届くメールだけを対象にする場合)
cargo run -p mailsentry-cli -- account mark-processed work

# Jev 疎通確認 (サンプルメールを分類してみる)
cargo run -p mailsentry-cli -- jev test

# 振り分けを手動で1回実行 (--dry-run で移動せず確認のみ)
cargo run -p mailsentry-cli -- run --once --dry-run
cargo run -p mailsentry-sorter -- --dry-run   # スケジューラから起動されるのと同じバイナリ

# 新しい方から N 件だけ処理する (未処理メールが大量にある場合など)。
# --dry-run と組み合わせれば繰り返し呼んでも同じプレビューになるが、
# 実際に振り分けると呼ぶたびに古い方へ遡っていく (二重処理はしない)。
cargo run -p mailsentry-cli -- run --once --limit 20 --dry-run
cargo run -p mailsentry-cli -- run --once --limit 20

# スケジューラへの登録 (Linux: crontab / Windows: schtasks)
cargo run -p mailsentry-cli -- schedule install --print-only   # 内容確認のみ
cargo run -p mailsentry-cli -- schedule install                # 確認プロンプトの後、実際に登録
cargo run -p mailsentry-cli -- schedule status
cargo run -p mailsentry-cli -- schedule uninstall
```

MVP のコマンド一式は実装済み。実アカウントに対する IMAP 疎通確認の手順は
[docs/specs/06-imap-manual-verification.md](docs/specs/06-imap-manual-verification.md)
を参照。Jev API は `noul` 型質問での実リクエスト/レスポンスを実機確認済み
([docs/specs/03-classification-jev.md](docs/specs/03-classification-jev.md) #2)。
`schedule install` の実際の登録 (crontab への書き込み・Windows での動作) は
未検証のため、利用前に一度お手元の環境で動作確認すること。

## ライセンス

[MIT License](LICENSE)
