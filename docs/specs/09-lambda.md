# AWS Lambda での実行

`mailsentry-lambda` は、振り分けプログラムの AWS Lambda 版。設定と処理状態は DynamoDB、
認証情報は SSM Parameter Store から読む ([08-dynamodb-store.md](08-dynamodb-store.md))。
Lambda 関数などの AWS リソースは、MailSentry では作成しない。

## 1. 動作

- 呼び出し1回につき、有効な全アカウントの振り分けを1回行う。イベントの内容は使わない。
  EventBridge Scheduler などから定期的に呼び出す。
- 1通ごとに処理状態を保存する。関数の制限時間が近づくと、新しいメールの処理を始めずに
  正常終了し、残りは次回の実行で処理する。制限時間のうち最後の 120 秒 (制限時間が
  4 分未満なら後半の半分) は、処理中のメールを終えるために残す。
- 別の実行がロックを取得中なら、何もせず正常終了する。ロックは関数の制限時間が過ぎると
  無効になるため、強制終了されても次回以降の実行を妨げない。
- 1通でも失敗した場合、アカウントの処理を続けられない場合、設定が足りない場合は、
  呼び出しを失敗にする。Lambda の `Errors` メトリクスで検知できる。失敗したメールの
  再試行は通常の実行と同じ ([03-classification-jev.md](03-classification-jev.md) #4)。

戻り値は `{"status":"ok","moved":2,"skipped":5}`、ロック中なら `{"status":"locked"}`。

## 2. 関数の設定

| 項目 | 値 |
|---|---|
| ランタイム | `provided.al2023` |
| 環境変数 | `MAILSENTRY_DYNAMODB_TABLE` (必須): テーブル名 |
| 制限時間 | 5 分以上を推奨 |
| 非同期呼び出しの再試行 | 0 回を推奨 (失敗したメールは次回の定期実行で再試行するため) |
| ネットワーク | IMAP サーバー (993 番など) と Jev API に接続できること。VPC は不要 |

実行ロールには、[08-dynamodb-store.md](08-dynamodb-store.md) #1 の DynamoDB・SSM・KMS の
権限と、CloudWatch Logs への書き込み権限が必要。

## 3. 入手とビルド

リリースの `mailsentry-lambda-arm64.zip` を、関数のコードに指定する (アーキテクチャは
`arm64`)。自動で配置する場合は、バージョンと SHA-256 を固定するとよい。

自分でビルドする場合は、Zig と [cargo-lambda](https://www.cargo-lambda.info/) を使う
(Zig 0.17.1 と cargo-lambda 1.9.2 で確認)。`target/lambda/mailsentry-lambda/` に
`bootstrap.zip` ができる。

```sh
cargo lambda build --release --arm64 --output-format zip -p mailsentry-lambda --features aws
```

## 4. 使い始める手順

1. テーブルと SSM パラメータを用意する。
2. `mailsentry-cli` でアカウント・カテゴリ・Jev API キーを登録し、
   `account mark-processed <名前> --if-uninitialized` で初期化する
   ([08-dynamodb-store.md](08-dynamodb-store.md) #4)。初期化していないアカウントは
   処理されず、呼び出しが失敗する。
3. 関数を1回手動で呼び出し、ログを確認してから、定期実行を有効にする。
