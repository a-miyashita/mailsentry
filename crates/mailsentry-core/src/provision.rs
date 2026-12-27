//! 構成管理ツールなどから、同じ設定を何度登録しても同じ結果になるようにする操作。

use crate::error::{CoreError, Result};
use crate::models::{AccountUpdate, CategoryUpdate, NewAccount, NewCategory};
use crate::presets::{self, Preset, PresetOverrides};
use crate::store::Store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upsert {
    Created,
    /// 既にあったため、指定した内容に合わせた (元から同じだった場合も含む)。
    Updated,
}

/// アカウントが無ければ登録し、あれば指定した内容に合わせる。処理状態は維持する。
///
/// 指すメールボックスが変わる場合は、記録済みの処理状態が合わなくなるため
/// `CoreError::AccountMailboxChanged` を返す。
pub fn upsert_account(store: &dyn Store, new: &NewAccount) -> Result<Upsert> {
    let Some(current) = store.find_account(&new.name)? else {
        store.insert_account(new)?;
        return Ok(Upsert::Created);
    };
    if current.imap_host != new.imap_host
        || current.username != new.username
        || current.source_folder != new.source_folder
    {
        return Err(CoreError::AccountMailboxChanged(new.name.clone()));
    }
    store.update_account(
        &new.name,
        &AccountUpdate {
            imap_port: new.imap_port,
            imap_use_tls: new.imap_use_tls,
            secret_ref: new.secret_ref.clone(),
        },
    )?;
    Ok(Upsert::Updated)
}

/// カテゴリが無ければ登録し、あれば指定した内容に合わせる。有効/無効は変えない。
pub fn upsert_category(store: &dyn Store, new: &NewCategory) -> Result<Upsert> {
    let patch = CategoryUpdate {
        jev_instructions: new.jev_instructions.clone(),
        ..settings_of(new)
    };
    if store.update_category(&new.name, &patch)? > 0 {
        return Ok(Upsert::Updated);
    }
    store.insert_category(new)?;
    Ok(Upsert::Created)
}

/// プリセット由来のカテゴリが無ければ登録し、あれば移動先・しきい値・優先順位を
/// 指定した内容 (省略した項目はプリセットの既定値) に合わせる。
///
/// 指示文は変えない (最新化は [`Store::sync_presets`] が担う)。同名でも、別の
/// プリセットや自作のカテゴリなら `CoreError::CategoryExists` を返す。
pub fn upsert_preset(
    store: &dyn Store,
    preset: &Preset,
    overrides: &PresetOverrides,
) -> Result<Upsert> {
    let new = presets::to_new_category(preset, overrides);
    let categories = store.list_categories()?;
    let Some(current) = categories.iter().find(|c| c.name == new.name) else {
        store.add_preset(preset, overrides)?;
        return Ok(Upsert::Created);
    };
    if current.preset_id.as_deref() != Some(preset.id) {
        return Err(CoreError::CategoryExists(new.name));
    }
    store.update_category(&new.name, &settings_of(&new))?;
    Ok(Upsert::Updated)
}

/// 指示文を除く設定項目。
fn settings_of(new: &NewCategory) -> CategoryUpdate {
    CategoryUpdate {
        jev_instructions: None,
        target_folder: Some(new.target_folder.clone()),
        threshold: Some(new.threshold),
        priority: Some(new.priority),
        create_folder_if_missing: Some(new.create_folder_if_missing),
    }
}
