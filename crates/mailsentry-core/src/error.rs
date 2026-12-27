use std::path::PathBuf;

/// `mailsentry-core` 全体で使うエラー型。
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("ホームディレクトリを特定できませんでした")]
    HomeDirNotFound,

    #[error("設定ディレクトリの作成に失敗しました: {path}")]
    ConfigDirCreate {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("ファイルのパーミッション設定に失敗しました: {path}")]
    SetPermissions {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("データベースエラー")]
    Db(#[from] rusqlite::Error),

    #[error("I/O エラー")]
    Io(#[from] std::io::Error),

    #[error("マイグレーションに失敗しました: {0}")]
    Migration(String),

    #[error("シークレットの暗号化に失敗しました")]
    Encrypt,

    #[error(
        "シークレットの復号に失敗しました(鍵ファイルの不一致、またはデータ破損の可能性があります)"
    )]
    Decrypt,

    #[error("鍵ファイルの形式が不正です: {path}")]
    InvalidKeyFile { path: PathBuf },

    #[error("IMAP エラー: {0}")]
    Imap(String),

    #[error("IMAP サーバーへのログインに失敗しました: {0}")]
    ImapLogin(String),

    #[error("TLS エラー: {0}")]
    Tls(String),

    #[error("フォルダ '{folder}' が見つかりません (自動作成は無効になっています)")]
    ImapFolderNotFound { folder: String },

    #[error("Jev API エラー: {0}")]
    Jev(String),

    #[error("Jev API の認証に失敗しました (API キーを確認してください)")]
    JevAuth,

    #[error("Jev API のレート制限に達しました")]
    JevRateLimited,

    #[error("アカウント '{0}' は既に存在します")]
    AccountExists(String),

    #[error("アカウント '{0}' のホスト・ユーザー名・フォルダは変更できません (処理状態が引き継げないため)。`account remove` で削除してから登録し直してください")]
    AccountMailboxChanged(String),

    #[error("パラメータ '{name}' を SSM Parameter Store から取得できませんでした: {reason}")]
    SsmParameter { name: String, reason: String },

    #[error("DynamoDB エラー: {0}")]
    DynamoDb(String),

    #[error("アカウント '{0}' の処理状態が初期化されていません。受信箱の全メールを処理対象にしないよう、処理を中止しました (`mailsentry-cli account mark-processed` で初期化してください)")]
    ProgressNotInitialized(String),

    #[error("アカウント '{account}' の UIDVALIDITY が変化したため ({old} -> {new})、処理済みの記録が使えません。受信箱の全メールを処理対象にしないよう、処理を中止しました (`mailsentry-cli account mark-processed` で初期化してください)")]
    UidValidityChanged { account: String, old: i64, new: i64 },

    #[error("プリセット '{0}' は存在しません (`category preset list` で一覧を確認できます)")]
    PresetNotFound(String),

    #[error("カテゴリ '{0}' は既に存在します (`--name` で別名を指定するか、既存のカテゴリを編集/削除してください)")]
    CategoryExists(String),

    #[error("既に別のプロセスが実行中です (ロックファイルを取得できませんでした)")]
    LockHeld,
}

pub type Result<T> = std::result::Result<T, CoreError>;
