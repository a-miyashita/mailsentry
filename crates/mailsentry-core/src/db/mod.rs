mod migrations;

use std::path::Path;

use rusqlite::Connection;

use crate::error::Result;
use crate::paths;

/// マイグレーション済みの DB 接続を開く。ファイルが存在しなければ作成し、
/// パーミッションを `0600` (Linux) に設定する (docs/adrs/0003-secret-storage.md)。
pub fn open(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open(db_path)?;
    init_schema(&conn)?;
    paths::set_file_private(db_path)?;
    Ok(conn)
}

/// テスト用にオンメモリ DB を開く。
pub fn open_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    init_schema(&conn)?;
    Ok(conn)
}

/// スキーマの初期化・マイグレーション適用を行う。
pub fn init_schema(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", true)?;
    migrations::apply_all(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_creates_file_and_applies_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("mailsentry.db");

        let conn = open(&db_path).unwrap();
        assert!(db_path.exists());

        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='accounts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(exists);
    }

    #[test]
    fn open_twice_on_same_file_is_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("mailsentry.db");

        open(&db_path).unwrap();
        open(&db_path).unwrap();
    }
}
