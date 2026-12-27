//! DB の各テーブルに対応するドメインモデル。
//! カラム定義の根拠は `docs/specs/02-data-model.md` を参照。

#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    /// SQLite の行 ID。ID を持たない保存先では 0 (アカウントは名前で識別する)。
    pub id: i64,
    pub name: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_use_tls: bool,
    pub username: String,
    /// パスワードへの参照。[`crate::secret::SecretResolver`] で平文にする。
    pub secret_ref: String,
    pub source_folder: String,
    pub uid_validity: i64,
    pub enabled: bool,
}

/// アカウント新規登録時の入力。
#[derive(Debug, Clone)]
pub struct NewAccount {
    pub name: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_use_tls: bool,
    pub username: String,
    pub secret_ref: String,
    pub source_folder: String,
}

/// 登録済みアカウントの更新。どのメールボックスを指すか (ホスト・ユーザー名・
/// フォルダ) は、記録済みの処理状態の意味が変わってしまうため変更できない。
#[derive(Debug, Clone)]
pub struct AccountUpdate {
    pub imap_port: u16,
    pub imap_use_tls: bool,
    pub secret_ref: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Category {
    /// SQLite の行 ID。ID を持たない保存先では 0 (カテゴリは名前で識別する)。
    pub id: i64,
    pub name: String,
    pub rule_type: String,
    pub jev_instructions: Option<String>,
    pub target_folder: String,
    pub threshold: f64,
    pub priority: i64,
    pub create_folder_if_missing: bool,
    pub enabled: bool,
    /// 由来のプリセットの ID (自作したカテゴリは `None`)。
    pub preset_id: Option<String>,
}

/// カテゴリ新規登録時の入力。`rule_type` は常に `jev_classification` で
/// 作成される (将来の拡張は docs/adrs/0004-category-rule-extensibility.md 参照)。
#[derive(Debug, Clone)]
pub struct NewCategory {
    pub name: String,
    pub jev_instructions: Option<String>,
    pub target_folder: String,
    pub threshold: f64,
    pub priority: i64,
    pub create_folder_if_missing: bool,
}

/// `category edit` での部分更新。`None` のフィールドは変更しない。
#[derive(Debug, Clone, Default)]
pub struct CategoryUpdate {
    pub jev_instructions: Option<String>,
    pub target_folder: Option<String>,
    pub threshold: Option<f64>,
    pub priority: Option<i64>,
    pub create_folder_if_missing: Option<bool>,
}

/// 分類/移動に失敗し、次回以降の実行で再試行するメール。
#[derive(Debug, Clone, PartialEq)]
pub struct RetryEntry {
    pub message_uid: u32,
    /// これまでに失敗した回数。
    pub attempts: u32,
    /// 最初に失敗した時刻 (UNIX 時刻、秒)。
    pub first_failed_at: i64,
    pub last_error: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogEntry {
    pub account_name: String,
    pub message_uid: i64,
    pub message_id_header: Option<String>,
    pub matched_categories: Option<String>,
    pub resolved_category: Option<String>,
    pub moved_to_folder: Option<String>,
    pub status: String,
    pub error_message: Option<String>,
    pub processed_at: String,
}

#[derive(Debug, Clone)]
pub struct NewLogEntry {
    pub message_uid: i64,
    pub message_id_header: Option<String>,
    pub matched_categories: Option<String>,
    pub resolved_category: Option<String>,
    pub moved_to_folder: Option<String>,
    pub status: String,
    pub error_message: Option<String>,
}
