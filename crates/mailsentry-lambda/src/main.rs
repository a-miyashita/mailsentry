//! MailSentry 振り分けプログラムの AWS Lambda 版 (docs/specs/09-lambda.md)。
//!
//! 呼び出し1回につき、有効な全アカウントの振り分けを1回行う。イベントの内容は
//! 使わない。

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _, Result};
use lambda_runtime::{service_fn, Error, LambdaEvent};
use mailsentry_core::jev_client::JevClassifier;
use mailsentry_core::pipeline::{self, PipelineSummary, RunOptions};
use mailsentry_core::settings::JEV_API_KEY_SETTING;
use mailsentry_core::{CoreError, DynamoDbStore, SecretResolver, SsmSecrets, Store};
use serde_json::{json, Value};

const TABLE_ENV: &str = "MAILSENTRY_DYNAMODB_TABLE";

/// 関数の制限時間のうち、最後の1通を終えるために残しておく時間。Jev が応答せず
/// 再試行した場合 (最大で約 90 秒) に備える。
const RESERVED_FOR_LAST_MESSAGE: Duration = Duration::from_secs(120);

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::result::Result<(), Error> {
    lambda_runtime::run(service_fn(handle)).await
}

async fn handle(event: LambdaEvent<Value>) -> std::result::Result<Value, Error> {
    let remaining = remaining_time(event.context.deadline, SystemTime::now());
    // 同期の処理 (IMAP・Jev・Store) は、非同期ランタイムのスレッドでは実行できない。
    let result = tokio::task::spawn_blocking(move || sort_mail(remaining)).await?;
    result.map_err(|e| {
        eprintln!("エラー: {e:#}");
        Error::from(format!("{e:#}"))
    })
}

fn sort_mail(remaining: Duration) -> Result<Value> {
    let started = Instant::now();
    let table =
        std::env::var(TABLE_ENV).with_context(|| format!("環境変数 {TABLE_ENV} が未設定です"))?;
    let store = DynamoDbStore::connect(table)?;
    let secrets = SsmSecrets::connect()?;

    // 制限時間で強制終了されるとロックを解放できない。残り時間より長く有効に
    // しておく必要はないので、その場合も次回の実行を妨げないようにする。
    let _lock = match store.acquire_lock(remaining) {
        Ok(lock) => lock,
        Err(CoreError::LockHeld) => {
            println!("既に別の振り分け処理が実行中のため、スキップしました。");
            return Ok(json!({ "status": "locked" }));
        }
        Err(e) => return Err(e.into()),
    };

    let options = RunOptions {
        stop_at: Some(started + time_for_sorting(remaining)),
        ..RunOptions::default()
    };
    let summary = run(&store, &secrets, options)?;
    let PipelineSummary {
        moved,
        skipped,
        errors,
    } = summary;
    println!("完了: 移動 {moved} 件 / 対象外 {skipped} 件 / エラー {errors} 件");
    if errors > 0 {
        // 呼び出しを失敗にして、Lambda のメトリクスで検知できるようにする。
        bail!("一部の処理でエラーが発生しました ({errors} 件)。詳細はログを参照してください");
    }
    Ok(json!({ "status": "ok", "moved": moved, "skipped": skipped }))
}

/// 設定が足りない場合は、何もせず成功したように見えないよう、エラーにする。
fn run(
    store: &dyn Store,
    secrets: &dyn SecretResolver,
    options: RunOptions,
) -> Result<PipelineSummary> {
    let accounts = store.list_enabled_accounts()?;
    if accounts.is_empty() {
        bail!("有効な IMAP アカウントが登録されていません");
    }
    let categories = store.list_enabled_categories()?;
    if categories.is_empty() {
        bail!("有効なカテゴリが登録されていません");
    }
    let key_ref = store
        .get_setting(JEV_API_KEY_SETTING)?
        .context("Jev API キーが未設定です")?;
    let classifier = JevClassifier::new(secrets.resolve(&key_ref)?);
    Ok(pipeline::run(
        store,
        secrets,
        &accounts,
        &categories,
        &classifier,
        options,
    ))
}

/// `deadline` は、関数が強制終了される時刻 (UNIX 時刻、ミリ秒)。
fn remaining_time(deadline: u64, now: SystemTime) -> Duration {
    (UNIX_EPOCH + Duration::from_millis(deadline))
        .duration_since(now)
        .unwrap_or_default()
}

/// 新しいメールの処理を始めてよい時間。制限時間が短くても、半分は処理に使う。
fn time_for_sorting(remaining: Duration) -> Duration {
    remaining
        .saturating_sub(RESERVED_FOR_LAST_MESSAGE)
        .max(remaining / 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mailsentry_core::models::{NewAccount, NewCategory};
    use mailsentry_core::SqliteStore;

    #[test]
    fn remaining_time_is_zero_after_the_deadline() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        assert_eq!(remaining_time(130_500, now), Duration::from_millis(30_500));
        assert_eq!(remaining_time(99_000, now), Duration::ZERO);
    }

    #[test]
    fn time_is_reserved_for_the_last_message() {
        let secs = Duration::from_secs;
        assert_eq!(time_for_sorting(secs(900)), secs(780));
        assert_eq!(time_for_sorting(secs(60)), secs(30));
    }

    struct NoSecrets;
    impl SecretResolver for NoSecrets {
        fn resolve(&self, _: &str) -> mailsentry_core::Result<String> {
            panic!("設定が足りないうちは、シークレットを読まない")
        }
    }

    #[test]
    fn incomplete_settings_are_errors() {
        let store = SqliteStore::open_in_memory().unwrap();
        let error = || {
            run(&store, &NoSecrets, RunOptions::default())
                .unwrap_err()
                .to_string()
        };
        assert!(error().contains("アカウント"));
        store
            .insert_account(&NewAccount {
                name: "a".into(),
                imap_host: "imap.example.com".into(),
                imap_port: 993,
                imap_use_tls: true,
                username: "user@example.com".into(),
                secret_ref: "/password".into(),
                source_folder: "INBOX".into(),
            })
            .unwrap();
        assert!(error().contains("カテゴリ"));
        store
            .insert_category(&NewCategory {
                name: "c".into(),
                jev_instructions: Some("i".into()),
                target_folder: "F".into(),
                threshold: 0.5,
                priority: 1,
                create_folder_if_missing: true,
            })
            .unwrap();
        assert!(error().contains("Jev API キー"));
    }
}
