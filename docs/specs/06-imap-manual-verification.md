# IMAP 疎通確認 (手動検証手順)

`mailsentry-core::imap_client` の単体テストは fake IMAP サーバーによる
プロトコルレベルの検証(LOGIN/LIST/SELECT/UID FETCH/UID COPY/UID
STORE/EXPUNGE/LOGOUT の応答解析)のみをカバーしている。実際のメール
プロバイダに対する TLS 接続・認証・文字コード等の検証は、本ドキュメントの
手順に従って手動で行うこと。

## 前提

- 対象アカウントで IMAP アクセスが有効になっていること。
- 2 要素認証を有効にしているプロバイダ (Gmail 等) では、通常のログイン
  パスワードではなく **アプリパスワード** の発行が必要 (docs/specs/00-overview.md
  #6 の通り、本ツールは OAuth2 に対応しないため)。

## 手順

```sh
# 1. アカウントを登録する (パスワードは対話入力を推奨)
cargo run -p mailsentry-cli -- account add \
  --name gmail-test \
  --host imap.gmail.com \
  --port 993 \
  --username your-address@gmail.com

# 2. 疎通確認を実行する
cargo run -p mailsentry-cli -- account test gmail-test
```

## 成功時の出力例

```
imap.gmail.com:993 へ接続しています...
接続に成功しました。フォルダ (7 件): INBOX, [Gmail]/Sent Mail, [Gmail]/Drafts, ...
```

## よくある失敗と対処

| 症状 | 原因の目安 | 対処 |
|---|---|---|
| `Connection refused` | ホスト名/ポート間違い、ファイアウォールで 993 番ブロック | `--host`/`--port` を再確認、社内ネットワークなら IT 部門に確認 |
| `IMAP サーバーへのログインに失敗しました` | パスワード誤り、2FA アカウントで通常パスワードを使用 | Gmail 等はアプリパスワードを発行して使用 |
| `TLS エラー: システムのルート証明書の読み込みに失敗しました` | OS のルート証明書ストアにアクセスできない (`rustls-native-certs` 使用) | Linux では `ca-certificates` パッケージがインストールされているか確認 |
| `TLS エラー: ...` (証明書検証失敗) | 自己署名証明書を使う社内メールサーバー等 | 現時点では自己署名証明書は未対応。必要になれば「信頼するCA証明書を
  追加登録する」設定を Phase 7 以降で検討する |

## 未検証の項目 (実アカウントでの確認が望ましい)

- 実際のメールプロバイダでの `fetch_since_uid` (ENVELOPE の文字コード、
  日本語件名の MIME エンコード `=?UTF-8?B?...?=` は現状 lossy な UTF-8
  変換のみでデコードしていない。Phase 3 で正しくデコードする)
- `move_message` によるフォルダ移動 (Gmail は「移動」の概念がラベル操作に
  近く、`[Gmail]/All Mail` との関係で挙動が特殊なため、実運用前に要確認)
- 大量メール (1000通超) に対する `UID FETCH` のレスポンスサイズ・タイムアウト
