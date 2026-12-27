# ADR-0005: 保存先の抽象化

## ステータス

承認 (Accepted) — 2026-12-27

`Store` trait と SQLite 実装は導入済み。DynamoDB 実装は未実装。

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

(なし)
