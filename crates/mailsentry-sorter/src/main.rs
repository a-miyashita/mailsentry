//! MailSentry 振り分けプログラム。
//!
//! スケジューラ (Windows タスクスケジューラ / Linux cron) から定期的に
//! 起動され、IMAP メールボックスを走査してカテゴリ別にフォルダへ振り分ける
//! (docs/specs/04-scheduling.md)。処理本体は `mailsentry_core::pipeline` に
//! 実装されており、`mailsentry-cli run` とも共有している。

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use mailsentry_core::jev_client::JevClassifier;
use mailsentry_core::pipeline::RunOptions;
use mailsentry_core::secret::SecretBox;
use mailsentry_core::settings::JEV_API_KEY_SETTING;
use mailsentry_core::{lock, pipeline, CoreError, MailSentryPaths, SqliteStore, Store};

/// sysexits.h の `EX_TEMPFAIL` (一時的に処理不可) 相当。
const EXIT_LOCKED: i32 = 75;

#[derive(Parser, Debug)]
#[command(name = "mailsentry-sorter", version, about)]
struct Args {
    /// 設定ディレクトリ (既定: ~/.mailsentry)
    #[arg(long)]
    config_dir: Option<PathBuf>,
    /// 実際の移動を行わず、判定結果のみ表示する
    #[arg(long)]
    dry_run: bool,
    /// 未処理メールのうち新しい方 (UID の大きい方) から N 件だけを処理する。
    /// dry-run 以外で指定した場合、繰り返し実行すると徐々に古い方へ遡っていく
    /// (前回処理済みの分は再判定しない)。
    #[arg(long)]
    limit: Option<usize>,
}

fn main() -> Result<()> {
    let args = Args::parse();

    let paths = match &args.config_dir {
        Some(dir) => MailSentryPaths::with_root(dir),
        None => MailSentryPaths::resolve()?,
    };
    paths.ensure_created()?;

    // 多重起動防止 (docs/specs/04-scheduling.md #1)。
    let _lock = match lock::acquire(&paths.lock_path()) {
        Ok(guard) => guard,
        Err(CoreError::LockHeld) => {
            eprintln!("既に別のプロセスが実行中のため、多重起動を防止してスキップしました。");
            std::process::exit(EXIT_LOCKED);
        }
        Err(e) => return Err(e).context("ロックファイルの取得に失敗しました"),
    };

    let store = SqliteStore::open(&paths.db_path())?;
    let secret_box = SecretBox::load_or_create(&paths.secret_key_path())?;

    let target_accounts = store
        .list_enabled_accounts()
        .context("アカウント一覧の取得に失敗しました")?;
    if target_accounts.is_empty() {
        println!(
            "有効な IMAP アカウントが登録されていません。\
             `mailsentry-cli account add` で追加してください。"
        );
        return Ok(());
    }

    let sorted_categories = store
        .list_enabled_categories()
        .context("カテゴリ一覧の取得に失敗しました")?;
    if sorted_categories.is_empty() {
        println!(
            "有効なカテゴリが登録されていません。`mailsentry-cli category add` で追加してください。"
        );
        return Ok(());
    }

    let jev_key_encrypted = store
        .get_setting(JEV_API_KEY_SETTING)
        .context("Jev API キー設定の取得に失敗しました")?
        .context("Jev API キーが未設定です。`mailsentry-cli jev set-key` で設定してください。")?;
    let jev_api_key = secret_box.decrypt(&jev_key_encrypted)?;
    let classifier = JevClassifier::new(jev_api_key);

    let summary = pipeline::run(
        &store,
        &secret_box,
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
        anyhow::bail!("一部のメールの処理でエラーが発生しました (詳細は上記ログを参照)");
    }

    Ok(())
}
