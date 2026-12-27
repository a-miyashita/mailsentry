# データモデル仕様

対象 DB: `~/.mailsentry/mailsentry.db` (`rusqlite` / `bundled` feature。[ADR-0001](../adrs/0001-storage-engine.md) 参照)

## 1. `schema_migrations`

マイグレーション管理用。

| カラム | 型 | 説明 |
|---|---|---|
| version | INTEGER PK | 適用済みマイグレーション番号 |
| applied_at | TEXT | 適用日時 (ISO8601) |

## 2. `accounts` — IMAP アカウント

| カラム | 型 | 説明 |
|---|---|---|
| id | INTEGER PK | |
| name | TEXT UNIQUE | 表示名 (ユーザー任意入力) |
| imap_host | TEXT | 例: `imap.gmail.com` |
| imap_port | INTEGER | 例: 993 |
| imap_use_tls | INTEGER (bool) | 通常は 1 (TLS 必須) |
| username | TEXT | ログイン ID |
| secret_ref | TEXT | ローカル鍵ファイル (`secret.key`) で暗号化された
  パスワードへの参照 (実体は暗号文そのもの、または暗号文を指すID)。詳細は
  [ADR-0003](../adrs/0003-secret-storage.md) |
| source_folder | TEXT | 走査対象フォルダ (既定 `INBOX`) |
| last_uid | INTEGER | 直近まで処理した IMAP UID (UIDVALIDITY も別途保持) |
| uid_validity | INTEGER | IMAP UIDVALIDITY (変化した場合は last_uid をリセット) |
| enabled | INTEGER (bool) | 有効/無効フラグ |
| created_at / updated_at | TEXT | |

> 複数 IMAP アカウントへの対応は確定要件 (2026-09-23 ヒアリングで確認)。
> 本スキーマ・CLI は最初から複数アカウント登録を前提とする。

## 3. `categories` — 分類カテゴリ

| カラム | 型 | 説明 |
|---|---|---|
| id | INTEGER PK | |
| name | TEXT UNIQUE | 例: `spam`, `newsletter`, `receipt` (ユーザーが CLI から自由に追加可能) |
| rule_type | TEXT | 既定 `jev_classification`。将来のホワイトリスト/
  ブラックリスト等の拡張用区分。[ADR-0004](../adrs/0004-category-rule-extensibility.md) |
| jev_instructions | TEXT | Jev に渡す質問文・判定基準の説明文 (`rule_type = jev_classification` のときのみ使用) |
| target_folder | TEXT | マッチ時の移動先 IMAP フォルダ名 |
| threshold | REAL | この確率以上でマッチ扱い (既定 0.5 目安、要調整) |
| priority | INTEGER | 複数カテゴリがマッチした場合の優先順位 (小さいほど優先。
  優先順位順の排他的振り分けを採用、確定済み) |
| create_folder_if_missing | INTEGER (bool) | 対象フォルダが無い場合に自動作成するか |
| enabled | INTEGER (bool) | |
| created_at / updated_at | TEXT | |

カテゴリは固定セットではなく、ユーザーが CLI (`category add/edit/remove`) から
自由に追加・編集・削除できる可変リストとする(確定要件)。`spam` はセットアップ
時に既定カテゴリとして自動投入する想定 (target_folder はアカウントの
`Junk`/`Spam` を初期値提案)。

## 4. `settings` — グローバル設定 (Key-Value)

| カラム | 型 | 説明 |
|---|---|---|
| key | TEXT PK | 例: `jev_api_key_ref`, `jev_endpoint`, `jev_model`,
  `poll_interval_minutes`, `log_level` |
| value | TEXT | |
| updated_at | TEXT | |

`jev_api_key_ref` も `secret_ref` と同様、ローカル鍵ファイルで暗号化した値
(または暗号文への参照) とし、DB に平文で API キーを置かない
([ADR-0003](../adrs/0003-secret-storage.md))。

## 5. `classification_log` — 実行ログ

| カラム | 型 | 説明 |
|---|---|---|
| id | INTEGER PK | |
| account_id | INTEGER FK → accounts.id | |
| message_uid | INTEGER | 対象メールの IMAP UID |
| message_id_header | TEXT | Message-ID ヘッダー (重複検知・デバッグ用) |
| matched_categories | TEXT (JSON) | 例: `[{"category":"spam","probability":0.94}, ...]` |
| resolved_category | TEXT NULL | 実際に振り分けに使ったカテゴリ (優先順位解決後) |
| moved_to_folder | TEXT NULL | 実際の移動先 (未マッチなら NULL) |
| jev_raw_response | TEXT NULL | デバッグ用。サイズ上限を設けて保存 (機微情報を含む
  可能性があるため保存要否は運用時に再検討) |
| status | TEXT | `moved` / `skipped` / `error` |
| error_message | TEXT NULL | |
| processed_at | TEXT | ISO8601 |

## 6. `message_retries` — 再試行待ちのメール

分類または移動に失敗したメール。成功するか、諦めるか、元のフォルダから
なくなった時点で削除する。UIDVALIDITY が変化した場合はすべて破棄する。
扱いの詳細は [03-classification-jev.md](03-classification-jev.md) #4。

| カラム | 型 | 説明 |
|---|---|---|
| account_id | INTEGER FK → accounts.id | 主キーの一部。アカウント削除時に連動して削除 |
| message_uid | INTEGER | 主キーの一部 |
| attempts | INTEGER | 失敗した回数 |
| first_failed_at | INTEGER | 最初に失敗した時刻 (UNIX 時刻、秒) |
| last_error | TEXT | 直近のエラー内容 |

## 7. インデックス方針

- `classification_log(account_id, processed_at)` に複合インデックス (ログ一覧表示用)
- `accounts(enabled)`, `categories(enabled, priority)` に部分インデックスまたは
  通常インデックス

## 8. ファイル権限

- `~/.mailsentry` ディレクトリは作成時に Linux では `0700`、Windows では
  ユーザープロファイル配下の既定 ACL (他ユーザー非アクセス) に依存する。
- ディレクトリ内の各ファイル (DB、`secret.key` 等) は Linux では `0600` を
  既定とする。
- DB に平文の秘密情報を置かない方針 ([ADR-0003](../adrs/0003-secret-storage.md))
  だが、これは同一 OS ユーザー権限を奪われた場合の防御にはならない点を
  踏まえ、上記パーミッションを主たる防御境界として運用する。
