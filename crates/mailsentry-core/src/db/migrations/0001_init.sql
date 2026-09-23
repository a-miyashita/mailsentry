-- docs/specs/02-data-model.md 準拠の初期スキーマ

CREATE TABLE accounts (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    name              TEXT NOT NULL UNIQUE,
    imap_host         TEXT NOT NULL,
    imap_port         INTEGER NOT NULL DEFAULT 993,
    imap_use_tls      INTEGER NOT NULL DEFAULT 1,
    username          TEXT NOT NULL,
    secret_ref        TEXT NOT NULL,
    source_folder     TEXT NOT NULL DEFAULT 'INBOX',
    last_uid          INTEGER NOT NULL DEFAULT 0,
    uid_validity      INTEGER NOT NULL DEFAULT 0,
    enabled           INTEGER NOT NULL DEFAULT 1,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_accounts_enabled ON accounts (enabled);

-- rule_type: 既定 'jev_classification'。将来のホワイトリスト/ブラックリスト等の
-- 拡張用区分 (docs/adrs/0004-category-rule-extensibility.md)。
CREATE TABLE categories (
    id                        INTEGER PRIMARY KEY AUTOINCREMENT,
    name                      TEXT NOT NULL UNIQUE,
    rule_type                 TEXT NOT NULL DEFAULT 'jev_classification',
    jev_instructions          TEXT,
    target_folder             TEXT NOT NULL,
    threshold                 REAL NOT NULL DEFAULT 0.5,
    priority                  INTEGER NOT NULL DEFAULT 100,
    create_folder_if_missing  INTEGER NOT NULL DEFAULT 1,
    enabled                   INTEGER NOT NULL DEFAULT 1,
    created_at                TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at                TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_categories_enabled_priority ON categories (enabled, priority);

CREATE TABLE settings (
    key         TEXT PRIMARY KEY,
    value       TEXT NOT NULL,
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE classification_log (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id          INTEGER NOT NULL REFERENCES accounts(id),
    message_uid         INTEGER NOT NULL,
    message_id_header   TEXT,
    matched_categories  TEXT,
    resolved_category   TEXT,
    moved_to_folder     TEXT,
    jev_raw_response    TEXT,
    status              TEXT NOT NULL,
    error_message       TEXT,
    processed_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_classification_log_account_time
    ON classification_log (account_id, processed_at);
