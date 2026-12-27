# DynamoDB への保存

`mailsentry-core` の `dynamodb` feature を有効にすると使える `Store` 実装
(`DynamoDbStore`) の仕様。採用の経緯は [ADR-0005](../adrs/0005-store-abstraction.md)、
各項目の意味は [02-data-model.md](02-data-model.md) を参照。

> 現時点では `mailsentry-core` のライブラリとしてのみ提供する。`mailsentry-cli` と
> `mailsentry-sorter` からはまだ選択できない。

## 1. テーブルの要件

テーブルは MailSentry では作成しない。次の構成であらかじめ用意する。

| 項目 | 値 |
|---|---|
| パーティションキー | `pk` (文字列) |
| ソートキー | `sk` (文字列) |
| TTL の属性 | `expires_at` (分類ログの自動削除に使う) |
| セカンダリインデックス | 不要 |

必要な権限は `dynamodb:GetItem`・`PutItem`・`UpdateItem`・`DeleteItem`・`Query`・
`BatchWriteItem`。

## 2. 項目

| `pk` | `sk` | 内容 |
|---|---|---|
| `CONFIG` | `ACCOUNT#<名前>` | アカウント設定 |
| `CONFIG` | `CATEGORY#<名前>` | カテゴリ設定 |
| `CONFIG` | `SETTING#<キー>` | グローバル設定 |
| `STATE#<アカウント名>` | `CURSOR` | 処理済み UID の区間集合 (`ranges`) と `uid_validity` |
| `STATE#<アカウント名>` | `RETRY#<UID>` | 再試行待ちのメール (UID は 10 桁に 0 埋め) |
| `LOG#<アカウント名>` | `<日時>#<UID>` | 分類ログ。90 日後に削除対象になる |

項目の形式は MailSentry の内部仕様であり、変更することがある。設定の登録や変更は、
テーブルへ直接書き込まず、MailSentry を通して行うこと。

## 3. SQLite との違い

- **初期化していないアカウントは処理しない。** `CURSOR` が無い場合、SQLite のように
  「全メールが未処理」とはみなさず、エラーにする。項目の消失や設定の誤りで、受信箱の
  全メールを Jev に送ることを防ぐため。`CURSOR` は既存メールを処理済みにする操作で作る。
- アカウントとカテゴリは ID を持たず、名前だけで識別する。
- 分類ログは保存期間が過ぎると自動で削除される (SQLite では削除しない)。
- アカウントの削除は、1つのトランザクションでは行わない。設定を最後に削除するので、
  途中で失敗しても、もう一度実行すれば残りを削除できる。

## 4. テスト

どの `Store` 実装も満たすべき振る舞いは `store_contract` モジュールにまとめ、SQLite と
DynamoDB の両方で実行する。DynamoDB 側は
[DynamoDB Local](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.html)
を使うため、既定では実行しない (AWS への接続や認証情報は不要)。

```sh
docker run --rm -p 8000:8000 amazon/dynamodb-local
cargo test -p mailsentry-core --features dynamodb -- --include-ignored
```

接続先は環境変数 `DYNAMODB_TEST_ENDPOINT` で変更できる (既定 `http://127.0.0.1:8000`)。
