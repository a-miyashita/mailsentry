//! MailSentry 設定プログラム (CUI)。
//!
//! コマンド体系は docs/specs/05-config-tool-cli.md に準拠する。

mod backend;
mod scheduler;

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use mailsentry_core::jev_client::{
    ClassificationQuestion, EmailClassifier, EmailState, JevClassifier,
};
use mailsentry_core::models::{NewAccount, NewCategory};
use mailsentry_core::pipeline::RunOptions;
use mailsentry_core::provision::{self, Upsert};
use mailsentry_core::settings::JEV_API_KEY_SETTING;
use mailsentry_core::{pipeline, presets, CoreError, MailSentryPaths, Store};

use backend::Backend;

#[derive(Parser, Debug)]
#[command(name = "mailsentry-cli", version, about)]
struct Cli {
    /// 設定ディレクトリ (既定: ~/.mailsentry)
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,

    /// 設定と処理状態を、ローカルの SQLite ではなく、この名前の DynamoDB テーブルに
    /// 保存する (`aws` feature を有効にしてビルドした場合のみ)
    #[arg(
        long,
        global = true,
        env = "MAILSENTRY_DYNAMODB_TABLE",
        value_name = "TABLE"
    )]
    dynamodb_table: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// IMAP アカウントの管理
    Account {
        #[command(subcommand)]
        action: AccountAction,
    },
    /// 分類カテゴリの管理
    Category {
        #[command(subcommand)]
        action: CategoryAction,
    },
    /// Jev API キーの管理
    Jev {
        #[command(subcommand)]
        action: JevAction,
    },
    /// スケジューラ (タスクスケジューラ/cron) への登録
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// 振り分けを手動で1回実行する
    Run(RunArgs),
    /// 実行ログの管理
    Log {
        #[command(subcommand)]
        action: LogAction,
    },
}

#[derive(Subcommand, Debug)]
enum LogAction {
    /// 直近の実行ログを表示する
    Show(LogArgs),
}

#[derive(Subcommand, Debug)]
enum AccountAction {
    /// アカウントを追加する
    Add(AccountAddArgs),
    /// 登録済みアカウントを一覧表示する
    List,
    /// アカウントを、処理状態・分類ログとともに削除する
    Remove { name: String },
    /// 受信箱に今あるメールを、分類せずにすべて処理済みにする
    /// (以後に届いたメールだけを振り分けたい場合に、初回実行の前に使う)
    MarkProcessed {
        name: String,
        /// 既に処理状態が記録されていれば何もしない (構成管理ツールなどから
        /// 繰り返し実行しても、未処理の新着を処理済みにしないため)
        #[arg(long)]
        if_uninitialized: bool,
    },
    /// IMAP 接続確認
    Test { name: String },
}

#[derive(Args, Debug)]
struct AccountAddArgs {
    #[arg(long)]
    name: String,
    #[arg(long)]
    host: String,
    #[arg(long, default_value_t = 993)]
    port: u16,
    #[arg(long)]
    username: String,
    /// IMAP パスワード (省略時は対話的にマスク入力で受け取る。
    /// シェル履歴に残るため、対話入力の利用を推奨)
    #[arg(long)]
    password: Option<String>,
    /// IMAP パスワードを保存した SSM パラメータの名前 (DynamoDB を使う場合は必須)
    #[arg(long, value_name = "NAME", conflicts_with = "password")]
    password_parameter: Option<String>,
    #[arg(long, default_value = "INBOX")]
    source_folder: String,
    #[arg(long, default_value_t = true)]
    tls: bool,
    /// 既に登録済みなら、エラーにせず指定した内容に合わせる
    #[arg(long)]
    upsert: bool,
}

#[derive(Subcommand, Debug)]
enum CategoryAction {
    Add(CategoryAddArgs),
    List,
    /// 既存カテゴリの一部フィールドを変更する (指定した項目のみ更新)
    Edit(CategoryEditArgs),
    Remove {
        name: String,
    },
    /// 組み込みのプリセット (検証済みの判定基準つきテンプレート) の利用
    Preset {
        #[command(subcommand)]
        action: PresetAction,
    },
}

#[derive(Subcommand, Debug)]
enum PresetAction {
    /// 利用できるプリセットの一覧を表示する
    List,
    /// プリセットから新しいカテゴリを追加する
    Add(PresetAddArgs),
    /// プリセット由来のカテゴリの指示文を最新の文面へ更新する
    /// (自分で編集した指示文は `--force` を付けない限り上書きしない)
    Sync {
        /// 編集済みの指示文も含めて上書きする
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args, Debug)]
struct PresetAddArgs {
    /// プリセット ID (`category preset list` で確認)
    id: String,
    /// カテゴリ名 (既定: プリセット ID)
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    target_folder: Option<String>,
    #[arg(long)]
    threshold: Option<f64>,
    #[arg(long)]
    priority: Option<i64>,
    /// 既に登録済みなら、エラーにせず移動先・しきい値・優先順位を指定した内容
    /// (省略した項目は既定値) に合わせる。指示文は変えない
    #[arg(long)]
    upsert: bool,
}

#[derive(Args, Debug)]
struct CategoryAddArgs {
    #[arg(long)]
    name: String,
    #[arg(long)]
    target_folder: String,
    /// Jev に渡す判定基準の説明文
    #[arg(long)]
    instructions: String,
    #[arg(long, default_value_t = 0.5)]
    threshold: f64,
    /// 複数カテゴリがマッチした場合の優先順位 (小さいほど優先)
    #[arg(long, default_value_t = 100)]
    priority: i64,
    /// 既に登録済みなら、エラーにせず指定した内容に合わせる
    #[arg(long)]
    upsert: bool,
}

#[derive(Args, Debug)]
struct CategoryEditArgs {
    name: String,
    #[arg(long)]
    target_folder: Option<String>,
    #[arg(long)]
    instructions: Option<String>,
    #[arg(long)]
    threshold: Option<f64>,
    #[arg(long)]
    priority: Option<i64>,
    /// カテゴリを有効化する (`--disable` と同時指定不可)
    #[arg(long, conflicts_with = "disable")]
    enable: bool,
    /// カテゴリを無効化する (`--enable` と同時指定不可)
    #[arg(long, conflicts_with = "enable")]
    disable: bool,
}

#[derive(Subcommand, Debug)]
enum JevAction {
    /// API キーを設定する (省略時は対話的にマスク入力で受け取る)
    SetKey(SetKeyArgs),
    /// 設定済みの API キーをマスクして表示する
    ShowKey,
    /// サンプルテキストで疎通確認する
    Test,
}

#[derive(Args, Debug)]
struct SetKeyArgs {
    /// Jev API キー (省略時は対話的にマスク入力で受け取る。
    /// シェル履歴に残るため、対話入力の利用を推奨)
    #[arg(long)]
    key: Option<String>,
    /// Jev API キーを保存した SSM パラメータの名前 (DynamoDB を使う場合は必須)
    #[arg(long, value_name = "NAME", conflicts_with = "key")]
    key_parameter: Option<String>,
}

#[derive(Subcommand, Debug)]
enum ScheduleAction {
    /// スケジューラ (schtasks/crontab) へ登録する (既定で登録まで実行、確認あり)
    Install(ScheduleInstallArgs),
    /// 登録状況を表示する
    Status,
    /// 登録を解除する
    Uninstall,
}

#[derive(Args, Debug)]
struct ScheduleInstallArgs {
    /// 確認プロンプトをスキップして登録する
    #[arg(long)]
    yes: bool,
    /// 登録内容を表示するだけで、実際には登録しない
    #[arg(long)]
    print_only: bool,
    /// 実行間隔 (分)。省略時は既定値 (15分) を使用
    #[arg(long)]
    interval_minutes: Option<u32>,
    /// mailsentry-sorter 実行ファイルのパス (省略時は自身と同じディレクトリから自動検出)
    #[arg(long)]
    sorter_path: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct RunArgs {
    #[arg(long)]
    once: bool,
    #[arg(long)]
    account: Option<String>,
    #[arg(long)]
    dry_run: bool,
    /// 未処理メールのうち新しい方 (UID の大きい方) から N 件だけを処理する。
    /// dry-run 以外で指定した場合、繰り返し実行すると徐々に古い方へ遡っていく
    /// (前回処理済みの分は再判定しない)。
    #[arg(long)]
    limit: Option<usize>,
}

#[derive(Args, Debug)]
struct LogArgs {
    #[arg(long)]
    account: Option<String>,
    #[arg(long, default_value_t = 20)]
    limit: i64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let backend = match cli.dynamodb_table {
        Some(table) => Backend::dynamodb(table)?,
        None => Backend::local(match &cli.config_dir {
            Some(dir) => MailSentryPaths::with_root(dir),
            None => MailSentryPaths::resolve()?,
        })?,
    };

    match cli.command {
        Command::Account { action } => handle_account(&backend, action)?,
        Command::Category { action } => handle_category(backend.store(), action)?,
        Command::Jev { action } => handle_jev(&backend, action)?,
        Command::Schedule { action } => {
            let paths = backend
                .local_paths()
                .context("DynamoDB を使う場合、スケジューラへの登録には対応していません。")?;
            handle_schedule(paths, backend.store(), action)?
        }
        Command::Run(args) => handle_run(&backend, args)?,
        Command::Log { action } => match action {
            LogAction::Show(args) => handle_log(backend.store(), args)?,
        },
    }

    Ok(())
}

/// `--upsert` の結果を表す文言。
fn upsert_label(outcome: Upsert) -> &'static str {
    match outcome {
        Upsert::Created => "追加しました",
        Upsert::Updated => "指定した内容に合わせました",
    }
}

fn handle_account(backend: &Backend, action: AccountAction) -> Result<()> {
    let store = backend.store();
    match action {
        AccountAction::Add(args) => {
            let secret_ref =
                backend.secret_ref(args.password, args.password_parameter, "IMAP パスワード")?;
            let new = NewAccount {
                name: args.name,
                imap_host: args.host,
                imap_port: args.port,
                imap_use_tls: args.tls,
                username: args.username,
                secret_ref,
                source_folder: args.source_folder,
            };
            let outcome = if args.upsert {
                provision::upsert_account(store, &new)?
            } else {
                store.insert_account(&new)?;
                Upsert::Created
            };
            println!("アカウント '{}' を{}", new.name, upsert_label(outcome));
        }
        AccountAction::List => {
            let list = store.list_accounts()?;
            if list.is_empty() {
                println!("登録されているアカウントはありません。");
            }
            for a in list {
                println!(
                    "{:<20} {}:{} ({})  user={}  folder={}  enabled={}",
                    a.name,
                    a.imap_host,
                    a.imap_port,
                    if a.imap_use_tls { "TLS" } else { "plain" },
                    a.username,
                    a.source_folder,
                    a.enabled
                );
            }
        }
        AccountAction::Remove { name } => {
            let _lock = backend.acquire_lock()?;
            let Some(deleted_logs) = store.delete_account(&name)? else {
                bail!("アカウント '{name}' は見つかりませんでした");
            };
            println!("アカウント '{name}' を削除しました (分類ログ {deleted_logs} 件も削除)");
        }
        AccountAction::MarkProcessed {
            name,
            if_uninitialized,
        } => {
            let _lock = backend.acquire_lock()?;
            let account = store
                .find_account(&name)?
                .with_context(|| format!("アカウント '{name}' が見つかりません"))?;
            if if_uninitialized && account.uid_validity != 0 {
                println!("アカウント '{name}' の処理状態は記録済みのため、何もしませんでした");
                return Ok(());
            }
            let summary = pipeline::mark_all_processed(store, backend.secrets(), &account)?;
            println!(
                "アカウント '{name}' の未処理メール {} 件を処理済みにしました (再試行の取り消し {} 件)",
                summary.marked, summary.cleared_retries
            );
        }
        AccountAction::Test { name } => {
            let account = store
                .find_account(&name)?
                .with_context(|| format!("アカウント '{name}' が見つかりません"))?;
            let password = backend.secrets().resolve(&account.secret_ref)?;
            let imap_account = mailsentry_core::imap_client::ImapAccount {
                host: account.imap_host.clone(),
                port: account.imap_port,
                username: account.username.clone(),
                password,
            };
            println!(
                "{}:{} へ接続しています...",
                imap_account.host, imap_account.port
            );
            let mut imap_conn = mailsentry_core::imap_client::connect(&imap_account)
                .context("IMAP 接続に失敗しました")?;
            let folders = imap_conn
                .list_folders()
                .context("フォルダ一覧の取得に失敗しました")?;
            imap_conn.logout().context("ログアウトに失敗しました")?;

            println!(
                "接続に成功しました。フォルダ ({} 件): {}",
                folders.len(),
                folders.join(", ")
            );
        }
    }
    Ok(())
}

fn handle_category(store: &dyn Store, action: CategoryAction) -> Result<()> {
    match action {
        CategoryAction::Add(args) => {
            let new = NewCategory {
                name: args.name,
                jev_instructions: Some(args.instructions),
                target_folder: args.target_folder,
                threshold: args.threshold,
                priority: args.priority,
                create_folder_if_missing: true,
            };
            let outcome = if args.upsert {
                provision::upsert_category(store, &new)?
            } else {
                store.insert_category(&new)?;
                Upsert::Created
            };
            println!("カテゴリ '{}' を{}", new.name, upsert_label(outcome));
        }
        CategoryAction::List => {
            let list = store.list_categories()?;
            if list.is_empty() {
                println!("登録されているカテゴリはありません。");
            }
            for c in list {
                println!(
                    "{:<15} priority={:<4} threshold={:<4} folder={:<15} enabled={}",
                    c.name, c.priority, c.threshold, c.target_folder, c.enabled
                );
            }
        }
        CategoryAction::Edit(args) => {
            let patch = mailsentry_core::models::CategoryUpdate {
                jev_instructions: args.instructions,
                target_folder: args.target_folder,
                threshold: args.threshold,
                priority: args.priority,
                create_folder_if_missing: None,
            };
            let affected = store.update_category(&args.name, &patch)?;
            if affected == 0 {
                bail!("カテゴリ '{}' は見つかりませんでした", args.name);
            }
            if args.enable {
                store.set_category_enabled(&args.name, true)?;
            } else if args.disable {
                store.set_category_enabled(&args.name, false)?;
            }
            println!("カテゴリ '{}' を更新しました", args.name);
        }
        CategoryAction::Remove { name } => {
            let deleted = store.delete_category(&name)?;
            if deleted == 0 {
                bail!("カテゴリ '{name}' は見つかりませんでした");
            }
            println!("カテゴリ '{name}' を削除しました");
        }
        CategoryAction::Preset { action } => handle_preset(store, action)?,
    }
    Ok(())
}

fn handle_preset(store: &dyn Store, action: PresetAction) -> Result<()> {
    match action {
        PresetAction::List => {
            for p in presets::PRESETS {
                println!(
                    "{:<12} folder={:<10} threshold={:<4} priority={:<4} {}",
                    p.id,
                    p.default_target_folder,
                    p.default_threshold,
                    p.default_priority,
                    p.description
                );
            }
        }
        PresetAction::Add(args) => {
            let preset = presets::find(&args.id)
                .ok_or_else(|| CoreError::PresetNotFound(args.id.clone()))?;
            let name = args.name.clone().unwrap_or_else(|| preset.id.to_string());
            let overrides = presets::PresetOverrides {
                name: args.name,
                target_folder: args.target_folder,
                threshold: args.threshold,
                priority: args.priority,
            };
            let outcome = if args.upsert {
                provision::upsert_preset(store, preset, &overrides)?
            } else {
                store.add_preset(preset, &overrides)?;
                Upsert::Created
            };
            println!(
                "プリセット '{}' のカテゴリ '{name}' を{}",
                preset.id,
                upsert_label(outcome)
            );
        }
        PresetAction::Sync { force } => {
            let outcomes = store.sync_presets(force)?;
            if outcomes.is_empty() {
                println!("プリセット由来のカテゴリはありません。");
            }
            for o in outcomes {
                let label = match o.status {
                    presets::SyncStatus::UpToDate => "最新です",
                    presets::SyncStatus::Updated => "指示文を更新しました",
                    presets::SyncStatus::SkippedCustomized => {
                        "指示文を編集済みのためスキップしました (上書きするには --force)"
                    }
                    presets::SyncStatus::SkippedUnknownPreset => {
                        "組み込みプリセットに存在しないためスキップしました"
                    }
                };
                println!(
                    "{} (プリセット '{}'): {label}",
                    o.category_name, o.preset_id
                );
            }
        }
    }
    Ok(())
}

fn handle_jev(backend: &Backend, action: JevAction) -> Result<()> {
    let store = backend.store();
    match action {
        JevAction::SetKey(args) => {
            let secret_ref = backend.secret_ref(args.key, args.key_parameter, "Jev API キー")?;
            store.set_setting(JEV_API_KEY_SETTING, &secret_ref)?;
            println!("Jev API キーを保存しました");
        }
        JevAction::ShowKey => match store.get_setting(JEV_API_KEY_SETTING)? {
            Some(secret_ref) => {
                let key = backend.secrets().resolve(&secret_ref)?;
                println!("{}", mask(&key));
            }
            None => println!("Jev API キーは未設定です"),
        },
        JevAction::Test => {
            let secret_ref = store.get_setting(JEV_API_KEY_SETTING)?.context(
                "Jev API キーが未設定です。`mailsentry-cli jev set-key` で設定してください。",
            )?;
            let api_key = backend.secrets().resolve(&secret_ref)?;
            let classifier = JevClassifier::new(api_key);

            let state = EmailState {
                headers: "From: sender@example.com\r\nSubject: Free money now!!!\r\n".to_string(),
                body: "Click here to claim your prize immediately.".to_string(),
            };
            let questions = vec![ClassificationQuestion {
                category_name: "spam".to_string(),
                instructions: "Is this email unsolicited spam?".to_string(),
            }];

            println!("Jev にサンプルメールの分類をリクエストしています...");
            let answers = classifier
                .classify(&state, &questions)
                .context("Jev への疎通確認に失敗しました")?;
            for a in &answers {
                println!("  {}: probability={:.3}", a.category_name, a.probability);
            }
            println!("疎通確認に成功しました。");
        }
    }
    Ok(())
}

fn handle_schedule(
    paths: &MailSentryPaths,
    store: &dyn Store,
    action: ScheduleAction,
) -> Result<()> {
    match action {
        ScheduleAction::Install(args) => {
            let sorter_path = match args.sorter_path {
                Some(p) => p,
                None => scheduler::default_sorter_path()?,
            };
            let interval_minutes = match args.interval_minutes {
                Some(v) => v,
                None => store
                    .get_setting("poll_interval_minutes")?
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(scheduler::default_interval_minutes),
            };
            let log_path = paths.logs_dir().join("cron.log");

            // まず常に内容を表示する (実際の登録は行わない)。
            let preview = scheduler::install(
                &sorter_path,
                paths.root(),
                &log_path,
                interval_minutes,
                false,
            )?;
            println!("以下の内容で登録します:\n  {}", preview.description);

            if args.print_only {
                println!("(--print-only が指定されているため、実際の登録は行いません)");
                return Ok(());
            }
            if !args.yes && !scheduler::confirm("登録してよろしいですか?")? {
                println!("登録を中止しました。");
                return Ok(());
            }

            scheduler::install(
                &sorter_path,
                paths.root(),
                &log_path,
                interval_minutes,
                true,
            )?;
            println!("登録しました。");
        }
        ScheduleAction::Status => match scheduler::status()? {
            Some(content) => println!("登録済みです:\n{content}"),
            None => println!("登録されていません。"),
        },
        ScheduleAction::Uninstall => {
            if scheduler::uninstall()? {
                println!("登録を解除しました。");
            } else {
                println!("登録されていませんでした。");
            }
        }
    }
    Ok(())
}

fn handle_run(backend: &Backend, args: RunArgs) -> Result<()> {
    let store = backend.store();
    if !args.once {
        println!(
            "注: 常駐デーモンモードは提供していません。1回限りの実行 (--once 相当) を行います。"
        );
    }

    let _lock = backend.acquire_lock()?;

    let target_accounts = match &args.account {
        Some(name) => {
            let account = store
                .find_account(name)?
                .with_context(|| format!("アカウント '{name}' が見つかりません"))?;
            vec![account]
        }
        None => store.list_enabled_accounts()?,
    };
    if target_accounts.is_empty() {
        println!("処理対象の有効なアカウントがありません。");
        return Ok(());
    }

    let sorted_categories = store.list_enabled_categories()?;
    if sorted_categories.is_empty() {
        println!("有効なカテゴリが登録されていません。`mailsentry-cli category add` で追加してください。");
        return Ok(());
    }

    let jev_key_ref = store
        .get_setting(JEV_API_KEY_SETTING)?
        .context("Jev API キーが未設定です。`mailsentry-cli jev set-key` で設定してください。")?;
    let jev_api_key = backend.secrets().resolve(&jev_key_ref)?;
    let classifier = JevClassifier::new(jev_api_key);

    let summary = pipeline::run(
        store,
        backend.secrets(),
        &target_accounts,
        &sorted_categories,
        &classifier,
        RunOptions {
            dry_run: args.dry_run,
            limit: args.limit,
            stop_at: None,
        },
    );

    println!(
        "完了: 移動 {} 件 / 対象外 {} 件 / エラー {} 件",
        summary.moved, summary.skipped, summary.errors
    );

    if summary.errors > 0 {
        bail!("一部のメールの処理でエラーが発生しました (詳細は上記ログを参照)");
    }

    Ok(())
}

fn handle_log(store: &dyn Store, args: LogArgs) -> Result<()> {
    let account = match &args.account {
        Some(name) => Some(
            store
                .find_account(name)?
                .with_context(|| format!("アカウント '{name}' が見つかりません"))?,
        ),
        None => None,
    };
    let entries = store.list_recent_logs(account.as_ref(), args.limit)?;
    if entries.is_empty() {
        println!("ログはまだありません。");
    }
    for e in entries {
        println!(
            "[{}] account={} uid={} status={} category={:?} folder={:?}",
            e.processed_at,
            e.account_name,
            e.message_uid,
            e.status,
            e.resolved_category,
            e.moved_to_folder
        );
    }
    Ok(())
}

/// API キー等を画面表示する際、先頭・末尾数文字だけ残して隠す。
fn mask(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        "*".repeat(chars.len())
    } else {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}****{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_hides_middle_of_long_secret() {
        assert_eq!(mask("sk-abcdefghijklmnop"), "sk-a****mnop");
    }

    #[test]
    fn mask_fully_hides_short_secret() {
        assert_eq!(mask("short"), "*****");
    }
}
