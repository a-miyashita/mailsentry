# 利用者向けセットアップ手順

開発者ではない利用者が、リリースされたバイナリ一式 (`mailsentry-cli` /
`mailsentry-sorter`) を使って MailSentry を使い始めるための手順。
ソースからビルドする場合は [`README.md`](../../README.md) の
「ビルド・テスト」を参照。

## 1. 入手・配置

`.github/workflows/release.yml` が生成する `mailsentry-linux-x86_64.tar.gz`
(Linux) または `mailsentry-windows-x86_64.zip` (Windows) を展開し、
`mailsentry-cli` と `mailsentry-sorter` を同じフォルダに置く
(`schedule install` が `mailsentry-cli` と同じフォルダから
`mailsentry-sorter` を自動的に探すため)。

インストール先はどこでも構わない。以降のコマンド例では、そのフォルダに
`cd` しているか、フォルダを PATH に通しているものとする。

## 2. アカウント・カテゴリ・Jev API キーの登録

```sh
# IMAP アカウントを追加 (パスワードは対話入力でマスクされる)
mailsentry-cli account add --name work --host imap.example.com --username you@example.com

# 接続確認
mailsentry-cli account test work

# 組み込みプリセットからカテゴリを追加 (判定基準の文面を自分で書かなくてよい)
mailsentry-cli category preset list
mailsentry-cli category preset add spam --target-folder Spam
# 同梱の文面が改善されたら、未編集のプリセット由来カテゴリを最新化できる
mailsentry-cli category preset sync

# 分類カテゴリを自分で追加 (迷惑メール以外にも自由に追加できる)
mailsentry-cli category add --name newsletter --target-folder Newsletters \
  --instructions "This is a marketing newsletter the recipient subscribed to."

# Jev API キーを設定 (対話入力)
mailsentry-cli jev set-key

# Jev への疎通確認
mailsentry-cli jev test
```

### 既存のメールを対象外にする (任意)

初回実行では、受信箱にある全メールが分類のため Jev に送られる。今後届くメール
だけを振り分けたい場合は、最初に次のコマンドを実行する。今あるメールは移動も
分類もされず、処理済みとして記録される (取り消すコマンドはない)。

```sh
mailsentry-cli account mark-processed work
```

実行後は今あるメールが dry-run の対象からも外れる。判定結果を既存のメールで
試したい場合は、先に次の手順の dry-run を (`--limit` で件数を絞って) 行う。

## 3. まず dry-run で確認する

実際にメールを移動する前に、判定結果だけを確認できる。

```sh
mailsentry-cli run --once --dry-run
```

想定通りの分類・移動先になっていることを確認してから、実際に動かす。

```sh
mailsentry-cli run --once
```

## 4. スケジューラへ登録する

```sh
# まず内容を確認 (実際には登録しない)
mailsentry-cli schedule install --print-only

# 内容に問題なければ登録 (確認プロンプトが出る。--yes でスキップ可)
mailsentry-cli schedule install

# 登録状況の確認・解除
mailsentry-cli schedule status
mailsentry-cli schedule uninstall
```

Linux では `crontab`、Windows ではタスクスケジューラ (`schtasks`) に
登録される。既定では15分間隔で `mailsentry-sorter` が実行される
(`--interval-minutes` で変更可能)。

## 5. 実行結果の確認

```sh
mailsentry-cli log show --limit 20
```

うまく動かない場合は [`06-imap-manual-verification.md`](06-imap-manual-verification.md)
のトラブルシューティング表も参照。

## 既知の制約 (MVP 時点)

- IMAP は ID/パスワードのみ対応。Gmail 等の 2 要素認証アカウントは
  アプリパスワードを発行して使うこと (OAuth2 は未対応)。
- Jev の API は、分類に使う `noul` 型の成功レスポンスだけを実際の API で確認済み。
  エラー時のレスポンス形式などは未確認のため、想定外のエラーが出た場合は
  [`03-classification-jev.md`](03-classification-jev.md) の注意書きを参照。
- `schedule install` は実際の `crontab`/`schtasks` への書き込みを
  検証していない。初回はまず `--print-only` で内容を確認してから
  実行することを推奨する。
