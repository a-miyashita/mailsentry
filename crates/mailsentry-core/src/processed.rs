//! 処理済み UID の区間集合 (`processed_ranges` テーブル)。
//!
//! 「新しい方から N 件ずつ処理する」(`--limit`) と「未処理を昇順に全件処理する」
//! を、途中で新着メールが届いても、どの順序で混ぜて実行しても、
//! **もれなく・だぶりなく** 処理するための状態。アカウントごとに、
//! 処理済みの UID を互いに重ならない・隣接しない区間 `[lo, hi]` (両端含む) の
//! 集合として持つ。
//!
//! UID は同一 UIDVALIDITY の間は再利用されず、新着は必ず既存の最大 UID より
//! 大きくなる。そのため「存在しない UID」は処理済みと同じ扱いで区間に
//! 含めてしまってよく (`pipeline.rs` 参照)、通常は区間の数は少ないまま保たれる。

use rusqlite::{params, Connection};

use crate::error::Result;

/// 互いに重ならず隣接もしない、昇順の区間 `(lo, hi)` の集合。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProcessedRanges {
    ranges: Vec<(u32, u32)>,
}

impl ProcessedRanges {
    pub fn contains(&self, uid: u32) -> bool {
        self.ranges.iter().any(|&(lo, hi)| lo <= uid && uid <= hi)
    }

    /// UID 1 から途切れなく処理済みの範囲の末尾 (何も処理していなければ 0)。
    /// これより大きい UID だけを IMAP サーバーに問い合わせればよい。
    pub fn floor(&self) -> u32 {
        match self.ranges.first() {
            Some(&(lo, hi)) if lo <= 1 => hi,
            _ => 0,
        }
    }

    /// 区間 `[lo, hi]` を処理済みとして追加する。重なる/隣接する既存の区間とは
    /// 1つにまとめる。`lo > hi` は何もしない。
    pub fn insert(&mut self, lo: u32, hi: u32) {
        if lo > hi {
            return;
        }
        self.ranges.push((lo, hi));
        self.ranges.sort_unstable();

        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(self.ranges.len());
        for &(lo, hi) in &self.ranges {
            match merged.last_mut() {
                Some(last) if u64::from(lo) <= u64::from(last.1) + 1 => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        self.ranges = merged;
    }

    pub fn as_slice(&self) -> &[(u32, u32)] {
        &self.ranges
    }
}

pub fn load(conn: &Connection, account_id: i64) -> Result<ProcessedRanges> {
    let mut stmt =
        conn.prepare("SELECT lo, hi FROM processed_ranges WHERE account_id = ?1 ORDER BY lo")?;
    let rows = stmt.query_map(params![account_id], |row| {
        Ok((row.get::<_, i64>(0)? as u32, row.get::<_, i64>(1)? as u32))
    })?;
    let mut ranges = ProcessedRanges::default();
    for row in rows {
        let (lo, hi) = row?;
        ranges.insert(lo, hi);
    }
    Ok(ranges)
}

/// アカウントの処理済み区間を `ranges` の内容で置き換える (トランザクション内)。
pub fn save(conn: &Connection, account_id: i64, ranges: &ProcessedRanges) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM processed_ranges WHERE account_id = ?1",
        params![account_id],
    )?;
    for &(lo, hi) in ranges.as_slice() {
        tx.execute(
            "INSERT INTO processed_ranges (account_id, lo, hi) VALUES (?1, ?2, ?3)",
            params![account_id, lo, hi],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn clear(conn: &Connection, account_id: i64) -> Result<()> {
    save(conn, account_id, &ProcessedRanges::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts;
    use crate::db;
    use crate::models::NewAccount;

    #[test]
    fn insert_merges_overlapping_and_adjacent_ranges() {
        let mut r = ProcessedRanges::default();
        r.insert(401, 500);
        r.insert(551, 650);
        assert_eq!(r.as_slice(), &[(401, 500), (551, 650)]);

        // 隣接 (501) する区間は1つにまとまる。
        r.insert(501, 550);
        assert_eq!(r.as_slice(), &[(401, 650)]);

        // 完全に内包される/はみ出す区間も。
        r.insert(410, 420);
        r.insert(300, 405);
        assert_eq!(r.as_slice(), &[(300, 650)]);
    }

    #[test]
    fn contains_and_floor() {
        let mut r = ProcessedRanges::default();
        assert_eq!(r.floor(), 0);
        assert!(!r.contains(1));

        r.insert(10, 20);
        assert_eq!(r.floor(), 0, "1 から途切れていなければ floor は 0");
        assert!(r.contains(10) && r.contains(20) && !r.contains(21) && !r.contains(9));

        r.insert(1, 9);
        assert_eq!(r.floor(), 20);
    }

    #[test]
    fn empty_or_inverted_insert_is_ignored() {
        let mut r = ProcessedRanges::default();
        r.insert(5, 4);
        assert!(r.as_slice().is_empty());
    }

    #[test]
    fn save_then_load_roundtrip_replaces_previous_state() {
        let conn = db::open_in_memory().unwrap();
        let id = accounts::insert(
            &conn,
            &NewAccount {
                name: "a".into(),
                imap_host: "h".into(),
                imap_port: 993,
                imap_use_tls: true,
                username: "u".into(),
                secret_ref: "s".into(),
                source_folder: "INBOX".into(),
            },
        )
        .unwrap();

        let mut r = ProcessedRanges::default();
        r.insert(1, 10);
        r.insert(20, 30);
        save(&conn, id, &r).unwrap();
        assert_eq!(load(&conn, id).unwrap(), r);

        let mut r2 = ProcessedRanges::default();
        r2.insert(5, 6);
        save(&conn, id, &r2).unwrap();
        assert_eq!(load(&conn, id).unwrap(), r2);

        clear(&conn, id).unwrap();
        assert!(load(&conn, id).unwrap().as_slice().is_empty());
    }
}
