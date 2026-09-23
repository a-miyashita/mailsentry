# 設定プログラム仕様 (CUI 版)

今フェーズでは実装が容易な CUI (コマンドラインインタフェース) 版のみを実装する
(GUI は Phase 2 で `mailsentry-gui` crate として追加予定)。

## 1. コマンド体系 (`mailsentry-cli`, `clap` によるサブコマンド構成を想定)

```
mailsentry-cli account add       # IMAP アカウント追加 (対話式でホスト/ポート/ID/パスワード入力)
mailsentry-cli account list
mailsentry-cli account remove <name>
mailsentry-cli account test <name>      # IMAP 接続確認のみ実行

mailsentry-cli category add             # カテゴリ追加 (名前/説明/しきい値/移動先フォルダ/優先順位)
mailsentry-cli category list
mailsentry-cli category edit <name>
mailsentry-cli category remove <name>

mailsentry-cli jev set-key [--key <key>]  # Jev API キー設定 (--key 省略時は対話的にマスク入力)
mailsentry-cli jev show-key             # マスク表示のみ (例: sk-a****bcd)
mailsentry-cli jev test                 # 簡単な疎通確認 (サンプルテキストで分類を試す)

mailsentry-cli schedule install [--yes] [--print-only]   # 既定で登録まで実行 (確認あり)
mailsentry-cli schedule status
mailsentry-cli schedule uninstall

mailsentry-cli run --once [--account <name>] [--dry-run]  # 手動で振り分けを1回実行
mailsentry-cli log show [--account <name>] [--limit N]
```

## 2. 初回起動時の挙動

- `~/.mailsentry` が存在しない場合は作成し、DB を初期化 (マイグレーション適用)。
- 既定カテゴリとして `spam` を投入 (target_folder は後述の IMAP フォルダ一覧取得後、
  `Junk`/`Spam` らしき名前を提案し、ユーザーに確認を求める)。

## 3. 入力バリデーション

- IMAP ホスト/ポート/TLS 設定は `account add` 時に実際に接続テストを行い、
  失敗時は保存前にエラー内容を提示する。
- パスワード/API キーは端末エコーを無効化して入力を受け取る (`rpassword` 等の
  利用を想定)。

## 4. `run --once --dry-run` の挙動

- 実際のフォルダ移動を行わず、Jev の分類結果とどのフォルダへ移動する予定かのみを
  標準出力に表示する。設定確認・デバッグ用途。

## 5. 出力形式

- 人間可読なテーブル形式を既定とし、`--json` オプションでスクリプト連携用の
  JSON 出力にも対応することを検討 (優先度低、MVP 必須ではない)。

## 6. GUI (Phase 2, 参考メモ)

GUI 実装時は `mailsentry-core` を共有し、`mailsentry-cli` と同等の機能を
グラフィカルに提供する。候補技術は `tauri` (Web 技術+Rust) または `egui`/`iced`
(ネイティブ Rust GUI) だが、選定は Phase 2 着手時に別途 ADR を起こす。
