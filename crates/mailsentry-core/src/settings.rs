//! `settings` テーブル (Key-Value) に対する CRUD (docs/specs/02-data-model.md #4)。
//!
//! `jev_api_key_ref` など機微情報を格納するキーの値は、呼び出し側が
//! [`crate::secret::SecretBox`] で暗号化してから渡すこと (このモジュール自体は
//! 暗号化を行わない)。

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;

/// Jev API キーへの参照を保存するキー。
pub const JEV_API_KEY_SETTING: &str = "jev_api_key_ref";

pub fn get(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

/// 既存の値があれば上書きする (upsert)。
pub fn set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        params![key, value],
    )?;
    Ok(())
}

pub fn delete(conn: &Connection, key: &str) -> Result<usize> {
    Ok(conn.execute("DELETE FROM settings WHERE key = ?1", params![key])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn get_returns_none_when_missing() {
        let conn = db::open_in_memory().unwrap();
        assert!(get(&conn, "jev_api_key_ref").unwrap().is_none());
    }

    #[test]
    fn set_then_get_roundtrip() {
        let conn = db::open_in_memory().unwrap();
        set(&conn, "jev_api_key_ref", "encrypted-value").unwrap();
        assert_eq!(
            get(&conn, "jev_api_key_ref").unwrap(),
            Some("encrypted-value".to_string())
        );
    }

    #[test]
    fn set_overwrites_existing_value() {
        let conn = db::open_in_memory().unwrap();
        set(&conn, "poll_interval_minutes", "15").unwrap();
        set(&conn, "poll_interval_minutes", "30").unwrap();
        assert_eq!(
            get(&conn, "poll_interval_minutes").unwrap(),
            Some("30".to_string())
        );
    }

    #[test]
    fn delete_removes_key() {
        let conn = db::open_in_memory().unwrap();
        set(&conn, "log_level", "info").unwrap();
        assert_eq!(delete(&conn, "log_level").unwrap(), 1);
        assert!(get(&conn, "log_level").unwrap().is_none());
    }
}
