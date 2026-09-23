//! `accounts` テーブルに対する CRUD (docs/specs/02-data-model.md #2)。

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::Result;
use crate::models::{Account, NewAccount};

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

/// 振り分け実行後に処理済み UID の水位を更新する
/// (UIDVALIDITY が変化した場合は呼び出し側で `last_uid` を 0 にリセットして渡すこと)。
/// これは「連続した昇順の走査で追いついた (または `--limit` によるバックワード
/// 走査が完了した)」ことを意味するため、走査状態 (`scan_ceiling_uid` /
/// `scan_window_top_uid`) も同時にクリアする (docs: `pipeline.rs` のコメント参照)。
pub fn update_last_uid(
    conn: &Connection,
    account_id: i64,
    last_uid: i64,
    uid_validity: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE accounts
         SET last_uid = ?1, uid_validity = ?2, scan_ceiling_uid = 0, scan_window_top_uid = 0,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?3",
        params![last_uid, uid_validity, account_id],
    )?;
    Ok(())
}

/// `--limit` によるバックワード走査がまだ完了していない場合に、その進捗
/// (次回処理すべき範囲の上限 `scan_ceiling_uid`、および走査開始時点での
/// 最上位 UID `scan_window_top_uid`) を更新する (`last_uid` はまだ動かさない)。
pub fn update_scan_ceiling(
    conn: &Connection,
    account_id: i64,
    scan_ceiling_uid: i64,
    scan_window_top_uid: i64,
    uid_validity: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE accounts
         SET scan_ceiling_uid = ?1, scan_window_top_uid = ?2, uid_validity = ?3,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?4",
        params![
            scan_ceiling_uid,
            scan_window_top_uid,
            uid_validity,
            account_id
        ],
    )?;
    Ok(())
}

pub fn delete_by_name(conn: &Connection, name: &str) -> Result<usize> {
    Ok(conn.execute("DELETE FROM accounts WHERE name = ?1", params![name])?)
}

const SELECT_COLUMNS: &str = "SELECT id, name, imap_host, imap_port, imap_use_tls, username, \
     secret_ref, source_folder, last_uid, uid_validity, scan_ceiling_uid, scan_window_top_uid, \
     enabled";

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
        last_uid: row.get(8)?,
        uid_validity: row.get(9)?,
        scan_ceiling_uid: row.get(10)?,
        scan_window_top_uid: row.get(11)?,
        enabled: row.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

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
    fn update_last_uid_persists() {
        let conn = db::open_in_memory().unwrap();
        let id = insert(&conn, &sample()).unwrap();

        update_last_uid(&conn, id, 42, 7).unwrap();

        let account = find_by_name(&conn, "personal").unwrap().unwrap();
        assert_eq!(account.last_uid, 42);
        assert_eq!(account.uid_validity, 7);
    }

    #[test]
    fn update_last_uid_clears_scan_ceiling() {
        let conn = db::open_in_memory().unwrap();
        let id = insert(&conn, &sample()).unwrap();

        update_scan_ceiling(&conn, id, 100, 150, 7).unwrap();
        let account = find_by_name(&conn, "personal").unwrap().unwrap();
        assert_eq!(account.scan_ceiling_uid, 100);
        assert_eq!(account.scan_window_top_uid, 150);

        // last_uid の更新 (=昇順走査で追いついた、またはバックワード走査完了) は
        // 走査状態を両方ともクリアする。
        update_last_uid(&conn, id, 200, 7).unwrap();
        let account = find_by_name(&conn, "personal").unwrap().unwrap();
        assert_eq!(account.last_uid, 200);
        assert_eq!(account.scan_ceiling_uid, 0);
        assert_eq!(account.scan_window_top_uid, 0);
    }

    #[test]
    fn update_scan_ceiling_does_not_touch_last_uid() {
        let conn = db::open_in_memory().unwrap();
        let id = insert(&conn, &sample()).unwrap();
        update_last_uid(&conn, id, 10, 7).unwrap();

        update_scan_ceiling(&conn, id, 500, 900, 7).unwrap();

        let account = find_by_name(&conn, "personal").unwrap().unwrap();
        assert_eq!(account.last_uid, 10);
        assert_eq!(account.scan_ceiling_uid, 500);
        assert_eq!(account.scan_window_top_uid, 900);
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

        assert_eq!(delete_by_name(&conn, "personal").unwrap(), 1);
        assert!(find_by_name(&conn, "personal").unwrap().is_none());
        assert_eq!(delete_by_name(&conn, "personal").unwrap(), 0);
    }
}
