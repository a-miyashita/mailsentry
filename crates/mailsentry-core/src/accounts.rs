//! `accounts` テーブルに対する CRUD (docs/specs/02-data-model.md #2)。

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::Result;
use crate::log;
use crate::models::{Account, AccountUpdate, NewAccount};

pub fn insert(conn: &Connection, new: &NewAccount) -> Result<i64> {
    conn.execute(
        "INSERT INTO accounts
            (name, imap_host, imap_port, imap_use_tls, username, secret_ref, source_folder)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            new.name,
            new.imap_host,
            new.imap_port,
            new.imap_use_tls,
            new.username,
            new.secret_ref,
            new.source_folder,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn list(conn: &Connection) -> Result<Vec<Account>> {
    let mut stmt = conn.prepare(&format!("{SELECT_COLUMNS} FROM accounts ORDER BY name"))?;
    let rows = stmt.query_map([], row_to_account)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 有効なアカウントのみを名前順で返す (振り分けプログラムでの利用を想定)。
pub fn list_enabled(conn: &Connection) -> Result<Vec<Account>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT_COLUMNS} FROM accounts WHERE enabled = 1 ORDER BY name"
    ))?;
    let rows = stmt.query_map([], row_to_account)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn find_by_name(conn: &Connection, name: &str) -> Result<Option<Account>> {
    Ok(conn
        .query_row(
            &format!("{SELECT_COLUMNS} FROM accounts WHERE name = ?1"),
            params![name],
            row_to_account,
        )
        .optional()?)
}

pub fn set_enabled(conn: &Connection, name: &str, enabled: bool) -> Result<()> {
    conn.execute(
        "UPDATE accounts
         SET enabled = ?1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE name = ?2",
        params![enabled, name],
    )?;
    Ok(())
}

/// 該当する名前のアカウントが無ければ 0 を返す。
pub fn update(conn: &Connection, name: &str, patch: &AccountUpdate) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE accounts
         SET imap_port = ?1, imap_use_tls = ?2, secret_ref = ?3,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE name = ?4",
        params![patch.imap_port, patch.imap_use_tls, patch.secret_ref, name],
    )?)
}

/// 現在の UIDVALIDITY を記録する。変化したときは処理済み区間も同時に
/// 置き換えること (UID の番号体系が変わるため、以前の区間は意味を失う)。
pub fn update_uid_validity(conn: &Connection, account_id: i64, uid_validity: i64) -> Result<()> {
    conn.execute(
        "UPDATE accounts
         SET uid_validity = ?1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?2",
        params![uid_validity, account_id],
    )?;
    Ok(())
}

/// アカウントを、処理状態・分類ログとともに削除する。削除したログの件数を返す
/// (該当するアカウントが無ければ `None`)。処理済み区間と再試行待ちは、外部キーの
/// `ON DELETE CASCADE` で連動して消える。
pub fn delete_by_name(conn: &Connection, name: &str) -> Result<Option<usize>> {
    let tx = conn.unchecked_transaction()?;
    let Some(account) = find_by_name(&tx, name)? else {
        return Ok(None);
    };
    let deleted_logs = log::delete_all(&tx, account.id)?;
    tx.execute("DELETE FROM accounts WHERE id = ?1", params![account.id])?;
    tx.commit()?;
    Ok(Some(deleted_logs))
}

const SELECT_COLUMNS: &str = "SELECT id, name, imap_host, imap_port, imap_use_tls, username, \
     secret_ref, source_folder, uid_validity, enabled";

fn row_to_account(row: &Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: row.get(0)?,
        name: row.get(1)?,
        imap_host: row.get(2)?,
        imap_port: row.get::<_, i64>(3)? as u16,
        imap_use_tls: row.get(4)?,
        username: row.get(5)?,
        secret_ref: row.get(6)?,
        source_folder: row.get(7)?,
        uid_validity: row.get(8)?,
        enabled: row.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NewLogEntry;
    use crate::processed::{self, ProcessedRanges};
    use crate::{db, retries};

    fn sample() -> NewAccount {
        NewAccount {
            name: "personal".into(),
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            imap_use_tls: true,
            username: "user@example.com".into(),
            secret_ref: "encrypted-blob".into(),
            source_folder: "INBOX".into(),
        }
    }

    #[test]
    fn insert_and_list_roundtrip() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample()).unwrap();

        let accounts = list(&conn).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].name, "personal");
        assert_eq!(accounts[0].imap_port, 993);
        assert!(accounts[0].enabled);
    }

    #[test]
    fn find_by_name_returns_none_when_missing() {
        let conn = db::open_in_memory().unwrap();
        assert!(find_by_name(&conn, "nope").unwrap().is_none());
    }

    #[test]
    fn set_enabled_updates_flag_and_list_enabled_filters() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample()).unwrap();
        insert(
            &conn,
            &NewAccount {
                name: "work".into(),
                ..sample()
            },
        )
        .unwrap();

        set_enabled(&conn, "personal", false).unwrap();

        let personal = find_by_name(&conn, "personal").unwrap().unwrap();
        assert!(!personal.enabled);

        let enabled = list_enabled(&conn).unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "work");
    }

    #[test]
    fn update_uid_validity_persists() {
        let conn = db::open_in_memory().unwrap();
        let id = insert(&conn, &sample()).unwrap();

        update_uid_validity(&conn, id, 7).unwrap();

        let account = find_by_name(&conn, "personal").unwrap().unwrap();
        assert_eq!(account.uid_validity, 7);
    }

    #[test]
    fn duplicate_name_is_rejected() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample()).unwrap();
        let err = insert(&conn, &sample()).unwrap_err();
        assert!(matches!(err, crate::error::CoreError::Db(_)));
    }

    #[test]
    fn delete_by_name_removes_row() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample()).unwrap();

        assert_eq!(delete_by_name(&conn, "personal").unwrap(), Some(0));
        assert!(find_by_name(&conn, "personal").unwrap().is_none());
        assert_eq!(delete_by_name(&conn, "personal").unwrap(), None);
    }

    #[test]
    fn delete_by_name_removes_logs_and_state_of_that_account_only() {
        let conn = db::open_in_memory().unwrap();
        let personal = insert(&conn, &sample()).unwrap();
        let work = insert(
            &conn,
            &NewAccount {
                name: "work".into(),
                ..sample()
            },
        )
        .unwrap();
        let mut ranges = ProcessedRanges::default();
        ranges.insert(1, 10);
        for id in [personal, work] {
            for message_uid in [1, 2] {
                log::insert(
                    &conn,
                    id,
                    &NewLogEntry {
                        message_uid,
                        message_id_header: None,
                        matched_categories: None,
                        resolved_category: None,
                        moved_to_folder: None,
                        status: "skipped".into(),
                        error_message: None,
                    },
                )
                .unwrap();
            }
            processed::save(&conn, id, &ranges).unwrap();
            retries::record_failure(&conn, id, 3, "e", 0).unwrap();
        }

        assert_eq!(delete_by_name(&conn, "personal").unwrap(), Some(2));

        assert!(find_by_name(&conn, "personal").unwrap().is_none());
        let logs = log::list_recent(&conn, None, 10).unwrap();
        assert_eq!(logs.len(), 2);
        assert!(logs.iter().all(|l| l.account_name == "work"));
        assert_eq!(
            processed::load(&conn, personal).unwrap(),
            ProcessedRanges::default()
        );
        assert_eq!(processed::load(&conn, work).unwrap(), ranges);
        assert!(retries::list(&conn, personal).unwrap().is_empty());
        assert_eq!(retries::list(&conn, work).unwrap().len(), 1);
    }
}
