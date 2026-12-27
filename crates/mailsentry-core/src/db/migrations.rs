use rusqlite::Connection;

use crate::error::{CoreError, Result};

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

/// 適用順に並んだマイグレーション一覧。新しいマイグレーションは末尾に追加すること。
/// 一度リリースしたマイグレーションの `sql` は変更しない
/// (変更が必要な場合は新しいバージョンとして追加する)。
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "init",
        sql: include_str!("migrations/0001_init.sql"),
    },
    Migration {
        version: 2,
        name: "message_retries",
        sql: include_str!("migrations/0002_message_retries.sql"),
    },
];

/// 未適用のマイグレーションを順番に適用する。既に適用済みのものはスキップする。
pub fn apply_all(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version     INTEGER PRIMARY KEY,
            applied_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
        );",
    )?;

    for migration in MIGRATIONS {
        let already_applied: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [migration.version],
            |row| row.get(0),
        )?;
        if already_applied {
            continue;
        }

        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(migration.sql).map_err(|source| {
            CoreError::Migration(format!(
                "migration {} ({}) failed: {source}",
                migration.version, migration.name
            ))
        })?;
        tx.execute(
            "INSERT INTO schema_migrations (version) VALUES (?1)",
            [migration.version],
        )?;
        tx.commit()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_all_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        apply_all(&conn).unwrap();
        // 2回目も安全に呼べる (既に適用済みのマイグレーションはスキップされる)。
        apply_all(&conn).unwrap();

        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(applied, MIGRATIONS.len() as i64);
    }

    #[test]
    fn creates_expected_tables() {
        let conn = Connection::open_in_memory().unwrap();
        apply_all(&conn).unwrap();

        for table in [
            "accounts",
            "categories",
            "settings",
            "classification_log",
            "message_retries",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "table {table} should exist");
        }
    }
}
