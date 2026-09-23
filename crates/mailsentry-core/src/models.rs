//! DB の各テーブルに対応するドメインモデル。
//! カラム定義の根拠は `docs/specs/02-data-model.md` を参照。

#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    pub id: i64,
    pub name: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_use_tls: bool,
    pub username: String,
    /// [`crate::secret::SecretBox`] で暗号化されたパスワード。
    pub secret_ref: String,
    pub source_folder: String,
    pub last_uid: i64,
    pub uid_validity: i64,
    /// `--limit` 指定時のバックワード走査 (新しい方から N 件ずつ遡る) で、
    /// 次回処理すべき範囲の上限。呼び出しのたびに縮んでいく。
    pub scan_ceiling_uid: i64,
    /// 現在進行中のバックワード走査を開始した時点での最上位 UID
    /// (走査完了まで不変)。どちらも 0 は「バックワード走査は行っていない、
    /// または前回で完了した」ことを意味する。詳細は `pipeline.rs` のコメント参照。
    pub scan_window_top_uid: i64,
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

#[derive(Debug, Clone, PartialEq)]
pub struct Category {
    pub id: i64,
    pub name: String,
    pub rule_type: String,
    pub jev_instructions: Option<String>,
    pub target_folder: String,
    pub threshold: f64,
    pub priority: i64,
    pub create_folder_if_missing: bool,
    pub enabled: bool,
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

#[derive(Debug, Clone, PartialEq)]
pub struct LogEntry {
    pub id: i64,
    pub account_id: i64,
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
    pub account_id: i64,
    pub message_uid: i64,
    pub message_id_header: Option<String>,
    pub matched_categories: Option<String>,
    pub resolved_category: Option<String>,
    pub moved_to_folder: Option<String>,
    pub status: String,
    pub error_message: Option<String>,
}
