//! 設定・処理状態・ログの保存先の抽象化 (docs/adrs/0005-store-abstraction.md)。
//!
//! ローカル実行では [`SqliteStore`] を使う。Lambda 用の DynamoDB 実装は、
//! この trait を実装する形で別途追加する。

use std::path::Path;

use rusqlite::Connection;

use crate::error::Result;
use crate::models::{
    Account, Category, CategoryUpdate, LogEntry, NewAccount, NewCategory, NewLogEntry, RetryEntry,
};
use crate::{accounts, categories, db, log, retries, settings};

/// 保存先が備えるべき操作。
///
/// アカウントに属するデータは、ID ではなく [`Account`] を受け取る。保存先に
/// よってキーにする項目 (SQLite は ID、DynamoDB は名前) が異なるため。
pub trait Store {
    fn insert_account(&self, new: &NewAccount) -> Result<i64>;
    fn list_accounts(&self) -> Result<Vec<Account>>;
    /// 有効なアカウントを名前順で返す。
    fn list_enabled_accounts(&self) -> Result<Vec<Account>>;
    fn find_account(&self, name: &str) -> Result<Option<Account>>;
    /// 削除した件数を返す (該当が無ければ 0)。
    fn delete_account(&self, name: &str) -> Result<usize>;
    /// 処理済み UID の水位を保存する。
    fn save_progress(&self, account: &Account, last_uid: i64, uid_validity: i64) -> Result<()>;

    fn insert_category(&self, new: &NewCategory) -> Result<i64>;
    fn list_categories(&self) -> Result<Vec<Category>>;
    /// 有効なカテゴリを優先順位 (昇順) で返す。
    fn list_enabled_categories(&self) -> Result<Vec<Category>>;
    /// 更新した件数を返す (該当が無ければ 0)。
    fn update_category(&self, name: &str, patch: &CategoryUpdate) -> Result<usize>;
    fn set_category_enabled(&self, name: &str, enabled: bool) -> Result<()>;
    /// 削除した件数を返す (該当が無ければ 0)。
    fn delete_category(&self, name: &str) -> Result<usize>;

    fn get_setting(&self, key: &str) -> Result<Option<String>>;
    /// 既存の値があれば上書きする。
    fn set_setting(&self, key: &str, value: &str) -> Result<()>;

    fn insert_log(&self, account: &Account, entry: &NewLogEntry) -> Result<()>;
    /// 直近のログを新しい順に返す。`account` を指定するとそのアカウントに絞る。
    fn list_recent_logs(&self, account: Option<&Account>, limit: i64) -> Result<Vec<LogEntry>>;

    /// 再試行待ちのメールを UID 昇順で返す。
    fn list_retries(&self, account: &Account) -> Result<Vec<RetryEntry>>;
    /// 失敗を1回分記録し、記録後の状態を返す。
    fn record_retry(
        &self,
        account: &Account,
        message_uid: u32,
        error: &str,
        now: i64,
    ) -> Result<RetryEntry>;
    fn delete_retry(&self, account: &Account, message_uid: u32) -> Result<()>;
    fn delete_all_retries(&self, account: &Account) -> Result<()>;
}

/// ローカルの SQLite ファイルに保存する実装 (docs/adrs/0001-storage-engine.md)。
pub struct SqliteStore {
    conn: Connection,
}

impl SqliteStore {
    /// DB を開く。ファイルが無ければ作成し、マイグレーションを適用する。
    pub fn open(db_path: &Path) -> Result<Self> {
        Ok(Self {
            conn: db::open(db_path)?,
        })
    }

    /// テスト用にオンメモリ DB を開く。
    pub fn open_in_memory() -> Result<Self> {
        Ok(Self {
            conn: db::open_in_memory()?,
        })
    }
}

impl Store for SqliteStore {
    fn insert_account(&self, new: &NewAccount) -> Result<i64> {
        accounts::insert(&self.conn, new)
    }

    fn list_accounts(&self) -> Result<Vec<Account>> {
        accounts::list(&self.conn)
    }

    fn list_enabled_accounts(&self) -> Result<Vec<Account>> {
        accounts::list_enabled(&self.conn)
    }

    fn find_account(&self, name: &str) -> Result<Option<Account>> {
        accounts::find_by_name(&self.conn, name)
    }

    fn delete_account(&self, name: &str) -> Result<usize> {
        accounts::delete_by_name(&self.conn, name)
    }

    fn save_progress(&self, account: &Account, last_uid: i64, uid_validity: i64) -> Result<()> {
        accounts::update_last_uid(&self.conn, account.id, last_uid, uid_validity)
    }

    fn insert_category(&self, new: &NewCategory) -> Result<i64> {
        categories::insert(&self.conn, new)
    }

    fn list_categories(&self) -> Result<Vec<Category>> {
        categories::list(&self.conn)
    }

    fn list_enabled_categories(&self) -> Result<Vec<Category>> {
        categories::list_enabled_by_priority(&self.conn)
    }

    fn update_category(&self, name: &str, patch: &CategoryUpdate) -> Result<usize> {
        categories::update(&self.conn, name, patch)
    }

    fn set_category_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        categories::set_enabled(&self.conn, name, enabled)
    }

    fn delete_category(&self, name: &str) -> Result<usize> {
        categories::delete_by_name(&self.conn, name)
    }

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        settings::get(&self.conn, key)
    }

    fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        settings::set(&self.conn, key, value)
    }

    fn insert_log(&self, account: &Account, entry: &NewLogEntry) -> Result<()> {
        log::insert(&self.conn, account.id, entry)?;
        Ok(())
    }

    fn list_recent_logs(&self, account: Option<&Account>, limit: i64) -> Result<Vec<LogEntry>> {
        log::list_recent(&self.conn, account.map(|a| a.id), limit)
    }

    fn list_retries(&self, account: &Account) -> Result<Vec<RetryEntry>> {
        retries::list(&self.conn, account.id)
    }

    fn record_retry(
        &self,
        account: &Account,
        message_uid: u32,
        error: &str,
        now: i64,
    ) -> Result<RetryEntry> {
        retries::record_failure(&self.conn, account.id, message_uid, error, now)
    }

    fn delete_retry(&self, account: &Account, message_uid: u32) -> Result<()> {
        retries::delete(&self.conn, account.id, message_uid)
    }

    fn delete_all_retries(&self, account: &Account) -> Result<()> {
        retries::delete_all(&self.conn, account.id)
    }
}
