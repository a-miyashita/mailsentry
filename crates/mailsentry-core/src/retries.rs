//! `message_retries` テーブルに対する CRUD (docs/specs/02-data-model.md #6)。

use rusqlite::{params, Connection, Row};

use crate::error::Result;
use crate::models::RetryEntry;

/// 再試行待ちのメールを UID 昇順で返す。
pub fn list(conn: &Connection, account_id: i64) -> Result<Vec<RetryEntry>> {
    let mut stmt = conn.prepare(
        "SELECT message_uid, attempts, first_failed_at, last_error
         FROM message_retries WHERE account_id = ?1 ORDER BY message_uid",
    )?;
    let rows = stmt.query_map(params![account_id], row_to_entry)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 失敗を1回分記録し、記録後の状態を返す。2回目以降は回数とエラー内容だけを
/// 更新し、最初に失敗した時刻は保持する。
pub fn record_failure(
    conn: &Connection,
    account_id: i64,
    message_uid: u32,
    error: &str,
    now: i64,
) -> Result<RetryEntry> {
    Ok(conn.query_row(
        "INSERT INTO message_retries
            (account_id, message_uid, attempts, first_failed_at, last_error)
         VALUES (?1, ?2, 1, ?3, ?4)
         ON CONFLICT(account_id, message_uid) DO UPDATE SET
            attempts = attempts + 1,
            last_error = excluded.last_error
         RETURNING message_uid, attempts, first_failed_at, last_error",
        params![account_id, message_uid, now, error],
        row_to_entry,
    )?)
}

pub fn delete(conn: &Connection, account_id: i64, message_uid: u32) -> Result<()> {
    conn.execute(
        "DELETE FROM message_retries WHERE account_id = ?1 AND message_uid = ?2",
        params![account_id, message_uid],
    )?;
    Ok(())
}

/// UIDVALIDITY が変化して UID が無意味になったときに、まとめて破棄する。
pub fn delete_all(conn: &Connection, account_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM message_retries WHERE account_id = ?1",
        params![account_id],
    )?;
    Ok(())
}

fn row_to_entry(row: &Row) -> rusqlite::Result<RetryEntry> {
    Ok(RetryEntry {
        message_uid: row.get(0)?,
        attempts: row.get(1)?,
        first_failed_at: row.get(2)?,
        last_error: row.get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NewAccount;
    use crate::{accounts, db};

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

    #[test]
    fn record_failure_counts_up_and_keeps_first_failure_time() {
        let conn = db::open_in_memory().unwrap();
        let id = seed_account(&conn, "a");

        assert_eq!(
            record_failure(&conn, id, 7, "one", 100).unwrap().attempts,
            1
        );
        let second = record_failure(&conn, id, 7, "two", 200).unwrap();
        assert_eq!(second.attempts, 2);
        assert_eq!(second.first_failed_at, 100);
        assert_eq!(second.last_error, "two");
        assert_eq!(list(&conn, id).unwrap(), vec![second]);
    }

    #[test]
    fn delete_and_delete_all_are_scoped_to_account() {
        let conn = db::open_in_memory().unwrap();
        let a = seed_account(&conn, "a");
        let b = seed_account(&conn, "b");
        for uid in [1, 2, 3] {
            record_failure(&conn, a, uid, "e", 0).unwrap();
        }
        record_failure(&conn, b, 1, "e", 0).unwrap();

        delete(&conn, a, 2).unwrap();
        let uids: Vec<u32> = list(&conn, a)
            .unwrap()
            .iter()
            .map(|r| r.message_uid)
            .collect();
        assert_eq!(uids, vec![1, 3]);

        delete_all(&conn, a).unwrap();
        assert!(list(&conn, a).unwrap().is_empty());
        assert_eq!(list(&conn, b).unwrap().len(), 1);
    }
}
