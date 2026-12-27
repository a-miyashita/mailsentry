//! どの [`Store`] 実装も満たすべき振る舞いの、共通テスト。

use crate::models::{Account, CategoryUpdate, NewAccount, NewCategory, NewLogEntry};
use crate::presets::{self, PresetOverrides, SyncStatus};
use crate::processed::ProcessedRanges;
use crate::provision::{self, Upsert};
use crate::store::Store;
use crate::CoreError;

/// すべての項目を検証する。`new_store` は、渡された名前の空の保存先を作る。
pub(crate) fn check_all(new_store: impl Fn(&str) -> Box<dyn Store>) {
    accounts_are_listed_by_name(&*new_store("accounts"));
    upsert_can_be_repeated(&*new_store("upsert"));
    progress_roundtrips_with_uid_validity(&*new_store("progress"));
    delete_account_removes_only_its_own_data(&*new_store("delete"));
    categories_can_be_edited(&*new_store("categories"));
    presets_follow_updates_unless_customized(&*new_store("presets"));
    settings_are_overwritten(&*new_store("settings"));
    logs_are_returned_newest_first(&*new_store("logs"));
    retries_count_up(&*new_store("retries"));
}

pub(crate) fn new_account(name: &str) -> NewAccount {
    NewAccount {
        name: name.into(),
        imap_host: "imap.example.com".into(),
        imap_port: 993,
        imap_use_tls: true,
        username: "user@example.com".into(),
        secret_ref: "blob".into(),
        source_folder: "INBOX".into(),
    }
}

pub(crate) fn add_account(store: &dyn Store, name: &str) -> Account {
    store.insert_account(&new_account(name)).unwrap();
    store.find_account(name).unwrap().unwrap()
}

pub(crate) fn new_log(message_uid: i64) -> NewLogEntry {
    NewLogEntry {
        message_uid,
        message_id_header: Some(format!("<{message_uid}@example.com>")),
        matched_categories: None,
        resolved_category: Some("spam".into()),
        moved_to_folder: Some("Junk".into()),
        status: "moved".into(),
        error_message: None,
    }
}

fn new_category(name: &str, priority: i64) -> NewCategory {
    NewCategory {
        name: name.into(),
        jev_instructions: Some("説明".into()),
        target_folder: "Folder".into(),
        threshold: 0.6,
        priority,
        create_folder_if_missing: true,
    }
}

fn ranges(spans: &[(u32, u32)]) -> ProcessedRanges {
    let mut ranges = ProcessedRanges::default();
    for &(lo, hi) in spans {
        ranges.insert(lo, hi);
    }
    ranges
}

fn accounts_are_listed_by_name(store: &dyn Store) {
    assert!(store.list_accounts().unwrap().is_empty());
    assert!(store.find_account("a").unwrap().is_none());

    add_account(store, "b");
    let a = add_account(store, "a");
    assert_eq!(
        (a.name.as_str(), a.imap_host.as_str(), a.imap_port),
        ("a", "imap.example.com", 993)
    );
    assert_eq!(
        (a.username.as_str(), a.secret_ref.as_str()),
        ("user@example.com", "blob")
    );
    assert_eq!(
        (
            a.imap_use_tls,
            a.source_folder.as_str(),
            a.uid_validity,
            a.enabled
        ),
        (true, "INBOX", 0, true)
    );
    let names =
        |accounts: Vec<Account>| -> Vec<String> { accounts.into_iter().map(|a| a.name).collect() };
    assert_eq!(names(store.list_accounts().unwrap()), ["a", "b"]);
    assert_eq!(names(store.list_enabled_accounts().unwrap()), ["a", "b"]);
    assert!(store.insert_account(&new_account("a")).is_err());
}

fn upsert_can_be_repeated(store: &dyn Store) {
    let account = new_account("a");
    let upsert = |new: &NewAccount| provision::upsert_account(store, new);
    assert_eq!(upsert(&account).unwrap(), Upsert::Created);
    let saved = store.find_account("a").unwrap().unwrap();
    store.save_progress(&saved, &ranges(&[(1, 9)]), 42).unwrap();

    let changed = NewAccount {
        imap_port: 1993,
        secret_ref: "new-blob".into(),
        ..account.clone()
    };
    assert_eq!(upsert(&changed).unwrap(), Upsert::Updated);
    let saved = store.find_account("a").unwrap().unwrap();
    assert_eq!(
        (saved.imap_port, saved.secret_ref.as_str()),
        (1993, "new-blob")
    );
    // 処理状態は失われない。
    assert_eq!(store.load_progress(&saved).unwrap(), ranges(&[(1, 9)]));

    let moved = NewAccount {
        source_folder: "Other".into(),
        ..changed
    };
    assert!(matches!(
        upsert(&moved),
        Err(CoreError::AccountMailboxChanged(_))
    ));
    assert_eq!(store.find_account("a").unwrap(), Some(saved));

    let category = new_category("c", 5);
    let upsert = |new: &NewCategory| provision::upsert_category(store, new).unwrap();
    assert_eq!(upsert(&category), Upsert::Created);
    store.set_category_enabled("c", false).unwrap();
    let changed = NewCategory {
        threshold: 0.9,
        jev_instructions: Some("変更後".into()),
        ..category
    };
    assert_eq!(upsert(&changed), Upsert::Updated);
    let saved = store.list_categories().unwrap().remove(0);
    assert_eq!(
        (saved.threshold, saved.jev_instructions.as_deref()),
        (0.9, Some("変更後"))
    );
    assert!(!saved.enabled, "有効/無効は変えない");

    let spam = presets::find("spam").unwrap();
    let to_folder = |folder: &str| PresetOverrides {
        target_folder: Some(folder.into()),
        ..Default::default()
    };
    let upsert = |overrides: &PresetOverrides| provision::upsert_preset(store, spam, overrides);
    assert_eq!(upsert(&to_folder("Junk")).unwrap(), Upsert::Created);
    assert_eq!(upsert(&to_folder("Spam2")).unwrap(), Upsert::Updated);
    let list = store.list_categories().unwrap();
    let saved = list.iter().find(|c| c.name == "spam").unwrap();
    assert_eq!(saved.target_folder, "Spam2");
    assert_eq!(saved.preset_id.as_deref(), Some("spam"));

    // 同名の自作カテゴリを、プリセットで上書きしない。
    let conflicting = PresetOverrides {
        name: Some("c".into()),
        ..Default::default()
    };
    assert!(matches!(
        upsert(&conflicting),
        Err(CoreError::CategoryExists(_))
    ));
}

fn progress_roundtrips_with_uid_validity(store: &dyn Store) {
    let a = add_account(store, "a");
    let b = add_account(store, "b");
    let first = ranges(&[(1, 10), (20, 30)]);
    store.save_progress(&a, &first, 42).unwrap();
    store
        .save_progress(&b, &ranges(&[(1, u32::MAX)]), 7)
        .unwrap();
    assert_eq!(store.load_progress(&a).unwrap(), first);
    assert_eq!(store.find_account("a").unwrap().unwrap().uid_validity, 42);

    // 以前の区間は残らない。
    store.save_progress(&a, &ranges(&[(5, 6)]), 43).unwrap();
    assert_eq!(store.load_progress(&a).unwrap(), ranges(&[(5, 6)]));
    assert_eq!(store.find_account("a").unwrap().unwrap().uid_validity, 43);
    assert_eq!(store.load_progress(&b).unwrap(), ranges(&[(1, u32::MAX)]));
}

fn delete_account_removes_only_its_own_data(store: &dyn Store) {
    assert_eq!(store.delete_account("a").unwrap(), None);
    let a = add_account(store, "a");
    let b = add_account(store, "b");
    for account in [&a, &b] {
        store
            .save_progress(account, &ranges(&[(1, 3)]), 42)
            .unwrap();
        store.record_retry(account, 3, "e", 0).unwrap();
        // 一括削除の1回あたりの上限 (DynamoDB は 25 件) を超える件数にする。
        for uid in 1..=30 {
            store.insert_log(account, &new_log(uid)).unwrap();
        }
    }

    assert_eq!(store.delete_account("a").unwrap(), Some(30));
    assert!(store.find_account("a").unwrap().is_none());
    assert_eq!(store.list_recent_logs(None, 100).unwrap().len(), 30);
    assert_eq!(store.load_progress(&b).unwrap(), ranges(&[(1, 3)]));
    assert_eq!(store.list_retries(&b).unwrap().len(), 1);

    // 同じ名前で登録し直しても、以前の状態は引き継がない。
    let a = add_account(store, "a");
    assert_eq!(a.uid_validity, 0);
    assert!(store.list_retries(&a).unwrap().is_empty());
    assert!(store.list_recent_logs(Some(&a), 100).unwrap().is_empty());
}

fn categories_can_be_edited(store: &dyn Store) {
    store.insert_category(&new_category("later", 50)).unwrap();
    store.insert_category(&new_category("first", 1)).unwrap();
    assert!(store.insert_category(&new_category("first", 2)).is_err());

    let list = store.list_categories().unwrap();
    let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["first", "later"]);
    assert_eq!(list[0].rule_type, "jev_classification");
    assert_eq!(list[0].jev_instructions.as_deref(), Some("説明"));
    assert_eq!((list[0].threshold, list[0].priority), (0.6, 1));

    let patch = CategoryUpdate {
        threshold: Some(0.85),
        target_folder: Some("Other".into()),
        ..Default::default()
    };
    assert_eq!(store.update_category("first", &patch).unwrap(), 1);
    assert_eq!(store.update_category("missing", &patch).unwrap(), 0);
    let first = store.list_categories().unwrap().remove(0);
    assert_eq!(
        (first.threshold, first.target_folder.as_str()),
        (0.85, "Other")
    );
    assert_eq!(first.jev_instructions.as_deref(), Some("説明"));

    store.set_category_enabled("first", false).unwrap();
    store.set_category_enabled("missing", false).unwrap();
    assert_eq!(store.list_categories().unwrap().len(), 2);
    let enabled = store.list_enabled_categories().unwrap();
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled[0].name, "later");

    assert_eq!(store.delete_category("first").unwrap(), 1);
    assert_eq!(store.delete_category("first").unwrap(), 0);
}

fn presets_follow_updates_unless_customized(store: &dyn Store) {
    let spam = presets::find("spam").unwrap();
    store.add_preset(spam, &PresetOverrides::default()).unwrap();
    assert!(matches!(
        store.add_preset(spam, &PresetOverrides::default()),
        Err(CoreError::CategoryExists(name)) if name == "spam"
    ));
    store.insert_category(&new_category("own", 1)).unwrap();

    let sync = |force| {
        let outcomes = store.sync_presets(force).unwrap();
        assert_eq!(outcomes.len(), 1, "自作のカテゴリは対象外");
        outcomes[0].status.clone()
    };
    assert_eq!(sync(false), SyncStatus::UpToDate);

    let edited = CategoryUpdate {
        jev_instructions: Some("自分で編集".into()),
        ..Default::default()
    };
    store.update_category("spam", &edited).unwrap();
    assert_eq!(sync(false), SyncStatus::SkippedCustomized);
    assert_eq!(sync(true), SyncStatus::Updated);
    let category = store.list_categories().unwrap().remove(0);
    assert_eq!(
        category.jev_instructions.as_deref(),
        Some(spam.instructions)
    );
    assert_eq!(sync(false), SyncStatus::UpToDate);
}

fn settings_are_overwritten(store: &dyn Store) {
    assert!(store.get_setting("k").unwrap().is_none());
    store.set_setting("k", "1").unwrap();
    store.set_setting("k", "2").unwrap();
    assert_eq!(store.get_setting("k").unwrap().as_deref(), Some("2"));
}

fn logs_are_returned_newest_first(store: &dyn Store) {
    let a = add_account(store, "a");
    let b = add_account(store, "b");
    for (account, uid) in [(&a, 30), (&b, 20), (&a, 10)] {
        store.insert_log(account, &new_log(uid)).unwrap();
        // 記録時刻 (ミリ秒単位) が同じにならないようにする。
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let list = |account, limit| -> Vec<(String, i64)> {
        store
            .list_recent_logs(account, limit)
            .unwrap()
            .into_iter()
            .map(|e| (e.account_name, e.message_uid))
            .collect()
    };
    let entry = |name: &str, uid| (name.to_string(), uid);
    assert_eq!(
        list(None, 10),
        [entry("a", 10), entry("b", 20), entry("a", 30)]
    );
    assert_eq!(list(None, 2), [entry("a", 10), entry("b", 20)]);
    assert_eq!(list(Some(&a), 10), [entry("a", 10), entry("a", 30)]);
    assert_eq!(list(None, 0), []);

    let latest = store.list_recent_logs(Some(&a), 1).unwrap().remove(0);
    assert_eq!(
        latest.message_id_header.as_deref(),
        Some("<10@example.com>")
    );
    assert_eq!(latest.resolved_category.as_deref(), Some("spam"));
    assert_eq!(latest.moved_to_folder.as_deref(), Some("Junk"));
    assert_eq!(
        (latest.status.as_str(), latest.error_message),
        ("moved", None)
    );
}

fn retries_count_up(store: &dyn Store) {
    let a = add_account(store, "a");
    let b = add_account(store, "b");
    assert_eq!(store.record_retry(&a, 10, "one", 100).unwrap().attempts, 1);
    let second = store.record_retry(&a, 10, "two", 200).unwrap();
    assert_eq!((second.attempts, second.first_failed_at), (2, 100));
    assert_eq!(second.last_error, "two");
    store.record_retry(&a, 9, "e", 0).unwrap();
    store.record_retry(&b, 1, "e", 0).unwrap();

    let uids = |account| -> Vec<u32> {
        let retries = store.list_retries(account).unwrap();
        retries.iter().map(|r| r.message_uid).collect()
    };
    assert_eq!(uids(&a), [9, 10]);
    store.delete_retry(&a, 9).unwrap();
    store.delete_retry(&a, 999).unwrap();
    assert_eq!(uids(&a), [10]);
    store.delete_all_retries(&a).unwrap();
    assert!(uids(&a).is_empty());
    assert_eq!(uids(&b), [1]);
}
