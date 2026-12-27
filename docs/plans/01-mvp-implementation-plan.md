# MVP 実装プラン

前提: 初期設計の論点 (Q1〜Q8) と決定は
[docs/specs/99-open-questions.md](../specs/99-open-questions.md) を参照。

本書は各 Phase 完了時点の記録であり、その後の変更は原則として反映していない。現在の仕様は
[docs/specs/](../specs/) を参照。

## Phase 0: 設計確定 — 完了 (2026-09-23)

- [x] Q1〜Q8 を決定し、関連する仕様書・ADR を更新する
- [x] ADR-0001 (storage engine), ADR-0003 (secret storage) を Accepted に更新
- [x] ADR-0004 (category/rule extensibility) を新規作成

## Phase 1: プロジェクト基盤 — 完了 (2026-09-23)

- [x] Cargo workspace 作成 (`mailsentry-core` / `mailsentry-sorter` /
  `mailsentry-cli`)
- [x] `~/.mailsentry` ディレクトリ解決・作成処理 (Linux で動作確認済み。
  Windows 側の動作確認は Phase 7 の実機テストで実施)
- [x] DB スキーマ定義・マイグレーション機構の実装 (schema_migrations テーブル)
- [x] シークレット保存モジュールの実装 (`chacha20poly1305` + ローカル鍵ファイル、
  ADR-0003 準拠)
- [x] CI 設定 (`.github/workflows/ci.yml`、ubuntu-latest / windows-latest
  マトリクスで build/test/fmt/clippy を実行)

前倒しで Phase 5 (`mailsentry-cli` の `account`/`category`/`jev`/`log`
サブコマンド) の CRUD 部分もあわせて実装済み。IMAP 接続・Jev 呼び出しに
依存する部分 (`account test`, `jev test`, `run`, `schedule *`) は
該当 Phase まで動作しないスタブとして用意している。

mailsentry-core: 30 ユニットテスト (accounts/categories/settings/log/db/
migrations/paths/secret 各モジュール) が通過、`cargo fmt`/`cargo clippy`
(warnings を error 扱い) もクリーン。

## Phase 2: IMAP クライアント — 完了 (2026-09-23)

- [x] TLS 接続 (`rustls` + `rustls-native-certs`)、ログイン、フォルダ一覧取得
  (`mailsentry-core::imap_client`)
- [x] 未処理メール取得 (当初は `fetch_since_uid`、現在は UID 一覧 `list_uids_since` + 本文 `fetch_messages` の2段階。UID ベース。`BODY.PEEK` を使い
  `\Seen` を変化させない)。UIDVALIDITY 自体は `select()` の戻り値
  (`MailboxInfo::uid_validity`) で取得できるようにしたが、変化時に
  `last_uid` をリセットする判断ロジックは Phase 4 (sorter 側のポリシー) で実装
- [x] メール移動 (`move_message`): `MOVE` 拡張 (RFC 6851) の対応状況に
  依存しないよう `COPY` + `\Deleted` + `EXPUNGE` で実装。フォルダ自動作成
  オプション込み
- [x] `account test` サブコマンドを実装し、実アカウントでの疎通確認手順を
  [docs/specs/06-imap-manual-verification.md](../specs/06-imap-manual-verification.md)
  に記載

fake IMAP サーバー (LOGIN/LIST/SELECT/UID FETCH/UID COPY/UID STORE/
EXPUNGE/LOGOUT に応答) に対する結合テストを 6 件追加、mailsentry-core の
テストは計 36 件。実プロバイダに対する検証は上記ドキュメントの手順に
沿った手動確認が必要 (RFC 2047 ヘッダーデコードや Gmail 固有のラベル
挙動など、Phase 3 以降で対応する既知の未検証事項も記載)。

## Phase 3: Jev クライアント — 完了 (2026-09-23、実 API で動作確認済み)

- [x] `EmailClassifier` trait 定義 (`mailsentry-core::jev_client`)
- [x] `JevClassifier` 実装。当初は公開情報から組み立てた暫定スキーマだったが、
  実際の API で確認したところ `noul` 型質問の
  レスポンス形式が想定と異なり (`{"noul":{"probability":0.98}}` ではなく
  `{"noul":0.98}` と数値が直接入る)、`error decoding response body` で
  失敗することが判明。`JevAnswer.noul` を `Option<f64>` に修正して解決
  (docs/specs/03-classification-jev.md #2 に確認済みの実形式を記載)。
  あわせて、レスポンス解析失敗時にエラーメッセージへ本文の抜粋を含めるよう
  改善 (次に同種の不一致が起きた際に原因を特定しやすくするため)
- [x] `MockClassifier` (固定応答) を実装し、IMAP 未接続でもロジックをテスト可能に
- [x] レート制限 (429) はリトライ、認証エラー (401/403) は即時失敗、
  5xx/ネットワークエラーはリトライ (指数バックオフ、既定3回) を実装

fake HTTP サーバーによる結合テストを7件追加 (成功レスポンス解析、認証
エラーの即時失敗、レート制限からのリトライ成功、リトライ上限到達、
レスポンス解析失敗時のエラーメッセージ検証、質問0件時のネットワーク
呼び出し省略、モック分類器)。加えて、しきい値判定・優先順位解決を担う
`mailsentry-core::sorting` モジュールも実装 (5テスト)。

`choice`/`score` 型の質問のレスポンス形式、401/403/429 時のエラーボディ、
実際のレート制限値は未確認 (今回確認したのは `noul` 型の成功レスポンスの
み)。想定外のレスポンスに遭遇した場合はエラーメッセージ中の本文抜粋を
手がかりに `jev_client.rs` を更新すること。

## Phase 4: 振り分けロジック (mailsentry-sorter) — 完了 (2026-09-23)

- [x] ロックファイルによる多重起動防止 (`mailsentry-core::lock`。PID・
  開始時刻を記録し、30分以上経過した陳腐化ロックは奪取する。
  `mailsentry-sorter`/`mailsentry-cli run` 共通)
- [x] アカウント/カテゴリ設定の読込 → Jev 呼び出し → しきい値判定 →
  優先順位解決 → IMAP MOVE の一連の処理を実装 (`mailsentry-core::pipeline`)
- [x] `classification_log` への記録
- [x] `--dry-run` オプション (DB 書き込み・実際の移動を行わず結果のみ表示)

UID 進捗は当初 `accounts.last_uid` (単一の水位線) で「連続して成功 (moved/skipped) した」
末尾まで進め、分類/移動エラー発生時点でそのアカウントの処理を打ち切って
次回再試行できるようにする方針とした (詳細は `pipeline.rs` 冒頭のコメント
参照)。fake IMAP サーバー + `MockClassifier` による結合テストを5件追加
(移動/対象外/dry-run/エラー時の停止/処理済みUIDの再取得防止)。
mailsentry-core のテストは計 57 件。ロック・振り分け・エラー時の終了
コード (75 = 多重起動) を実機で動作確認済み。

## Phase 5: 設定プログラム (mailsentry-cli) — 完了 (2026-09-23)

- [x] `account` / `category` / `jev` / `log` サブコマンド実装 (Phase 1 で前倒し実装済み)
- [x] 初回起動時のディレクトリ・DB 初期化 (Phase 1 で前倒し実装済み)
- [ ] 既定 `spam` カテゴリの自動投入 (その後、プリセットの追加に置き換えた。
  [ADR-0006](../adrs/0006-category-presets.md) 参照。IMAP フォルダ一覧取得と組み合わせて
  `Junk`/`Spam` らしきフォルダ名を提案する UX は将来の改善候補とする
  (必須機能ではなく、`category add` で手動登録すれば代替可能なため MVP としては許容))
- [x] `run --once` (手動実行、`mailsentry-sorter` と共通の `pipeline` を使用) 実装
- [x] `account test` (Phase 2)・`jev test` (Phase 3) の配線も完了

## Phase 6: スケジューラ連携 — 完了 (2026-09-23)

- [x] Windows: `schtasks` 登録コマンドの生成/実行 (`schedule install`)
- [x] Linux: crontab エントリの生成/追加 (`schedule install`)
- [x] `schedule status` / `schedule uninstall` 実装

`mailsentry-cli` 内に `scheduler` モジュールを実装。コマンド文字列/引数の
組み立て (`build_cron_line`/`merge_crontab`/`remove_from_crontab`/
`build_schtasks_*_args`) はプラットフォームに依らず常にコンパイル・
テストされる (8テスト)。実際に `crontab`/`schtasks` を呼び出す部分は
実行時に OS 判定して切り替える。`schedule install` は既定で確認プロンプトを
挟み (`--yes` でスキップ、`--print-only` で登録せず表示のみ)、
`mailsentry-sorter` のパスは自身の実行ファイルと同じディレクトリから
自動検出する (`--sorter-path` で上書き可)。

**検証状況:** `--print-only`・`status`・空の状態への `uninstall`
(書き込みを伴わない安全な no-op) は実機 (Linux) で動作確認済み。
実際に `crontab` へ書き込む `schedule install` (`--yes`/確認応答あり) の
実行、および Windows での `schtasks` 経路は未検証。
利用環境での実行時に確認すること
(Phase 7 の実機確認と合わせて実施を推奨)。

## Phase 7: 結合テスト・パッケージング — ドキュメント/配布整備は完了、実機 E2E は未実施 (2026-09-23)

- [ ] 実際の IMAP アカウント (Gmail/その他) を用いた E2E 確認
  — 利用環境での実施が必要
  ([docs/specs/06-imap-manual-verification.md](../specs/06-imap-manual-verification.md) 参照)
- [x] Windows/Linux 向けバイナリのビルド・配布方法整備
  (`cargo-dist` 等の外部ツールは導入せず、`.github/workflows/release.yml`
  で `cargo build --release` + `actions/upload-artifact` によるシンプルな
  構成とした。GitHub Releases への自動アップロードはリポジトリ公開時に
  別途配線する)
- [x] README・利用者向けセットアップ手順の整備
  ([docs/specs/07-user-guide.md](../specs/07-user-guide.md) を新規作成)

`cargo build --release --workspace` の成果物を `ldd` で確認したところ、
Linux では `libc`/`libm`/`libgcc_s` 以外の動的ライブラリに依存しない
(SQLite・TLS とも静的リンクできている。ADR-0001 の狙い通り)。

## Phase 8 (将来, Phase 2 スコープ)

- [ ] GUI 設定プログラム (`mailsentry-gui`) の技術選定 (別途 ADR) と実装
- [ ] ホワイトリスト/ブラックリスト等のルールベース機能
  (`categories.rule_type` 拡張、[ADR-0004](../adrs/0004-category-rule-extensibility.md) 参照。
  MVP の Jev 分類精度を見て要否判断)
- [ ] systemd timer 対応 (cron の代替、将来検討)
