# アーキテクチャ仕様

## 1. Cargo ワークスペース構成

```
mailsentry/
├── Cargo.toml                 # workspace root
├── crates/
│   ├── mailsentry-core/       # 共通ライブラリ
│   ├── mailsentry-sorter/     # 振り分けプログラム (バイナリ)
│   ├── mailsentry-cli/        # 設定プログラム CUI (バイナリ)
│   └── mailsentry-gui/        # 設定プログラム GUI (Phase 2, 未着手)
└── docs/
```

理由・代替案は [ADR-0002](../adrs/0002-crate-split.md) を参照。

## 2. mailsentry-core の責務

| モジュール | 責務 |
|---|---|
| `config` | `~/.mailsentry` ディレクトリの解決・作成、DB 接続の確立 |
| `db` | スキーマ定義・マイグレーション・CRUD (アカウント/カテゴリ/設定/ログ) |
| `store` | 保存先の抽象化 (`Store` trait) と SQLite 実装。sorter・cli・`pipeline` は
  これを通して読み書きする ([ADR-0005](../adrs/0005-store-abstraction.md)) |
| `mime` | メールの MIME・文字コードをデコードし、分類用テキストへ正規化する |
| `secret` | 認証情報 (IMAP パスワード, Jev API キー) の保存・取得。バックエンドは
  未確定事項 Q3 の結論により決定 |
| `imap_client` | IMAP 接続、フォルダ一覧取得、未処理メール取得、MOVE 操作 |
| `jev_client` | Jev API 呼び出しの抽象化 (trait 化し、モック実装でテスト可能にする) |
| `sorting` | 分類結果から振り分け先フォルダを決定するロジック (優先順位解決を含む) |
| `logging` | 構造化ログ (tracing) の初期化、実行ログの DB 記録 |

sorter と cli はいずれも `mailsentry-core` に依存し、DB スキーマや IMAP/Jev
呼び出しロジックを再実装しない。

## 3. データフロー (振り分けプログラム実行時)

```
[Scheduler: Task Scheduler / cron]
        │ 定期起動 (例: 15分毎)
        ▼
[mailsentry-sorter]
        │ 1. ロックファイル取得 (多重起動防止)
        │ 2. ~/.mailsentry/mailsentry.db から設定読込
        ▼
   for each 有効なアカウント:
        │ 3. IMAP 接続 (TLS)
        │ 4. 前回失敗したメールと、処理済み UID 区間に含まれない未処理メールを取得
        ▼
   for each メール:
        │ 5. ヘッダー+本文を正規化・(必要なら)トークン数に収まるよう要約/切詰め
        │ 6. Jev API 呼び出し (カテゴリごとに Noul 質問を構成)
        │ 7. しきい値判定 → マッチしたカテゴリ集合を得る
        │ 8. 優先順位に基づき移動先フォルダを1つ決定 (Q5)
        │ 9. IMAP MOVE 実行 (フォルダが無ければ作成)
        │ 10. classification_log に結果を記録
        │ 11. 処理済み UID 区間を更新 (1通ごと)
        ▼
[ロックファイル解放・終了コード返却]
```

## 4. 想定クレート (実装時に選定)

| 用途 | 候補 |
|---|---|
| IMAP | `imap` (同期) または `async-imap` |
| TLS | `rustls` (native-tls 依存を避けクロスプラットフォームを単純化) |
| HTTP クライアント (Jev 呼び出し) | `reqwest` |
| シリアライズ | `serde`, `serde_json` |
| DB | `rusqlite` (`bundled` feature。[ADR-0001](../adrs/0001-storage-engine.md)) |
| CLI パーサ | `clap` |
| ログ | `tracing`, `tracing-subscriber` |
| ローカル暗号化 (シークレット保護, [ADR-0003](../adrs/0003-secret-storage.md)) | `chacha20poly1305` 等 |
| エラー処理 | `thiserror` / `anyhow` |

## 5. 実行ファイルの配置とスケジューラ連携

- Windows: `mailsentry-sorter.exe` を任意のインストール先 (例:
  `%LOCALAPPDATA%\MailSentry\bin\`) に配置し、`schtasks` でタスク登録。
- Linux: `mailsentry-sorter` を `~/.local/bin/` 等に配置し、crontab に登録。

登録作業を設定プログラムがどこまで自動化するかは
[04-scheduling.md](04-scheduling.md) および未確定事項 Q7 を参照。
