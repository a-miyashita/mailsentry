# MVP 実装プラン

前提: [docs/specs/99-open-questions.md](../specs/99-open-questions.md) の
未確定事項 (Q1〜Q8) は 2026-09-23 のヒアリングで全て解決済み。

## Phase 0: 設計確定 — 完了 (2026-09-23)

- [x] Q1〜Q8 の回答を得て、関連する仕様書・ADR を更新する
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
- [x] 未処理メール取得 (`fetch_since_uid`、UID ベース。`BODY.PEEK` を使い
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

## Phase 3: Jev クライアント

- [ ] `EmailClassifier` trait 定義
- [ ] 公式ドキュメントで API スキーマを再確認し、`JevClassifier` 実装
- [ ] `MockClassifier` (固定/シナリオ応答) を用いたユニットテスト
- [ ] レート制限・リトライ・エラーハンドリングの実装

## Phase 4: 振り分けロジック (mailsentry-sorter)

- [ ] ロックファイルによる多重起動防止
- [ ] アカウント/カテゴリ設定の読込 → Jev 呼び出し → しきい値判定 →
  優先順位解決 → IMAP MOVE の一連の処理を実装
- [ ] `classification_log` への記録
- [ ] `--dry-run` オプション

## Phase 5: 設定プログラム (mailsentry-cli)

- [x] `account` / `category` / `jev` / `log` サブコマンド実装 (Phase 1 で前倒し実装済み。
  `account test` は IMAP 未実装のためスタブ)
- [x] 初回起動時のディレクトリ・DB 初期化 (Phase 1 で前倒し実装済み)
- [ ] 既定 `spam` カテゴリの自動投入 (`categories::ensure_default_spam_category`
  は実装済みだが未配線。IMAP フォルダ一覧取得 (Phase 2) が前提のため、
  `Junk`/`Spam` らしきフォルダ名を提案する UX と合わせて Phase 2 以降で配線する)
- [ ] `run --once` (手動実行) 実装

## Phase 6: スケジューラ連携

- [ ] Windows: `schtasks` 登録コマンドの生成/実行 (`schedule install`)
- [ ] Linux: crontab エントリの生成/追加 (`schedule install`)
- [ ] `schedule status` / `schedule uninstall` 実装

## Phase 7: 結合テスト・パッケージング

- [ ] 実際の IMAP アカウント (Gmail/その他) を用いた E2E 確認
- [ ] Windows/Linux 向けバイナリのビルド・配布方法整備
  (`cargo-dist` 等の検討)
- [ ] README・利用者向けセットアップ手順の整備

## Phase 8 (将来, Phase 2 スコープ)

- [ ] GUI 設定プログラム (`mailsentry-gui`) の技術選定 (別途 ADR) と実装
- [ ] ホワイトリスト/ブラックリスト等のルールベース機能
  (`categories.rule_type` 拡張、[ADR-0004](../adrs/0004-category-rule-extensibility.md) 参照。
  MVP の Jev 分類精度を見て要否判断)
- [ ] systemd timer 対応 (cron の代替、将来検討)
