# DynamoDB への保存

`aws` feature を有効にしてビルドすると使える、`Store` の DynamoDB 実装
(`DynamoDbStore`) と、それを使う `mailsentry-cli` の仕様。採用の経緯は [ADR-0005](../adrs/0005-store-abstraction.md)、
各項目の意味は [02-data-model.md](02-data-model.md) を参照。

> `mailsentry-sorter` と `mailsentry-cli schedule` は DynamoDB に対応していない。
> 定期実行には AWS Lambda 版 ([09-lambda.md](09-lambda.md)) を使う。

## 1. テーブルの要件

テーブルは MailSentry では作成しない。次の構成であらかじめ用意する。

| 項目 | 値 |
|---|---|
| パーティションキー | `pk` (文字列) |
| ソートキー | `sk` (文字列) |
| TTL の属性 | `expires_at` (分類ログの自動削除に使う) |
| セカンダリインデックス | 不要 |

必要な権限は `dynamodb:GetItem`・`PutItem`・`UpdateItem`・`DeleteItem`・`Query`・
`BatchWriteItem`。加えて、シークレットを読む操作 (`run`、`account test`、
`account mark-processed`、`jev test` など) には `ssm:GetParameter` と、パラメータの
暗号化に使った KMS キーの `kms:Decrypt` が必要。

## 2. 項目

| `pk` | `sk` | 内容 |
|---|---|---|
| `CONFIG` | `ACCOUNT#<名前>` | アカウント設定 |
| `CONFIG` | `CATEGORY#<名前>` | カテゴリ設定 |
| `CONFIG` | `SETTING#<キー>` | グローバル設定 |
| `STATE#<アカウント名>` | `CURSOR` | 処理済み UID の区間集合 (`ranges`) と `uid_validity` |
| `STATE#<アカウント名>` | `RETRY#<UID>` | 再試行待ちのメール (UID は 10 桁に 0 埋め) |
| `LOCK` | `LOCK` | 多重起動防止のロック (取得者と期限)。期限は CLI では 30 分、Lambda では関数の残り時間 |
| `LOG#<アカウント名>` | `<日時>#<UID>` | 分類ログ。90 日後に削除対象になる |

項目の形式は MailSentry の内部仕様であり、変更することがある。設定の登録や変更は、
テーブルへ直接書き込まず、MailSentry を通して行うこと。

## 3. SQLite との違い

- **初期化していないアカウントは処理しない。** `CURSOR` が無い場合、SQLite のように
  「全メールが未処理」とはみなさず、エラーにする。項目の消失や設定の誤りで、受信箱の
  全メールを Jev に送ることを防ぐため。`CURSOR` は既存メールを処理済みにする操作
  (`account mark-processed`) で作る。
- **UIDVALIDITY が変化した場合も処理しない。** SQLite では最初から走査し直すが、
  DynamoDB では同じ理由でエラーにする。記録は変更しないので、`account mark-processed`
  (`--if-uninitialized` は付けない) を実行するまで、毎回エラーになる。
- アカウントとカテゴリは ID を持たず、名前だけで識別する。
- 分類ログは保存期間が過ぎると自動で削除される (SQLite では削除しない)。
- アカウントの削除は、1つのトランザクションでは行わない。設定を最後に削除するので、
  途中で失敗しても、もう一度実行すれば残りを削除できる。

- IMAP パスワードと Jev API キーは、暗号文ではなく SSM パラメータの名前を保存する。

## 4. `mailsentry-cli` からの利用

リリースの `mailsentry-cli-aws-linux-x86_64.tar.gz` を使うか、次のようにビルドする。

```sh
cargo build --release -p mailsentry-cli --features aws
```

`--dynamodb-table <テーブル名>` または環境変数 `MAILSENTRY_DYNAMODB_TABLE` を指定すると、
SQLite の代わりに DynamoDB を使う。`~/.mailsentry` は使わない。認証情報とリージョンは
AWS の標準の方法 (環境変数、共有設定ファイル、実行ロール等) で指定する。

パスワードと API キーは、あらかじめ SSM Parameter Store に `SecureString` で保存し、
パラメータの名前を渡す。`mailsentry-cli` は値を登録しない。

### 繰り返し実行できる登録

次のコマンドは対話入力がなく、何度実行しても同じ結果になる。構成管理ツールや
スクリプトから、設定を変更するたびに実行してよい。

```sh
export MAILSENTRY_DYNAMODB_TABLE=mailsentry

mailsentry-cli account add --upsert --name main --host imap.example.com \
  --username user@example.com --password-parameter /mailsentry/main/password
mailsentry-cli jev set-key --key-parameter /mailsentry/jev-api-key
mailsentry-cli category preset add spam --target-folder Spam --upsert
mailsentry-cli category preset sync
mailsentry-cli account mark-processed main --if-uninitialized
```

- `mark-processed` には必ず `--if-uninitialized` を付ける。付けないと、実行のたびに
  未処理の新着まで処理済みになる。
- `--upsert` は、登録をやめた設定を削除しない。`account remove` や `category remove` を
  別途実行する。

## 5. テスト

どの `Store` 実装も満たすべき振る舞いは `store_contract` モジュールにまとめ、SQLite と
DynamoDB の両方で実行する。DynamoDB 側は
[DynamoDB Local](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.html)
を使うため、既定では実行しない (AWS への接続や認証情報は不要)。

```sh
docker run --rm -p 8000:8000 amazon/dynamodb-local
cargo test -p mailsentry-core --features aws -- --include-ignored
```

接続先は環境変数 `DYNAMODB_TEST_ENDPOINT` で変更できる (既定 `http://127.0.0.1:8000`)。
`mailsentry-cli` の結合テストはテーブルを別途用意する必要がある。手順は
`.github/workflows/ci.yml` を参照。
