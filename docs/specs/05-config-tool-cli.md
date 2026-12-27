# 設定プログラム仕様 (CUI 版)

今フェーズでは実装が容易な CUI (コマンドラインインタフェース) 版のみを実装する
(GUI は Phase 2 で `mailsentry-gui` crate として追加予定)。

## 1. コマンド体系 (`mailsentry-cli`)

```
mailsentry-cli account add [--upsert]   # IMAP アカウント追加 (パスワードは省略時に対話入力)
mailsentry-cli account list
mailsentry-cli account remove <name>
mailsentry-cli account test <name>      # IMAP 接続確認のみ実行
mailsentry-cli account mark-processed <name> [--if-uninitialized]   # 今あるメールを分類せずに処理済みにする

mailsentry-cli category add [--upsert]  # カテゴリ追加 (名前/説明/しきい値/移動先フォルダ/優先順位)
mailsentry-cli category list
mailsentry-cli category edit <name>
mailsentry-cli category remove <name>
mailsentry-cli category preset list     # 組み込みプリセットの一覧 (ADR-0006)
mailsentry-cli category preset add <id> [--name N] [--target-folder F] [--threshold T] [--priority P] [--upsert]
mailsentry-cli category preset sync [--force]   # 未編集のプリセット由来カテゴリの指示文を最新化

mailsentry-cli jev set-key [--key <key>]  # Jev API キー設定 (--key 省略時は対話的にマスク入力)
mailsentry-cli jev show-key             # マスク表示のみ (例: sk-a****bcd)
mailsentry-cli jev test                 # 簡単な疎通確認 (サンプルテキストで分類を試す)

mailsentry-cli schedule install [--yes] [--print-only]   # 既定で登録まで実行 (確認あり)
mailsentry-cli schedule status
mailsentry-cli schedule uninstall

mailsentry-cli run --once [--account <name>] [--dry-run] [--limit N]  # 手動で振り分けを1回実行
mailsentry-cli log show [--account <name>] [--limit N]
```

`mailsentry-sorter` にも同様に `--dry-run`/`--limit` オプションがある
(`mailsentry-cli run` と処理本体を共有しているため)。

## 2. 初回起動時の挙動

- `~/.mailsentry` が存在しない場合は作成し、DB を初期化 (マイグレーション適用)。
- 既定カテゴリの自動投入は現状行わない。`category preset add spam` で `spam`
  プリセットを追加する (ADR-0006)。フォルダ名の提案・確認を伴う対話的な
  自動投入は未実装。

## 3. 入力バリデーション

- `account add` は接続テストを行わずに保存する。登録後に `account test` で
  接続できることを確認する。
- パスワード/API キーは端末エコーを無効化して入力を受け取る (`rpassword`)。

## 4. `run --once --dry-run` の挙動

- 実際のフォルダ移動を行わず、Jev の分類結果とどのフォルダへ移動する予定かのみを
  標準出力に表示する。設定確認・デバッグ用途。

## 4.1. `--limit N` の挙動

未処理メールのうち UID が大きい方 (新しい方) から N 件だけを対象にする
(大量の未処理メールがある場合に、まず新しいものから少しずつ確認/処理したい
というニーズに対応する。2026-09-24 追加)。

- **「未処理」の定義:** アカウントごとに記録している処理済み UID の区間集合
  (`processed_ranges`) に含まれない UID。`--limit` の有無・大きさを実行ごとに
  変えても、途中で新着が届いても、**もれなく・だぶりなく** 処理される。
- **dry-run と併用した場合:** 状態は一切変更しない。呼ぶたびに「次に実際の
  振り分けを行えば処理される新しい方 N 件」のプレビューを表示するだけなので、
  同じ条件で繰り返し呼んでも同じ結果になる。
- **実際の振り分けと併用した場合:** 同じ `--limit N` で繰り返し実行すると、
  未処理のうち新しい方 N 件ずつ処理していく。例: 最新 UID が 500 のとき
  N=100 なら 401〜500 を処理。150 通届いて最新が 650 になったら 551〜650。
  さらにもう一度で 501〜550 と 351〜400 (=未処理の新しい方 100 件)。
  処理済みの分は再度 Jev に問い合わせない。
- **`--limit` なしとの併用:** 通常実行 (昇順で未処理を全件処理) も同じ区間集合を
  参照するので、`--limit` 実行の途中で混ぜても、処理済みの分を再判定しない。
- 分類・移動でエラーが起きたメールは再試行待ちに記録し、次のメールへ進む。
  再試行は次回の実行の最初に行い、**N 件には数えない**。障害とみなして打ち切る
  条件は [03-classification-jev.md](03-classification-jev.md) #4 を参照。
- 実装の詳細・状態遷移は `mailsentry-core::pipeline` モジュールのコメントを
  参照。

## 4.2. `account mark-processed` の挙動

初回実行では、走査対象フォルダの全メールが Jev に送られる。既存のメールを
振り分ける必要がなければ、先にこのコマンドを実行し、以後に届くメールだけを
対象にする。

- UID の一覧だけを取得し、処理済み区間 `[1, 最大 UID]` と UIDVALIDITY を記録する。
  本文は取得せず、Jev にも送らない。メールの移動もしない。
- 再試行待ちのメールも取り消す (残すと次回の実行で Jev に送られるため)。
- サーバーが UIDVALIDITY を返さない場合は、何も記録せずエラーにする。
- 取り消すコマンドはない。

- `--if-uninitialized` を付けると、処理状態が既に記録されている場合は何もしない。
  スクリプトなどから繰り返し実行しても、未処理の新着を処理済みにしない。

## 4.3. `account remove` の挙動

アカウントとともに、処理済み区間・再試行待ち・分類ログ (`classification_log`) を
削除し、削除したログの件数を表示する。

`account mark-processed` と `account remove` は、振り分け処理と同じロックを取得する。
振り分けの実行中はエラーになる。

## 4.4. `--upsert` の挙動

`account add`・`category add`・`category preset add` は、同名の登録が既にあると
エラーになる。`--upsert` を付けると、エラーにせず指定した内容に合わせる。

- 省略したオプションは「変更しない」ではなく、既定値を指定したものとみなす。
- **`account add`:** ポート・TLS・パスワードを変更できる。処理状態は維持する。
  ホスト・ユーザー名・フォルダが変わる場合は、記録済みの処理状態が合わなくなるため
  エラーにする (`account remove` で削除してから登録し直す)。
- **`category add`:** 有効/無効の状態は変えない。
- **`category preset add`:** 指示文は変えない (最新化は `category preset sync` で行う)。
  同名でも、別のプリセットや自作のカテゴリならエラーにする。

## 4.5. DynamoDB の利用

`--dynamodb-table` を指定すると、保存先を DynamoDB に切り替える
([08-dynamodb-store.md](08-dynamodb-store.md))。

## 5. 出力形式

- 人間可読なテーブル形式を既定とし、`--json` オプションでスクリプト連携用の
  JSON 出力にも対応することを検討 (優先度低、MVP 必須ではない)。

## 6. GUI (Phase 2, 参考メモ)

GUI 実装時は `mailsentry-core` を共有し、`mailsentry-cli` と同等の機能を
グラフィカルに提供する。候補技術は `tauri` (Web 技術+Rust) または `egui`/`iced`
(ネイティブ Rust GUI) だが、選定は Phase 2 着手時に別途 ADR を起こす。
