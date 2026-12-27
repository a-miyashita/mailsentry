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
        name: "scan_ceiling",
        sql: include_str!("migrations/0002_scan_ceiling.sql"),
    },
    Migration {
        version: 3,
        name: "processed_ranges",
        sql: include_str!("migrations/0003_processed_ranges.sql"),
    },
    Migration {
        version: 4,
        name: "category_presets",
        sql: include_str!("migrations/0004_category_presets.sql"),
    },
    Migration {
        version: 5,
        name: "message_retries",
        sql: include_str!("migrations/0005_message_retries.sql"),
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
            "processed_ranges",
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

    /// バージョン 4 まで適用済みの既存 DB にも、`message_retries` が追加されること。
    #[test]
    fn upgrades_database_already_at_version_4() {
        let conn = Connection::open_in_memory().unwrap();
        apply_all(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE message_retries; DELETE FROM schema_migrations WHERE version = 5;",
        )
        .unwrap();

        apply_all(&conn).unwrap();
        conn.query_row("SELECT COUNT(*) FROM message_retries", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    }

    /// 旧スキーマ (last_uid / scan_*) の DB を新スキーマへ移行しても、処理済みの
    /// 範囲が失われず (=再判定されず)、旧カラムが取り除かれること。
    #[test]
    fn migration_3_carries_over_last_uid_and_in_progress_sweep() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            );",
        )
        .unwrap();
        for m in &MIGRATIONS[..2] {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version) VALUES (?1)",
                [m.version],
            )
            .unwrap();
        }
        let add = |name: &str, last_uid: i64, ceiling: i64, top: i64| {
            conn.execute(
                "INSERT INTO accounts (name, imap_host, username, secret_ref, last_uid,
                    scan_ceiling_uid, scan_window_top_uid)
                 VALUES (?1, 'h', 'u', 's', ?2, ?3, ?4)",
                rusqlite::params![name, last_uid, ceiling, top],
            )
            .unwrap();
        };
        add("plain", 100, 0, 0); // 昇順走査のみ: 1..=100 が処理済み
        add("fresh", 0, 0, 0); // 何も処理していない
        add("sweeping", 10, 39, 50); // 10 までと、遡り途中の 40..=50 が処理済み

        apply_all(&conn).unwrap();

        let ranges_of = |name: &str| -> Vec<(i64, i64)> {
            let mut stmt = conn
                .prepare(
                    "SELECT lo, hi FROM processed_ranges
                     WHERE account_id = (SELECT id FROM accounts WHERE name = ?1) ORDER BY lo",
                )
                .unwrap();
            stmt.query_map([name], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(|row| row.unwrap())
                .collect()
        };
        assert_eq!(ranges_of("plain"), vec![(1, 100)]);
        assert!(ranges_of("fresh").is_empty());
        assert_eq!(ranges_of("sweeping"), vec![(1, 10), (40, 50)]);

        for dropped in ["last_uid", "scan_ceiling_uid", "scan_window_top_uid"] {
            let has: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('accounts') WHERE name = ?1)",
                    [dropped],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!has, "{dropped} は取り除かれている");
        }
    }
}
