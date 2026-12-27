//! 設定・処理状態・ログを DynamoDB の1つのテーブルに保存する [`Store`] 実装。
//!
//! テーブルのキー構成と必要な権限は docs/specs/08-dynamodb-store.md を参照。
//! テーブルは作成しない (あらかじめ用意されている前提)。

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_dynamodb::error::{DisplayErrorContext, SdkError};
use aws_sdk_dynamodb::operation::put_item::PutItemError;
use aws_sdk_dynamodb::operation::update_item::UpdateItemError;
use aws_sdk_dynamodb::primitives::{DateTime, DateTimeFormat};
use aws_sdk_dynamodb::types::{AttributeValue, DeleteRequest, ReturnValue, WriteRequest};
use aws_sdk_dynamodb::Client;

use crate::error::{CoreError, Result};
use crate::models::{
    Account, AccountUpdate, Category, CategoryUpdate, LogEntry, NewAccount, NewCategory,
    NewLogEntry, RetryEntry,
};
use crate::presets::{self, Preset, PresetOverrides, SyncOutcome, SyncStatus};
use crate::processed::ProcessedRanges;
use crate::store::Store;

type Item = HashMap<String, AttributeValue>;

const CONFIG: &str = "CONFIG";
const ACCOUNT: &str = "ACCOUNT#";
const CATEGORY: &str = "CATEGORY#";
const SETTING: &str = "SETTING#";
const CURSOR: &str = "CURSOR";
const RETRY: &str = "RETRY#";
const LOCK: &str = "LOCK";

/// 分類ログの保存期間。過ぎたログは DynamoDB の TTL 機能が削除する。
const LOG_RETENTION_SECS: u64 = 90 * 24 * 60 * 60;

/// `BatchWriteItem` の1回あたりの上限件数。
const BATCH_WRITE_MAX: usize = 25;
const BATCH_WRITE_ATTEMPTS: u32 = 8;

/// DynamoDB に保存する実装。
///
/// [`Store`] は同期 API なので、内部に専用の非同期ランタイムを持つ。非同期の
/// 処理から使う場合は、作成から破棄までを `spawn_blocking` の中で行うこと
/// (非同期ランタイムのスレッドで直接使うと panic する)。
pub struct DynamoDbStore {
    client: Client,
    table: String,
    runtime: tokio::runtime::Runtime,
}

impl DynamoDbStore {
    /// 標準の方法 (環境変数・共有設定ファイル・実行ロール等) で認証情報と
    /// リージョンを読み込み、指定したテーブルを使う。
    pub fn connect(table: impl Into<String>) -> Result<Self> {
        let runtime = new_runtime()?;
        let config = runtime.block_on(aws_config::load_defaults(
            aws_config::BehaviorVersion::latest(),
        ));
        Ok(Self {
            client: Client::new(&config),
            table: table.into(),
            runtime,
        })
    }

    /// 多重起動防止のロックを取得する。戻り値を破棄すると解放される。
    /// 他のプロセスが取得中なら `CoreError::LockHeld` を返す。
    ///
    /// `lease` は有効期間。異常終了でロックが残っても、これを過ぎれば取得できる。
    pub fn acquire_lock(&self, lease: Duration) -> Result<DynamoDbLock<'_>> {
        let now = unix_time(SystemTime::now());
        let owner = format!("{}-{}", std::process::id(), now.as_nanos());
        let mut item = key(LOCK, LOCK);
        item.insert("lock_owner".into(), s(&owner));
        item.insert("locked_until".into(), n((now + lease).as_secs()));
        // SDK が応答を受け取れずに再送した場合に備え、自分が取得済みでも成功とする。
        let result = self.block_on(
            self.client
                .put_item()
                .table_name(&self.table)
                .set_item(Some(item))
                .condition_expression(
                    "attribute_not_exists(pk) OR locked_until < :now OR lock_owner = :owner",
                )
                .expression_attribute_values(":now", n(now.as_secs()))
                .expression_attribute_values(":owner", s(&owner))
                .send(),
        );
        match result {
            Ok(_) => Ok(DynamoDbLock { store: self, owner }),
            Err(SdkError::ServiceError(e))
                if matches!(e.err(), PutItemError::ConditionalCheckFailedException(_)) =>
            {
                Err(CoreError::LockHeld)
            }
            Err(e) => Err(dynamo_error(e)),
        }
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>> {
        let output = self
            .block_on(
                self.client
                    .get_item()
                    .table_name(&self.table)
                    .key("pk", s(pk))
                    .key("sk", s(sk))
                    .consistent_read(true)
                    .send(),
            )
            .map_err(dynamo_error)?;
        Ok(output.item)
    }

    fn put(&self, item: Item) -> Result<()> {
        self.block_on(
            self.client
                .put_item()
                .table_name(&self.table)
                .set_item(Some(item))
                .send(),
        )
        .map_err(dynamo_error)?;
        Ok(())
    }

    /// 同じキーの項目が無い場合だけ保存する。既にあれば `false` を返す。
    fn put_new(&self, item: Item) -> Result<bool> {
        let result = self.block_on(
            self.client
                .put_item()
                .table_name(&self.table)
                .set_item(Some(item))
                .condition_expression("attribute_not_exists(pk)")
                .send(),
        );
        match result {
            Ok(_) => Ok(true),
            Err(SdkError::ServiceError(e))
                if matches!(e.err(), PutItemError::ConditionalCheckFailedException(_)) =>
            {
                Ok(false)
            }
            Err(e) => Err(dynamo_error(e)),
        }
    }

    /// 既存の項目の属性を上書きする。項目が無ければ何もせず `false` を返す。
    fn update_existing(
        &self,
        pk: &str,
        sk: &str,
        attributes: Vec<(&str, AttributeValue)>,
    ) -> Result<bool> {
        let mut request = self
            .client
            .update_item()
            .table_name(&self.table)
            .key("pk", s(pk))
            .key("sk", s(sk))
            .condition_expression("attribute_exists(pk)");
        let mut assignments = Vec::with_capacity(attributes.len());
        for (i, (name, value)) in attributes.into_iter().enumerate() {
            // 予約語との衝突を避けるため、属性名は必ず別名で渡す。
            assignments.push(format!("#a{i} = :v{i}"));
            request = request
                .expression_attribute_names(format!("#a{i}"), name)
                .expression_attribute_values(format!(":v{i}"), value);
        }
        let request = request.update_expression(format!("SET {}", assignments.join(", ")));

        match self.block_on(request.send()) {
            Ok(_) => Ok(true),
            Err(SdkError::ServiceError(e))
                if matches!(e.err(), UpdateItemError::ConditionalCheckFailedException(_)) =>
            {
                Ok(false)
            }
            Err(e) => Err(dynamo_error(e)),
        }
    }

    /// 削除した件数 (0 か 1) を返す。
    fn delete(&self, pk: &str, sk: &str) -> Result<usize> {
        let output = self
            .block_on(
                self.client
                    .delete_item()
                    .table_name(&self.table)
                    .key("pk", s(pk))
                    .key("sk", s(sk))
                    .return_values(ReturnValue::AllOld)
                    .send(),
            )
            .map_err(dynamo_error)?;
        Ok(usize::from(output.attributes.is_some()))
    }

    /// `pk` が一致し、`sk` が `sk_prefix` で始まる項目を `sk` の順に返す。
    fn query(&self, pk: &str, sk_prefix: &str, order: Order, limit: usize) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        let mut start_key = None;
        while items.len() < limit {
            let mut request = self
                .client
                .query()
                .table_name(&self.table)
                .consistent_read(true)
                .scan_index_forward(matches!(order, Order::Ascending))
                .expression_attribute_values(":pk", s(pk))
                .set_exclusive_start_key(start_key);
            request = if sk_prefix.is_empty() {
                request.key_condition_expression("pk = :pk")
            } else {
                request
                    .key_condition_expression("pk = :pk AND begins_with(sk, :prefix)")
                    .expression_attribute_values(":prefix", s(sk_prefix))
            };
            if let Ok(remaining) = i32::try_from(limit - items.len()) {
                request = request.limit(remaining);
            }

            let output = self.block_on(request.send()).map_err(dynamo_error)?;
            items.extend(output.items.unwrap_or_default());
            start_key = output.last_evaluated_key;
            if start_key.is_none() {
                break;
            }
        }
        Ok(items)
    }

    /// `pk` が一致し、`sk` が `sk_prefix` で始まる項目をすべて削除し、件数を返す。
    fn delete_matching(&self, pk: &str, sk_prefix: &str) -> Result<usize> {
        let items = self.query(pk, sk_prefix, Order::Ascending, usize::MAX)?;
        for chunk in items.chunks(BATCH_WRITE_MAX) {
            let requests = chunk
                .iter()
                .map(|item| {
                    let delete = DeleteRequest::builder()
                        .key("pk", s(pk))
                        .key("sk", s(&string(item, "sk")?))
                        .build()
                        .map_err(|e| CoreError::DynamoDb(e.to_string()))?;
                    Ok(WriteRequest::builder().delete_request(delete).build())
                })
                .collect::<Result<Vec<_>>>()?;
            self.batch_write(requests)?;
        }
        Ok(items.len())
    }

    /// 負荷制限で処理されなかった分は、間隔をあけて再送する。
    fn batch_write(&self, mut requests: Vec<WriteRequest>) -> Result<()> {
        for attempt in 0..BATCH_WRITE_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(50 << attempt));
            }
            let output = self
                .block_on(
                    self.client
                        .batch_write_item()
                        .request_items(&self.table, requests)
                        .send(),
                )
                .map_err(dynamo_error)?;
            requests = output
                .unprocessed_items
                .and_then(|mut tables| tables.remove(&self.table))
                .unwrap_or_default();
            if requests.is_empty() {
                return Ok(());
            }
        }
        Err(CoreError::DynamoDb(
            "負荷制限のため、一部の項目を削除できませんでした".to_string(),
        ))
    }

    fn put_category(&self, new: &NewCategory, preset_id: Option<&str>) -> Result<()> {
        let now = timestamp(SystemTime::now())?;
        let mut item = key(CONFIG, &format!("{CATEGORY}{}", new.name));
        item.insert("name".into(), s(&new.name));
        item.insert("rule_type".into(), s("jev_classification"));
        put_optional(&mut item, "jev_instructions", &new.jev_instructions);
        item.insert("target_folder".into(), s(&new.target_folder));
        item.insert("threshold".into(), n(new.threshold));
        item.insert("priority".into(), n(new.priority));
        item.insert(
            "create_folder_if_missing".into(),
            AttributeValue::Bool(new.create_folder_if_missing),
        );
        item.insert("enabled".into(), AttributeValue::Bool(true));
        item.insert("created_at".into(), s(&now));
        item.insert("updated_at".into(), s(&now));
        if let Some(preset_id) = preset_id {
            item.insert("preset_id".into(), s(preset_id));
            put_optional(&mut item, "preset_instructions", &new.jev_instructions);
        }
        if self.put_new(item)? {
            Ok(())
        } else {
            Err(CoreError::CategoryExists(new.name.clone()))
        }
    }

    /// 設定の項目に、処理状態にある UIDVALIDITY を合わせて [`Account`] にする。
    fn to_account(&self, item: &Item) -> Result<Account> {
        let name = string(item, "name")?;
        let uid_validity = match self.get(&state_pk(&name), CURSOR)? {
            Some(cursor) => number(&cursor, "uid_validity")?,
            None => 0,
        };
        Ok(Account {
            id: 0,
            imap_host: string(item, "imap_host")?,
            imap_port: number(item, "imap_port")?,
            imap_use_tls: boolean(item, "imap_use_tls")?,
            username: string(item, "username")?,
            secret_ref: string(item, "secret_ref")?,
            source_folder: string(item, "source_folder")?,
            uid_validity,
            enabled: boolean(item, "enabled")?,
            name,
        })
    }
}

/// 取得中のロック。`Drop` で解放する。
pub struct DynamoDbLock<'a> {
    store: &'a DynamoDbStore,
    owner: String,
}

impl Drop for DynamoDbLock<'_> {
    fn drop(&mut self) {
        // 有効期間を過ぎて他のプロセスが取得し直したロックは、消さない。
        // 解放に失敗しても、有効期間が過ぎれば取得できる。
        let _ = self.store.block_on(
            self.store
                .client
                .delete_item()
                .table_name(&self.store.table)
                .key("pk", s(LOCK))
                .key("sk", s(LOCK))
                .condition_expression("lock_owner = :owner")
                .expression_attribute_values(":owner", s(&self.owner))
                .send(),
        );
    }
}

impl Store for DynamoDbStore {
    fn insert_account(&self, new: &NewAccount) -> Result<()> {
        let now = timestamp(SystemTime::now())?;
        let mut item = key(CONFIG, &format!("{ACCOUNT}{}", new.name));
        item.insert("name".into(), s(&new.name));
        item.insert("imap_host".into(), s(&new.imap_host));
        item.insert("imap_port".into(), n(new.imap_port));
        item.insert(
            "imap_use_tls".into(),
            AttributeValue::Bool(new.imap_use_tls),
        );
        item.insert("username".into(), s(&new.username));
        item.insert("secret_ref".into(), s(&new.secret_ref));
        item.insert("source_folder".into(), s(&new.source_folder));
        item.insert("enabled".into(), AttributeValue::Bool(true));
        item.insert("created_at".into(), s(&now));
        item.insert("updated_at".into(), s(&now));
        if self.put_new(item)? {
            Ok(())
        } else {
            Err(CoreError::AccountExists(new.name.clone()))
        }
    }

    fn list_accounts(&self) -> Result<Vec<Account>> {
        self.query(CONFIG, ACCOUNT, Order::Ascending, usize::MAX)?
            .iter()
            .map(|item| self.to_account(item))
            .collect()
    }

    fn list_enabled_accounts(&self) -> Result<Vec<Account>> {
        let mut accounts = self.list_accounts()?;
        accounts.retain(|a| a.enabled);
        Ok(accounts)
    }

    fn find_account(&self, name: &str) -> Result<Option<Account>> {
        self.get(CONFIG, &format!("{ACCOUNT}{name}"))?
            .map(|item| self.to_account(&item))
            .transpose()
    }

    fn update_account(&self, name: &str, patch: &AccountUpdate) -> Result<usize> {
        let updated = self.update_existing(
            CONFIG,
            &format!("{ACCOUNT}{name}"),
            vec![
                ("imap_port", n(patch.imap_port)),
                ("imap_use_tls", AttributeValue::Bool(patch.imap_use_tls)),
                ("secret_ref", s(&patch.secret_ref)),
                ("updated_at", s(&timestamp(SystemTime::now())?)),
            ],
        )?;
        Ok(usize::from(updated))
    }

    /// 途中で失敗してもやり直せるよう、アカウントの設定は最後に削除する。
    fn delete_account(&self, name: &str) -> Result<Option<usize>> {
        let sk = format!("{ACCOUNT}{name}");
        if self.get(CONFIG, &sk)?.is_none() {
            return Ok(None);
        }
        let deleted_logs = self.delete_matching(&log_pk(name), "")?;
        self.delete_matching(&state_pk(name), "")?;
        self.delete(CONFIG, &sk)?;
        Ok(Some(deleted_logs))
    }

    fn load_progress(&self, account: &Account) -> Result<ProcessedRanges> {
        let cursor = self
            .get(&state_pk(&account.name), CURSOR)?
            .ok_or_else(|| CoreError::ProgressNotInitialized(account.name.clone()))?;
        let mut ranges = ProcessedRanges::default();
        for range in list(&cursor, "ranges")? {
            let AttributeValue::M(range) = range else {
                return Err(invalid("ranges"));
            };
            ranges.insert(number(range, "lo")?, number(range, "hi")?);
        }
        Ok(ranges)
    }

    /// 無人で動かし続けるため、項目の消失などで全メールを処理し直すことを防ぐ。
    fn may_start_from_scratch(&self) -> bool {
        false
    }

    fn save_progress(
        &self,
        account: &Account,
        processed: &ProcessedRanges,
        uid_validity: i64,
    ) -> Result<()> {
        let ranges = processed
            .as_slice()
            .iter()
            .map(|&(lo, hi)| {
                AttributeValue::M(HashMap::from([
                    ("lo".to_string(), n(lo)),
                    ("hi".to_string(), n(hi)),
                ]))
            })
            .collect();
        let mut item = key(&state_pk(&account.name), CURSOR);
        item.insert("ranges".into(), AttributeValue::L(ranges));
        item.insert("uid_validity".into(), n(uid_validity));
        item.insert("updated_at".into(), s(&timestamp(SystemTime::now())?));
        self.put(item)
    }

    fn insert_category(&self, new: &NewCategory) -> Result<()> {
        self.put_category(new, None)
    }

    fn list_categories(&self) -> Result<Vec<Category>> {
        let mut categories = self
            .query(CONFIG, CATEGORY, Order::Ascending, usize::MAX)?
            .iter()
            .map(to_category)
            .collect::<Result<Vec<_>>>()?;
        // 安定ソートなので、同じ優先順位なら名前順になる。
        categories.sort_by_key(|c| c.priority);
        Ok(categories)
    }

    fn list_enabled_categories(&self) -> Result<Vec<Category>> {
        let mut categories = self.list_categories()?;
        categories.retain(|c| c.enabled);
        Ok(categories)
    }

    fn update_category(&self, name: &str, patch: &CategoryUpdate) -> Result<usize> {
        let mut attributes = vec![("updated_at", s(&timestamp(SystemTime::now())?))];
        if let Some(v) = &patch.jev_instructions {
            attributes.push(("jev_instructions", s(v)));
        }
        if let Some(v) = &patch.target_folder {
            attributes.push(("target_folder", s(v)));
        }
        if let Some(v) = patch.threshold {
            attributes.push(("threshold", n(v)));
        }
        if let Some(v) = patch.priority {
            attributes.push(("priority", n(v)));
        }
        if let Some(v) = patch.create_folder_if_missing {
            attributes.push(("create_folder_if_missing", AttributeValue::Bool(v)));
        }
        let updated = self.update_existing(CONFIG, &format!("{CATEGORY}{name}"), attributes)?;
        Ok(usize::from(updated))
    }

    fn set_category_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        self.update_existing(
            CONFIG,
            &format!("{CATEGORY}{name}"),
            vec![
                ("enabled", AttributeValue::Bool(enabled)),
                ("updated_at", s(&timestamp(SystemTime::now())?)),
            ],
        )?;
        Ok(())
    }

    fn delete_category(&self, name: &str) -> Result<usize> {
        self.delete(CONFIG, &format!("{CATEGORY}{name}"))
    }

    fn add_preset(&self, preset: &Preset, overrides: &PresetOverrides) -> Result<()> {
        self.put_category(
            &presets::to_new_category(preset, overrides),
            Some(preset.id),
        )
    }

    fn sync_presets(&self, force: bool) -> Result<Vec<SyncOutcome>> {
        let mut items = self.query(CONFIG, CATEGORY, Order::Ascending, usize::MAX)?;
        items.retain(|item| item.contains_key("preset_id"));
        let mut items = items
            .into_iter()
            .map(|item| Ok((number::<i64>(&item, "priority")?, item)))
            .collect::<Result<Vec<_>>>()?;
        items.sort_by_key(|(priority, _)| *priority);

        let mut outcomes = Vec::with_capacity(items.len());
        for (_, item) in items {
            let category_name = string(&item, "name")?;
            let preset_id = string(&item, "preset_id")?;
            let status = presets::sync_status(
                &preset_id,
                optional_string(&item, "jev_instructions").as_deref(),
                optional_string(&item, "preset_instructions").as_deref(),
                force,
            );
            if let (SyncStatus::Updated, Some(preset)) = (&status, presets::find(&preset_id)) {
                self.update_existing(
                    CONFIG,
                    &format!("{CATEGORY}{category_name}"),
                    vec![
                        ("jev_instructions", s(preset.instructions)),
                        ("preset_instructions", s(preset.instructions)),
                        ("updated_at", s(&timestamp(SystemTime::now())?)),
                    ],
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

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.get(CONFIG, &format!("{SETTING}{key}"))?
            .map(|item| string(&item, "value"))
            .transpose()
    }

    fn set_setting(&self, name: &str, value: &str) -> Result<()> {
        let mut item = key(CONFIG, &format!("{SETTING}{name}"));
        item.insert("value".into(), s(value));
        item.insert("updated_at".into(), s(&timestamp(SystemTime::now())?));
        self.put(item)
    }

    fn insert_log(&self, account: &Account, entry: &NewLogEntry) -> Result<()> {
        let now = SystemTime::now();
        let processed_at = timestamp(now)?;
        let mut item = key(
            &log_pk(&account.name),
            &format!("{processed_at}#{:010}", entry.message_uid),
        );
        item.insert("processed_at".into(), s(&processed_at));
        item.insert("message_uid".into(), n(entry.message_uid));
        put_optional(&mut item, "message_id_header", &entry.message_id_header);
        put_optional(&mut item, "matched_categories", &entry.matched_categories);
        put_optional(&mut item, "resolved_category", &entry.resolved_category);
        put_optional(&mut item, "moved_to_folder", &entry.moved_to_folder);
        item.insert("status".into(), s(&entry.status));
        put_optional(&mut item, "error_message", &entry.error_message);
        item.insert(
            "expires_at".into(),
            n(unix_time(now).as_secs() + LOG_RETENTION_SECS),
        );
        self.put(item)
    }

    fn list_recent_logs(&self, account: Option<&Account>, limit: i64) -> Result<Vec<LogEntry>> {
        // SQLite の LIMIT と同じく、負の値は無制限とみなす。
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let names = match account {
            Some(account) => vec![account.name.clone()],
            None => self
                .query(CONFIG, ACCOUNT, Order::Ascending, usize::MAX)?
                .iter()
                .map(|item| string(item, "name"))
                .collect::<Result<_>>()?,
        };

        let mut entries = Vec::new();
        for name in names {
            for item in self.query(&log_pk(&name), "", Order::Descending, limit)? {
                entries.push(to_log_entry(&name, &item)?);
            }
        }
        entries.sort_by(|a, b| b.processed_at.cmp(&a.processed_at));
        entries.truncate(limit);
        Ok(entries)
    }

    fn list_retries(&self, account: &Account) -> Result<Vec<RetryEntry>> {
        self.query(
            &state_pk(&account.name),
            RETRY,
            Order::Ascending,
            usize::MAX,
        )?
        .iter()
        .map(to_retry)
        .collect()
    }

    fn record_retry(
        &self,
        account: &Account,
        message_uid: u32,
        error: &str,
        now: i64,
    ) -> Result<RetryEntry> {
        let output = self
            .block_on(
                self.client
                    .update_item()
                    .table_name(&self.table)
                    .key("pk", s(&state_pk(&account.name)))
                    .key("sk", s(&retry_sk(message_uid)))
                    .update_expression(
                        "SET message_uid = :uid, \
                         attempts = if_not_exists(attempts, :zero) + :one, \
                         first_failed_at = if_not_exists(first_failed_at, :now), \
                         last_error = :error",
                    )
                    .expression_attribute_values(":uid", n(message_uid))
                    .expression_attribute_values(":zero", n(0))
                    .expression_attribute_values(":one", n(1))
                    .expression_attribute_values(":now", n(now))
                    .expression_attribute_values(":error", s(error))
                    .return_values(ReturnValue::AllNew)
                    .send(),
            )
            .map_err(dynamo_error)?;
        to_retry(&output.attributes.unwrap_or_default())
    }

    fn delete_retry(&self, account: &Account, message_uid: u32) -> Result<()> {
        self.delete(&state_pk(&account.name), &retry_sk(message_uid))?;
        Ok(())
    }

    fn delete_all_retries(&self, account: &Account) -> Result<()> {
        self.delete_matching(&state_pk(&account.name), RETRY)?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Order {
    Ascending,
    Descending,
}

pub(crate) fn new_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

fn state_pk(account_name: &str) -> String {
    format!("STATE#{account_name}")
}

fn log_pk(account_name: &str) -> String {
    format!("LOG#{account_name}")
}

/// 文字列順が UID の順と一致するよう、桁を揃える (u32 は最大 10 桁)。
fn retry_sk(message_uid: u32) -> String {
    format!("{RETRY}{message_uid:010}")
}

fn key(pk: &str, sk: &str) -> Item {
    HashMap::from([("pk".to_string(), s(pk)), ("sk".to_string(), s(sk))])
}

fn s(value: &str) -> AttributeValue {
    AttributeValue::S(value.to_string())
}

fn n(value: impl ToString) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

fn put_optional(item: &mut Item, name: &str, value: &Option<String>) {
    if let Some(value) = value {
        item.insert(name.to_string(), s(value));
    }
}

fn optional_string(item: &Item, name: &str) -> Option<String> {
    item.get(name).and_then(|v| v.as_s().ok()).cloned()
}

fn string(item: &Item, name: &str) -> Result<String> {
    optional_string(item, name).ok_or_else(|| invalid(name))
}

fn number<T: std::str::FromStr>(item: &Item, name: &str) -> Result<T> {
    item.get(name)
        .and_then(|v| v.as_n().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| invalid(name))
}

fn boolean(item: &Item, name: &str) -> Result<bool> {
    item.get(name)
        .and_then(|v| v.as_bool().ok())
        .copied()
        .ok_or_else(|| invalid(name))
}

fn list<'a>(item: &'a Item, name: &str) -> Result<&'a Vec<AttributeValue>> {
    item.get(name)
        .and_then(|v| v.as_l().ok())
        .ok_or_else(|| invalid(name))
}

fn invalid(name: &str) -> CoreError {
    CoreError::DynamoDb(format!("属性 '{name}' が無いか、形式が不正です"))
}

fn dynamo_error<E: std::error::Error>(error: E) -> CoreError {
    CoreError::DynamoDb(DisplayErrorContext(error).to_string())
}

fn to_category(item: &Item) -> Result<Category> {
    Ok(Category {
        id: 0,
        name: string(item, "name")?,
        rule_type: string(item, "rule_type")?,
        jev_instructions: optional_string(item, "jev_instructions"),
        target_folder: string(item, "target_folder")?,
        threshold: number(item, "threshold")?,
        priority: number(item, "priority")?,
        create_folder_if_missing: boolean(item, "create_folder_if_missing")?,
        enabled: boolean(item, "enabled")?,
        preset_id: optional_string(item, "preset_id"),
    })
}

fn to_retry(item: &Item) -> Result<RetryEntry> {
    Ok(RetryEntry {
        message_uid: number(item, "message_uid")?,
        attempts: number(item, "attempts")?,
        first_failed_at: number(item, "first_failed_at")?,
        last_error: string(item, "last_error")?,
    })
}

fn to_log_entry(account_name: &str, item: &Item) -> Result<LogEntry> {
    Ok(LogEntry {
        account_name: account_name.to_string(),
        message_uid: number(item, "message_uid")?,
        message_id_header: optional_string(item, "message_id_header"),
        matched_categories: optional_string(item, "matched_categories"),
        resolved_category: optional_string(item, "resolved_category"),
        moved_to_folder: optional_string(item, "moved_to_folder"),
        status: string(item, "status")?,
        error_message: optional_string(item, "error_message"),
        processed_at: string(item, "processed_at")?,
    })
}

fn unix_time(time: SystemTime) -> Duration {
    time.duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// SQLite 版と同じ `2026-01-02T03:04:05.678Z` 形式 (文字列順が時刻順になる)。
fn timestamp(time: SystemTime) -> Result<String> {
    let elapsed = unix_time(time);
    let seconds = DateTime::from_secs(elapsed.as_secs() as i64)
        .fmt(DateTimeFormat::DateTime)
        .map_err(|e| CoreError::DynamoDb(e.to_string()))?;
    Ok(format!(
        "{}.{:03}Z",
        seconds.trim_end_matches('Z'),
        elapsed.subsec_millis()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_contract;
    use aws_sdk_dynamodb::config::{Credentials, Region};
    use aws_sdk_dynamodb::types::{
        AttributeDefinition, BillingMode, KeySchemaElement, KeyType, ScalarAttributeType,
    };

    const LEASE: Duration = Duration::from_secs(60);

    /// DynamoDB Local に、テストごとに別のテーブルを作って接続する。
    fn local_store(table: &str) -> DynamoDbStore {
        let endpoint = std::env::var("DYNAMODB_TEST_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:8000".to_string());
        let config = aws_sdk_dynamodb::Config::builder()
            .behavior_version_latest()
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .endpoint_url(endpoint)
            .build();
        let nanos = unix_time(SystemTime::now()).as_nanos();
        let store = DynamoDbStore {
            client: Client::from_conf(config),
            table: format!("{table}-{nanos}"),
            runtime: new_runtime().unwrap(),
        };

        let mut request = store
            .client
            .create_table()
            .table_name(&store.table)
            .billing_mode(BillingMode::PayPerRequest);
        for (name, key_type) in [("pk", KeyType::Hash), ("sk", KeyType::Range)] {
            request = request
                .attribute_definitions(
                    AttributeDefinition::builder()
                        .attribute_name(name)
                        .attribute_type(ScalarAttributeType::S)
                        .build()
                        .unwrap(),
                )
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name(name)
                        .key_type(key_type)
                        .build()
                        .unwrap(),
                );
        }
        store.block_on(request.send()).unwrap();
        store
    }

    #[test]
    #[ignore = "DynamoDB Local が必要"]
    fn satisfies_store_contract() {
        store_contract::check_all(|name| Box::new(local_store(name)));
    }

    #[test]
    #[ignore = "DynamoDB Local が必要"]
    fn load_progress_fails_until_initialized() {
        let store = local_store("cursor");
        let account = store_contract::add_account(&store, "a");
        assert!(matches!(
            store.load_progress(&account),
            Err(CoreError::ProgressNotInitialized(name)) if name == "a"
        ));

        store
            .save_progress(&account, &ProcessedRanges::default(), 7)
            .unwrap();
        assert_eq!(
            store.load_progress(&account).unwrap(),
            ProcessedRanges::default()
        );
    }

    #[test]
    #[ignore = "DynamoDB Local が必要"]
    fn duplicate_account_is_rejected_without_overwriting() {
        let store = local_store("duplicate");
        let account = store_contract::add_account(&store, "a");
        let other = NewAccount {
            imap_host: "other.example.com".into(),
            ..store_contract::new_account("a")
        };
        assert!(matches!(
            store.insert_account(&other),
            Err(CoreError::AccountExists(_))
        ));
        assert_eq!(store.find_account("a").unwrap(), Some(account));
    }

    #[test]
    #[ignore = "DynamoDB Local が必要"]
    fn lock_is_exclusive_and_expires() {
        let store = local_store("lock");
        let first = store.acquire_lock(LEASE).unwrap();
        assert!(matches!(
            store.acquire_lock(LEASE),
            Err(CoreError::LockHeld)
        ));
        drop(first);

        // 期限切れのロックは奪える。元の持ち主が解放しても、奪った側のロックは残る。
        let stale = store.acquire_lock(LEASE).unwrap();
        store
            .update_existing(LOCK, LOCK, vec![("locked_until", n(1))])
            .unwrap();
        let taken = store.acquire_lock(LEASE).unwrap();
        drop(stale);
        assert!(matches!(
            store.acquire_lock(LEASE),
            Err(CoreError::LockHeld)
        ));
        drop(taken);
        store.acquire_lock(LEASE).unwrap();
    }

    #[test]
    #[ignore = "DynamoDB Local が必要"]
    fn logs_expire_after_the_retention_period() {
        let store = local_store("ttl");
        let account = store_contract::add_account(&store, "a");
        store
            .insert_log(&account, &store_contract::new_log(1))
            .unwrap();

        let items = store
            .query(&log_pk("a"), "", Order::Ascending, usize::MAX)
            .unwrap();
        let expires_at: u64 = number(&items[0], "expires_at").unwrap();
        let expected = unix_time(SystemTime::now()).as_secs() + LOG_RETENTION_SECS;
        assert!(expected.abs_diff(expires_at) < 60);
    }

    #[test]
    #[ignore = "DynamoDB Local が必要"]
    fn missing_table_is_reported_as_error() {
        let mut store = local_store("missing");
        store.table = "no-such-table".to_string();
        let error = store.list_categories().unwrap_err().to_string();
        assert!(error.contains("ResourceNotFound"), "{error}");
    }

    #[test]
    fn timestamp_always_has_milliseconds() {
        let at = |millis| timestamp(UNIX_EPOCH + Duration::from_millis(millis)).unwrap();
        assert_eq!(at(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(1_767_323_045_078), "2026-01-02T03:04:05.078Z");
    }

    #[test]
    fn retry_keys_sort_in_uid_order() {
        assert!(retry_sk(9) < retry_sk(10));
        assert!(retry_sk(999_999_999) < retry_sk(u32::MAX));
    }
}
