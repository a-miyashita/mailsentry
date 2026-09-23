//! MailSentry 振り分けプログラム。
//!
//! スケジューラ (Windows タスクスケジューラ / Linux cron) から定期的に
//! 起動され、IMAP メールボックスを走査してカテゴリ別にフォルダへ振り分ける
//! (docs/specs/04-scheduling.md)。
//!
//! **現状 (Phase 1):** 設定ディレクトリの解決・DB 初期化・アカウント一覧取得
//! までを実装済み。IMAP 接続や Jev 分類、実際の振り分け処理は Phase 2〜4 で
//! 本クレートに実装する (docs/plans/01-mvp-implementation-plan.md)。

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use mailsentry_core::{accounts, db, MailSentryPaths};

#[derive(Parser, Debug)]
#[command(name = "mailsentry-sorter", version, about)]
struct Args {
    /// 設定ディレクトリ (既定: ~/.mailsentry)
    #[arg(long)]
    config_dir: Option<PathBuf>,
}

fn main() -> Result<()> {
    let args = Args::parse();

    let paths = match args.config_dir {
        Some(dir) => MailSentryPaths::with_root(dir),
        None => MailSentryPaths::resolve()?,
    };
    paths.ensure_created()?;

    let conn = db::open(&paths.db_path())?;
    let enabled_accounts = accounts::list_enabled(&conn)?;

    if enabled_accounts.is_empty() {
        eprintln!(
            "有効な IMAP アカウントが登録されていません。\
             `mailsentry-cli account add` で追加してください。"
        );
        return Ok(());
    }

    // TODO(Phase 2): IMAP 接続・未処理メール取得
    // TODO(Phase 3): Jev によるメール分類
    // TODO(Phase 4): しきい値判定・優先順位解決・IMAP MOVE・ログ記録・ロックファイル
    println!(
        "{} 件の有効なアカウントが設定されています。\
         振り分けロジックは Phase 2 以降で実装予定のため、今回は何も行いません。",
        enabled_accounts.len()
    );
    for account in &enabled_accounts {
        println!(
            "  - {} ({}:{})",
            account.name, account.imap_host, account.imap_port
        );
    }

    Ok(())
}
