//! `classification_log` テーブルに対する記録・参照 (docs/specs/02-data-model.md #5)。

use rusqlite::{params, Connection, Row};

use crate::error::Result;
use crate::models::{LogEntry, NewLogEntry};

pub fn insert(conn: &Connection, account_id: i64, entry: &NewLogEntry) -> Result<i64> {
    conn.execute(
        "INSERT INTO classification_log
            (account_id, message_uid, message_id_header, matched_categories,
             resolved_category, moved_to_folder, status, error_message)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            account_id,
            entry.message_uid,
            entry.message_id_header,
            entry.matched_categories,
            entry.resolved_category,
            entry.moved_to_folder,
            entry.status,
            entry.error_message,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 直近のログを新しい順に返す。`account_id` を指定するとそのアカウントのみに絞る。
pub fn list_recent(
    conn: &Connection,
    account_id: Option<i64>,
    limit: i64,
) -> Result<Vec<LogEntry>> {
    const SELECT: &str = "SELECT a.name, l.message_uid, l.message_id_header, \
         l.matched_categories, l.resolved_category, l.moved_to_folder, l.status, \
         l.error_message, l.processed_at \
         FROM classification_log l JOIN accounts a ON a.id = l.account_id";

    let rows = match account_id {
        Some(id) => {
            let mut stmt = conn.prepare(&format!(
                "{SELECT} WHERE l.account_id = ?1 \
                 ORDER BY l.processed_at DESC, l.id DESC LIMIT ?2"
            ))?;
            let mapped = stmt
                .query_map(params![id, limit], row_to_log_entry)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            mapped
        }
        None => {
            let mut stmt = conn.prepare(&format!(
                "{SELECT} ORDER BY l.processed_at DESC, l.id DESC LIMIT ?1"
            ))?;
            let mapped = stmt
                .query_map(params![limit], row_to_log_entry)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            mapped
        }
    };
    Ok(rows)
}

/// アカウントのログをすべて削除し、削除した件数を返す。
pub fn delete_all(conn: &Connection, account_id: i64) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM classification_log WHERE account_id = ?1",
        params![account_id],
    )?)
}

fn row_to_log_entry(row: &Row) -> rusqlite::Result<LogEntry> {
    Ok(LogEntry {
        account_name: row.get(0)?,
        message_uid: row.get(1)?,
        message_id_header: row.get(2)?,
        matched_categories: row.get(3)?,
        resolved_category: row.get(4)?,
        moved_to_folder: row.get(5)?,
        status: row.get(6)?,
        error_message: row.get(7)?,
        processed_at: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts;
    use crate::db;
    use crate::models::NewAccount;

    fn seed_account(conn: &Connection, name: &str) -> i64 {
        accounts::insert(
            conn,
            &NewAccount {
                name: name.to_string(),
                imap_host: "imap.example.com".into(),
                imap_port: 993,
                imap_use_tls: true,
                username: "user@example.com".into(),
                secret_ref: "blob".into(),
                source_folder: "INBOX".into(),
            },
        )
        .unwrap()
    }

    fn sample_entry(uid: i64) -> NewLogEntry {
        NewLogEntry {
            message_uid: uid,
            message_id_header: Some(format!("<{uid}@example.com>")),
            matched_categories: Some(r#"[{"category":"spam","probability":0.9}]"#.to_string()),
            resolved_category: Some("spam".to_string()),
            moved_to_folder: Some("Junk".to_string()),
            status: "moved".to_string(),
            error_message: None,
        }
    }

    #[test]
    fn insert_and_list_recent_orders_newest_first() {
        let conn = db::open_in_memory().unwrap();
        let account_id = seed_account(&conn, "personal");

        insert(&conn, account_id, &sample_entry(1)).unwrap();
        insert(&conn, account_id, &sample_entry(2)).unwrap();

        let entries = list_recent(&conn, None, 10).unwrap();
        assert_eq!(entries.len(), 2);
        // id 降順 (= 新しいものが先) になっていること。
        assert_eq!(entries[0].message_uid, 2);
        assert_eq!(entries[1].message_uid, 1);
    }

    #[test]
    fn list_recent_filters_by_account_id() {
        let conn = db::open_in_memory().unwrap();
        let a = seed_account(&conn, "a");
        let b = seed_account(&conn, "b");
        insert(&conn, a, &sample_entry(1)).unwrap();
        insert(&conn, b, &sample_entry(2)).unwrap();

        let entries = list_recent(&conn, Some(a), 10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].account_name, "a");
    }

    #[test]
    fn list_recent_respects_limit() {
        let conn = db::open_in_memory().unwrap();
        let account_id = seed_account(&conn, "personal");
        for uid in 1..=5 {
            insert(&conn, account_id, &sample_entry(uid)).unwrap();
        }

        let entries = list_recent(&conn, None, 2).unwrap();
        assert_eq!(entries.len(), 2);
    }
}
