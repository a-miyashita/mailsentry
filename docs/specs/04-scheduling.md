# スケジューリング仕様

振り分けプログラム (`mailsentry-sorter`) はそれ自体では常駐せず、OS のスケジューラ
から定期的に起動される 1 回実行のバッチプログラムとして設計する。
AWS Lambda で動かす場合は [09-lambda.md](09-lambda.md) を参照。

## 1. 多重起動防止

- `~/.mailsentry/mailsentry.lock` をロックファイルとして使用。`mailsentry-cli` の
  `run`・`account mark-processed`・`account remove` も同じロックを取得する。
- 起動時にロック取得を試み、既に他プロセスが実行中であれば即座に終了コード
  (例: `75` = 一時的に処理不可) で終了しログに記録する。
- 前回異常終了でロックが残存するケースに備え、ロックファイルに PID と開始時刻を
  記録し、一定時間 (例: 30分) 以上経過している場合は陳腐化ロックとして解除する。

## 2. Windows: タスクスケジューラ

- タスク登録は `schtasks.exe` コマンドを利用する。
- 想定登録例 (設定プログラムが生成、または実行するコマンド):

  ```
  schtasks /Create /TN "MailSentry Sorter" ^
    /TR "\"C:\Path\To\mailsentry-sorter.exe\" --config-dir \"%USERPROFILE%\.mailsentry\"" ^
    /SC MINUTE /MO 15 /RL LIMITED /F
  ```

- トリガー間隔 (既定 15 分) は `settings.poll_interval_minutes` に基づき生成する。
- ログオン状態に依存しない実行 (`/RU`, `/RP` 等) が必要かどうかは、パスワード
  保存を伴うため既定では「ユーザーログオン時のみ実行」とし、常時実行が必要な
  場合はユーザーに追加設定を促す。

## 3. Linux: cron

- ユーザー crontab (`crontab -l` / `crontab -` を用いた編集) にエントリを追加する。
- 想定登録例:

  ```
  */15 * * * * /home/<user>/.local/bin/mailsentry-sorter --config-dir "$HOME/.mailsentry" >> "$HOME/.mailsentry/logs/cron.log" 2>&1
  ```

- systemd timer を使う選択肢もあるが、より広い環境で使える cron を第一実装とする。systemd timer 対応は将来拡張候補として ADR に記録する
  のみに留める。

## 4. 登録作業の自動化範囲

設定プログラムが `schtasks` / `crontab` を直接実行してタスク登録まで行う。
既定動作は自動登録とし、
安全のため実行前に登録内容 (コマンド・間隔) を表示して確認を求める。
確認なしで自動化したい場合や、内容だけ確認したい場合のために
`--yes` (確認スキップ) と `--print-only` (表示のみで登録しない) の
オプションも用意する。

## 5. 実行結果の可視性

- `mailsentry-sorter` は実行結果を `classification_log` に記録するとともに、
  終了コードで成否を返す (スケジューラのタスク履歴で成功/失敗を判別可能にする)。
- 標準エラー出力にも簡潔なサマリを出し、cron/タスクスケジューラのログにも
  残るようにする。
