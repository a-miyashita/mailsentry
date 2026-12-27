# ADR-0005: 保存先の抽象化

## ステータス

承認 (Accepted) — 2026-12-27

`Store` trait と、SQLite・DynamoDB の各実装は導入済み。AWS Lambda 版の振り分けプログラムも導入済み。

## コンテキスト

これまでは、通常のサーバーや PC で cron などから定期実行し、設定と処理状態を
ローカルの SQLite に保存することを想定していた ([ADR-0001](0001-storage-engine.md))。
これに加えて、AWS Lambda + DynamoDB の構成にも対応する。

## 決定

保存先への読み書きを `mailsentry_core::Store` trait に切り出す。ローカル実行では
引き続き SQLite (`SqliteStore`) を使い、ADR-0001 の決定は変えない。AWS Lambda では
DynamoDB 実装を使う。

## 影響

- `pipeline`・sorter・cli は `Store` のみに依存し、SQLite を直接参照しない。
- アカウントに属するデータの操作は、ID ではなく `Account` を受け取る。保存先に
  よってキーにする項目が異なるため。
- 保存先を増やす際は `Store` を実装すればよく、振り分け処理の変更は不要。

## Amendments

- 2026-12-27: DynamoDB 実装を追加した ([08-dynamodb-store.md](../specs/08-dynamodb-store.md))。
  - Cargo の `aws` feature で分け、既定のビルドには AWS SDK を含めない。
  - AWS SDK は非同期だが、`Store` は同期のままとする。IMAP と Jev の処理が同期で
    あり、全体を非同期にする利点が小さいため。`DynamoDbStore` が専用のランタイムを
    内部に持つ。
- 2026-12-27: `mailsentry-cli` から DynamoDB を使えるようにした。
  - DynamoDB を使う場合、認証情報は SSM Parameter Store に置き、DynamoDB には
    パラメータの名前だけを保存する。[ADR-0003](0003-secret-storage.md) の鍵ファイルは
    複数の環境で共有しにくいため。ローカル実行の保存方式は変えない。
  - 設定は `mailsentry-cli` で登録し、テーブルへの直接の書き込みは想定しない。
    項目の形式を内部仕様にとどめ、変更できるようにするため。
- 2026-12-27: AWS Lambda 版の振り分けプログラム `mailsentry-lambda` を追加した
  ([09-lambda.md](../specs/09-lambda.md))。
  - DynamoDB を使う場合は、UIDVALIDITY が変化しても自動で最初からやり直さず、
    エラーにして明示的な初期化を待つ。無人で動かすため、受信箱の全メールを意図せず
    Jev に送ることを避ける。
  - `cargo build --workspace` で AWS SDK をビルドしないよう、独立した crate とし、
    `aws` feature が有効なときだけビルドする。
