//! `categories` テーブルに対する CRUD (docs/specs/02-data-model.md #3)。
//!
//! ユーザーが CLI から自由にカテゴリを追加・編集・削除できることは確定要件
//! (docs/adrs/0004-category-rule-extensibility.md)。

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::Result;
use crate::models::{Category, CategoryUpdate, NewCategory};

pub fn insert(conn: &Connection, new: &NewCategory) -> Result<i64> {
    conn.execute(
        "INSERT INTO categories
            (name, jev_instructions, target_folder, threshold, priority, create_folder_if_missing)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            new.name,
            new.jev_instructions,
            new.target_folder,
            new.threshold,
            new.priority,
            new.create_folder_if_missing,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn list(conn: &Connection) -> Result<Vec<Category>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT_COLUMNS} FROM categories ORDER BY priority"
    ))?;
    let rows = stmt.query_map([], row_to_category)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 有効なカテゴリを優先順位 (昇順) で返す。振り分けロジックでの
/// マッチ判定・優先順位解決に使う想定 (docs/specs/03-classification-jev.md)。
pub fn list_enabled_by_priority(conn: &Connection) -> Result<Vec<Category>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT_COLUMNS} FROM categories WHERE enabled = 1 ORDER BY priority"
    ))?;
    let rows = stmt.query_map([], row_to_category)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn find_by_name(conn: &Connection, name: &str) -> Result<Option<Category>> {
    Ok(conn
        .query_row(
            &format!("{SELECT_COLUMNS} FROM categories WHERE name = ?1"),
            params![name],
            row_to_category,
        )
        .optional()?)
}

pub fn set_enabled(conn: &Connection, name: &str, enabled: bool) -> Result<()> {
    conn.execute(
        "UPDATE categories
         SET enabled = ?1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE name = ?2",
        params![enabled, name],
    )?;
    Ok(())
}

/// `patch` の `Some` になっているフィールドだけを更新する (`category edit` 用)。
/// 該当する名前のカテゴリが無ければ 0 を返す。
pub fn update(conn: &Connection, name: &str, patch: &CategoryUpdate) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE categories SET
            jev_instructions = COALESCE(?1, jev_instructions),
            target_folder = COALESCE(?2, target_folder),
            threshold = COALESCE(?3, threshold),
            priority = COALESCE(?4, priority),
            create_folder_if_missing = COALESCE(?5, create_folder_if_missing),
            updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE name = ?6",
        params![
            patch.jev_instructions,
            patch.target_folder,
            patch.threshold,
            patch.priority,
            patch.create_folder_if_missing,
            name,
        ],
    )?)
}

pub fn delete_by_name(conn: &Connection, name: &str) -> Result<usize> {
    Ok(conn.execute("DELETE FROM categories WHERE name = ?1", params![name])?)
}

/// 初回セットアップ時に既定の `spam` カテゴリが無ければ投入する
/// (docs/specs/02-data-model.md #3)。既に存在する場合は何もしない。
pub fn ensure_default_spam_category(conn: &Connection, target_folder: &str) -> Result<()> {
    if find_by_name(conn, "spam")?.is_some() {
        return Ok(());
    }
    insert(
        conn,
        &NewCategory {
            name: "spam".to_string(),
            jev_instructions: Some(
                "This email is unsolicited bulk/junk mail (spam) that the recipient did not \
                 request and would not want in their inbox."
                    .to_string(),
            ),
            target_folder: target_folder.to_string(),
            threshold: 0.5,
            priority: 0,
            create_folder_if_missing: true,
        },
    )?;
    Ok(())
}

const SELECT_COLUMNS: &str = "SELECT id, name, rule_type, jev_instructions, target_folder, \
     threshold, priority, create_folder_if_missing, enabled";

fn row_to_category(row: &Row) -> rusqlite::Result<Category> {
    Ok(Category {
        id: row.get(0)?,
        name: row.get(1)?,
        rule_type: row.get(2)?,
        jev_instructions: row.get(3)?,
        target_folder: row.get(4)?,
        threshold: row.get(5)?,
        priority: row.get(6)?,
        create_folder_if_missing: row.get(7)?,
        enabled: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn sample(name: &str, priority: i64) -> NewCategory {
        NewCategory {
            name: name.to_string(),
            jev_instructions: Some("説明".to_string()),
            target_folder: "Newsletters".to_string(),
            threshold: 0.6,
            priority,
            create_folder_if_missing: true,
        }
    }

    #[test]
    fn insert_and_list_orders_by_priority() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample("low_priority", 50)).unwrap();
        insert(&conn, &sample("high_priority", 1)).unwrap();

        let categories = list(&conn).unwrap();
        assert_eq!(categories[0].name, "high_priority");
        assert_eq!(categories[1].name, "low_priority");
        assert_eq!(categories[0].rule_type, "jev_classification");
    }

    #[test]
    fn list_enabled_by_priority_excludes_disabled() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample("a", 1)).unwrap();
        insert(&conn, &sample("b", 2)).unwrap();
        set_enabled(&conn, "a", false).unwrap();

        let enabled = list_enabled_by_priority(&conn).unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "b");
    }

    #[test]
    fn ensure_default_spam_category_is_idempotent() {
        let conn = db::open_in_memory().unwrap();
        ensure_default_spam_category(&conn, "Junk").unwrap();
        ensure_default_spam_category(&conn, "Junk").unwrap();

        let categories = list(&conn).unwrap();
        assert_eq!(categories.len(), 1);
        assert_eq!(categories[0].name, "spam");
        assert_eq!(categories[0].target_folder, "Junk");
    }

    #[test]
    fn delete_by_name_removes_row() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample("temp", 1)).unwrap();
        assert_eq!(delete_by_name(&conn, "temp").unwrap(), 1);
        assert!(find_by_name(&conn, "temp").unwrap().is_none());
    }

    #[test]
    fn update_changes_only_specified_fields() {
        let conn = db::open_in_memory().unwrap();
        insert(&conn, &sample("promo", 50)).unwrap();

        let affected = update(
            &conn,
            "promo",
            &CategoryUpdate {
                priority: Some(5),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(affected, 1);

        let category = find_by_name(&conn, "promo").unwrap().unwrap();
        assert_eq!(category.priority, 5);
        // 指定しなかったフィールドは変わらない。
        assert_eq!(category.target_folder, "Newsletters");
        assert_eq!(category.threshold, 0.6);
    }

    #[test]
    fn update_on_missing_category_returns_zero() {
        let conn = db::open_in_memory().unwrap();
        let affected = update(&conn, "nope", &CategoryUpdate::default()).unwrap();
        assert_eq!(affected, 0);
    }
}
