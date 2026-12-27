//! 組み込みのカテゴリ・プリセット (docs/adrs/0006-category-presets.md)。
//!
//! Jev に渡す判定基準の文面 (`jev_instructions`) は精度を左右するが、利用者が
//! 毎回ゼロから書くのは難しい。よくある振り分けを、検証済みの文面つきの
//! テンプレートとして本体に同梱し、`category preset add` で通常のカテゴリとして
//! 追加できるようにする。追加後は他のカテゴリと同様に自由に編集できる。

use rusqlite::{params, Connection};

use crate::categories;
use crate::error::{CoreError, Result};
use crate::models::NewCategory;

pub struct Preset {
    pub id: &'static str,
    /// `preset list` で利用者に見せる説明。
    pub description: &'static str,
    /// Jev に渡す判定基準 (英語。Jev の指示文は英語で書く方針)。
    pub instructions: &'static str,
    pub default_target_folder: &'static str,
    pub default_threshold: f64,
    pub default_priority: i64,
}

pub const PRESETS: &[Preset] = &[Preset {
    id: "spam",
    description:
        "迷惑メール。大手ブランドを名乗るが送信元ドメインが無関係な、なりすましメールも対象。",
    instructions: "This email is unsolicited bulk/junk mail (spam) that the recipient did not \
        request and would not want in their inbox. Also treat it as spam if the sender appears \
        to impersonate a well-known brand, company or service (for example Amazon, Apple, a \
        bank or a delivery company) in the From display name, subject or body, while the \
        actual sender address domain (the part after @ in From, Reply-To or Return-Path) is \
        unrelated to that organization, is a random-looking or meaningless domain, or fails \
        SPF/DKIM/DMARC checks in Authentication-Results. A harmless-looking body does not \
        make such an email legitimate: a mismatch between the claimed sender and the real \
        sender domain is sufficient on its own.",
    default_target_folder: "Spam",
    default_threshold: 0.7,
    default_priority: 0,
}];

pub fn find(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// プリセットの既定値を上書きする項目 (`None` は既定値を使う)。
#[derive(Debug, Clone, Default)]
pub struct PresetOverrides {
    /// カテゴリ名 (既定はプリセット ID)。
    pub name: Option<String>,
    pub target_folder: Option<String>,
    pub threshold: Option<f64>,
    pub priority: Option<i64>,
}

/// プリセットの既定値に `overrides` を適用した、カテゴリの登録内容を返す。
pub fn to_new_category(preset: &Preset, overrides: &PresetOverrides) -> NewCategory {
    NewCategory {
        name: overrides
            .name
            .clone()
            .unwrap_or_else(|| preset.id.to_string()),
        jev_instructions: Some(preset.instructions.to_string()),
        target_folder: overrides
            .target_folder
            .clone()
            .unwrap_or_else(|| preset.default_target_folder.to_string()),
        threshold: overrides.threshold.unwrap_or(preset.default_threshold),
        priority: overrides.priority.unwrap_or(preset.default_priority),
        create_folder_if_missing: true,
    }
}

/// プリセットから新しいカテゴリを作成し、カテゴリ ID を返す。
/// 同名のカテゴリが既にある場合は `CoreError::CategoryExists`。
pub fn add(conn: &Connection, preset: &Preset, overrides: &PresetOverrides) -> Result<i64> {
    let new = to_new_category(preset, overrides);
    if categories::find_by_name(conn, &new.name)?.is_some() {
        return Err(CoreError::CategoryExists(new.name));
    }

    let tx = conn.unchecked_transaction()?;
    let id = categories::insert(&tx, &new)?;
    tx.execute(
        "UPDATE categories SET preset_id = ?1, preset_instructions = ?2 WHERE id = ?3",
        params![preset.id, preset.instructions, id],
    )?;
    tx.commit()?;
    Ok(id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStatus {
    /// 既にプリセットの最新の指示文と同じ。
    UpToDate,
    /// プリセットの最新の指示文に更新した。
    Updated,
    /// 利用者が指示文を編集済みのため、更新しなかった (`force` なら上書き)。
    SkippedCustomized,
    /// 組み込みプリセットに存在しない ID (旧バージョンで作られた等)。
    SkippedUnknownPreset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub category_name: String,
    pub preset_id: String,
    pub status: SyncStatus,
}

/// プリセット由来のカテゴリに対して、[`sync`] が行うべきことを判定する。
/// `Updated` なら、呼び出し側で指示文を更新すること。
///
/// - `current`: 現在の指示文
/// - `applied`: 最後に適用したプリセットの指示文
pub fn sync_status(
    preset_id: &str,
    current: Option<&str>,
    applied: Option<&str>,
    force: bool,
) -> SyncStatus {
    let Some(preset) = find(preset_id) else {
        return SyncStatus::SkippedUnknownPreset;
    };
    let latest = Some(preset.instructions);
    if current == latest && applied == latest {
        SyncStatus::UpToDate
    } else if force || current == applied {
        SyncStatus::Updated
    } else {
        SyncStatus::SkippedCustomized
    }
}

/// プリセット由来のカテゴリの指示文を、同梱の最新の文面へ追従させる。
///
/// 現在の指示文が「最後に適用したプリセットの文面」と一致するカテゴリ
/// (=利用者が未編集) だけを更新する。`force` を指定すると編集済みのものも
/// 上書きする。移動先フォルダ・しきい値・優先順位・有効/無効は利用者の
/// 設定なので変更しない。
pub fn sync(conn: &Connection, force: bool) -> Result<Vec<SyncOutcome>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, preset_id, jev_instructions, preset_instructions
         FROM categories WHERE preset_id IS NOT NULL ORDER BY priority, name",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut outcomes = Vec::with_capacity(rows.len());
    for (id, category_name, preset_id, current, applied) in rows {
        let status = sync_status(&preset_id, current.as_deref(), applied.as_deref(), force);
        if let (SyncStatus::Updated, Some(preset)) = (&status, find(&preset_id)) {
            conn.execute(
                "UPDATE categories SET
                    jev_instructions = ?1,
                    preset_instructions = ?1,
                    updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                 WHERE id = ?2",
                params![preset.instructions, id],
            )?;
        }
        outcomes.push(SyncOutcome {
            category_name,
            preset_id,
            status,
        });
    }
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::models::CategoryUpdate;

    fn spam() -> &'static Preset {
        find("spam").unwrap()
    }

    #[test]
    fn preset_ids_are_unique() {
        let mut ids: Vec<_> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), PRESETS.len());
    }

    #[test]
    fn add_creates_category_with_preset_defaults() {
        let conn = db::open_in_memory().unwrap();
        add(&conn, spam(), &PresetOverrides::default()).unwrap();

        let c = categories::find_by_name(&conn, "spam").unwrap().unwrap();
        assert_eq!(c.jev_instructions.as_deref(), Some(spam().instructions));
        assert_eq!(c.target_folder, "Spam");
        assert_eq!(c.threshold, 0.7);
        assert_eq!(c.priority, 0);
        assert_eq!(c.rule_type, "jev_classification");
    }

    #[test]
    fn add_applies_overrides() {
        let conn = db::open_in_memory().unwrap();
        add(
            &conn,
            spam(),
            &PresetOverrides {
                name: Some("junk".to_string()),
                target_folder: Some("Junk".to_string()),
                threshold: Some(0.9),
                priority: Some(3),
            },
        )
        .unwrap();

        let c = categories::find_by_name(&conn, "junk").unwrap().unwrap();
        assert_eq!(c.target_folder, "Junk");
        assert_eq!(c.threshold, 0.9);
        assert_eq!(c.priority, 3);
    }

    #[test]
    fn add_rejects_existing_name_without_modifying_it() {
        let conn = db::open_in_memory().unwrap();
        categories::insert(
            &conn,
            &NewCategory {
                name: "spam".to_string(),
                jev_instructions: Some("mine".to_string()),
                target_folder: "X".to_string(),
                threshold: 0.5,
                priority: 1,
                create_folder_if_missing: true,
            },
        )
        .unwrap();

        let err = add(&conn, spam(), &PresetOverrides::default()).unwrap_err();
        assert!(matches!(err, CoreError::CategoryExists(_)));
        let c = categories::find_by_name(&conn, "spam").unwrap().unwrap();
        assert_eq!(c.jev_instructions.as_deref(), Some("mine"));
    }

    fn set_stale_preset_text(conn: &Connection, text: &str) {
        conn.execute(
            "UPDATE categories SET jev_instructions = ?1, preset_instructions = ?1
             WHERE preset_id = 'spam'",
            [text],
        )
        .unwrap();
    }

    #[test]
    fn sync_reports_up_to_date_for_fresh_preset() {
        let conn = db::open_in_memory().unwrap();
        add(&conn, spam(), &PresetOverrides::default()).unwrap();

        let out = sync(&conn, false).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, SyncStatus::UpToDate);
    }

    #[test]
    fn sync_updates_unedited_category_but_keeps_user_settings() {
        let conn = db::open_in_memory().unwrap();
        add(&conn, spam(), &PresetOverrides::default()).unwrap();
        categories::update(
            &conn,
            "spam",
            &CategoryUpdate {
                threshold: Some(0.95),
                target_folder: Some("Trash".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        set_stale_preset_text(&conn, "old preset text");

        let out = sync(&conn, false).unwrap();
        assert_eq!(out[0].status, SyncStatus::Updated);

        let c = categories::find_by_name(&conn, "spam").unwrap().unwrap();
        assert_eq!(c.jev_instructions.as_deref(), Some(spam().instructions));
        assert_eq!(c.threshold, 0.95);
        assert_eq!(c.target_folder, "Trash");
        // 2回目は何もしない。
        assert_eq!(sync(&conn, false).unwrap()[0].status, SyncStatus::UpToDate);
    }

    #[test]
    fn sync_skips_customized_unless_forced() {
        let conn = db::open_in_memory().unwrap();
        add(&conn, spam(), &PresetOverrides::default()).unwrap();
        categories::update(
            &conn,
            "spam",
            &CategoryUpdate {
                jev_instructions: Some("my own wording".to_string()),
                ..Default::default()
            },
        )
        .unwrap();

        let out = sync(&conn, false).unwrap();
        assert_eq!(out[0].status, SyncStatus::SkippedCustomized);
        let c = categories::find_by_name(&conn, "spam").unwrap().unwrap();
        assert_eq!(c.jev_instructions.as_deref(), Some("my own wording"));

        let out = sync(&conn, true).unwrap();
        assert_eq!(out[0].status, SyncStatus::Updated);
        let c = categories::find_by_name(&conn, "spam").unwrap().unwrap();
        assert_eq!(c.jev_instructions.as_deref(), Some(spam().instructions));
    }

    #[test]
    fn sync_ignores_user_made_categories_and_flags_unknown_presets() {
        let conn = db::open_in_memory().unwrap();
        categories::insert(
            &conn,
            &NewCategory {
                name: "mine".to_string(),
                jev_instructions: Some("x".to_string()),
                target_folder: "F".to_string(),
                threshold: 0.5,
                priority: 1,
                create_folder_if_missing: true,
            },
        )
        .unwrap();
        add(&conn, spam(), &PresetOverrides::default()).unwrap();
        conn.execute(
            "UPDATE categories SET preset_id = 'retired' WHERE name = 'spam'",
            [],
        )
        .unwrap();

        let out = sync(&conn, true).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, SyncStatus::SkippedUnknownPreset);
    }
}
