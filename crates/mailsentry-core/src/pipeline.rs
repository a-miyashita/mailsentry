//! 振り分けパイプライン: IMAP から未処理メールを取得し、Jev で分類して
//! フォルダへ振り分ける一連の処理 (docs/specs/01-architecture.md #3、
//! docs/plans/01-mvp-implementation-plan.md Phase 4)。
//!
//! `mailsentry-sorter` (スケジューラからの定期実行) と `mailsentry-cli run`
//! (手動実行) の両方から共通で呼び出される。
//!
//! **UID 進捗の扱い:** メールは UID 昇順に処理し、`accounts.last_uid` は
//! 「連続して成功 (moved/skipped) した」末尾の UID まで進める。分類/移動で
//! エラーが起きた時点でそのアカウントの処理を打ち切ることで、エラーになった
//! メールを失わず次回実行時に再試行できるようにしている。一方で、既に
//! `skipped` と判定した (マッチするカテゴリが無かった) メールは、そこより後で
//! エラーが起きない限り再度 Jev に問い合わせない。

use std::io::{Read, Write};

use rusqlite::Connection;

use crate::error::Result;
use crate::imap_client::{self, FetchedMessage, ImapAccount, ImapConnection, MailboxInfo};
use crate::jev_client::{
    ClassificationAnswer, ClassificationQuestion, EmailClassifier, EmailState,
};
use crate::models::{Account, Category, NewLogEntry};
use crate::secret::SecretBox;
use crate::sorting::{self, ResolvedCategory};
use crate::{accounts, log as mail_log};

/// 1回の実行 (`run`) 全体の集計。
#[derive(Debug, Default, Clone, Copy)]
pub struct PipelineSummary {
    pub moved: usize,
    pub skipped: usize,
    pub errors: usize,
}

impl PipelineSummary {
    fn merge(&mut self, other: PipelineSummary) {
        self.moved += other.moved;
        self.skipped += other.skipped;
        self.errors += other.errors;
    }
}

/// アカウント間で共通の、分類・振り分けに必要なコンテキストをまとめたもの
/// (引数の数を抑えるため)。
pub struct ClassificationContext<'a> {
    pub categories: &'a [Category],
    pub questions: &'a [ClassificationQuestion],
    pub classifier: &'a dyn EmailClassifier,
    pub dry_run: bool,
}

/// 有効なカテゴリから Jev への質問リストを組み立てる
/// (`jev_instructions` が設定されていないカテゴリは対象外とする)。
pub fn build_questions(categories: &[Category]) -> Vec<ClassificationQuestion> {
    categories
        .iter()
        .filter_map(|c| {
            c.jev_instructions
                .clone()
                .map(|instructions| ClassificationQuestion {
                    category_name: c.name.clone(),
                    instructions,
                })
        })
        .collect()
}

/// 複数アカウントを順に処理する。1アカウントでの失敗は他アカウントの処理を
/// 妨げない (エラーはログ出力のうえ summary に集計される)。
pub fn run(
    conn: &Connection,
    secret_box: &SecretBox,
    target_accounts: &[Account],
    categories: &[Category],
    classifier: &dyn EmailClassifier,
    dry_run: bool,
) -> PipelineSummary {
    let questions = build_questions(categories);
    let ctx = ClassificationContext {
        categories,
        questions: &questions,
        classifier,
        dry_run,
    };
    let mut summary = PipelineSummary::default();

    for account in target_accounts {
        match process_account(conn, secret_box, account, &ctx) {
            Ok(account_summary) => summary.merge(account_summary),
            Err(e) => {
                eprintln!(
                    "アカウント '{}' の処理中にエラーが発生しました: {e}",
                    account.name
                );
                summary.errors += 1;
            }
        }
    }

    summary
}

fn process_account(
    conn: &Connection,
    secret_box: &SecretBox,
    account: &Account,
    ctx: &ClassificationContext<'_>,
) -> Result<PipelineSummary> {
    let password = secret_box.decrypt(&account.secret_ref)?;
    let imap_account = ImapAccount {
        host: account.imap_host.clone(),
        port: account.imap_port,
        username: account.username.clone(),
        password,
    };

    let mut imap_conn = imap_client::connect(&imap_account)?;
    let mailbox = imap_conn.select(&account.source_folder)?;

    let summary = process_selected_account(conn, &mut imap_conn, mailbox, account, ctx)?;

    imap_conn.logout()?;
    Ok(summary)
}

/// フォルダ選択済みの IMAP セッションに対して、未処理メールの取得〜分類〜
/// 振り分け〜ログ記録までを行う。ストリーム型 `T` を汎用化してあるのは、
/// テストで TLS を介さない fake サーバー接続を使えるようにするため
/// (`crate::imap_client::test_support` 参照)。
pub(crate) fn process_selected_account<T: Read + Write>(
    conn: &Connection,
    imap_conn: &mut ImapConnection<T>,
    mailbox: MailboxInfo,
    account: &Account,
    ctx: &ClassificationContext<'_>,
) -> Result<PipelineSummary> {
    let since_uid =
        if account.uid_validity != 0 && account.uid_validity != mailbox.uid_validity as i64 {
            eprintln!(
                "アカウント '{}': UIDVALIDITY が変化しました ({} -> {})。最初から再走査します。",
                account.name, account.uid_validity, mailbox.uid_validity
            );
            0
        } else {
            account.last_uid.max(0) as u32
        };

    let mut messages = imap_conn.fetch_since_uid(since_uid)?;
    messages.sort_by_key(|m| m.uid);

    println!(
        "アカウント '{}': {} 件の未処理メールを処理します。",
        account.name,
        messages.len()
    );

    let mut summary = PipelineSummary::default();
    let mut high_water_uid = since_uid;

    for message in &messages {
        let state = EmailState {
            headers: message.header.clone(),
            body: message.body.clone(),
        };

        let answers = match ctx.classifier.classify(&state, ctx.questions) {
            Ok(answers) => answers,
            Err(e) => {
                eprintln!(
                    "アカウント '{}' UID {}: Jev 分類に失敗しました: {e}",
                    account.name, message.uid
                );
                if !ctx.dry_run {
                    record_log(
                        conn,
                        account.id,
                        message,
                        None,
                        None,
                        "error",
                        Some(e.to_string()),
                    )?;
                }
                summary.errors += 1;
                break;
            }
        };

        let resolved = sorting::resolve_category(ctx.categories, &answers);

        if ctx.dry_run {
            print_dry_run(message.uid, resolved.as_ref());
            match resolved {
                Some(_) => summary.moved += 1,
                None => summary.skipped += 1,
            }
            high_water_uid = message.uid;
            continue;
        }

        match &resolved {
            Some(r) => {
                if let Err(e) = imap_conn.move_message(
                    message.uid,
                    &r.target_folder,
                    r.create_folder_if_missing,
                ) {
                    eprintln!(
                        "アカウント '{}' UID {}: フォルダ移動に失敗しました: {e}",
                        account.name, message.uid
                    );
                    record_log(
                        conn,
                        account.id,
                        message,
                        Some(&answers),
                        None,
                        "error",
                        Some(e.to_string()),
                    )?;
                    summary.errors += 1;
                    break;
                }
                println!(
                    "  UID {}: '{}' (確率 {:.2}) -> '{}' へ移動しました",
                    message.uid, r.category_name, r.probability, r.target_folder
                );
                record_log(
                    conn,
                    account.id,
                    message,
                    Some(&answers),
                    Some(r),
                    "moved",
                    None,
                )?;
                summary.moved += 1;
            }
            None => {
                record_log(
                    conn,
                    account.id,
                    message,
                    Some(&answers),
                    None,
                    "skipped",
                    None,
                )?;
                summary.skipped += 1;
            }
        }

        high_water_uid = message.uid;
    }

    if !ctx.dry_run {
        accounts::update_last_uid(
            conn,
            account.id,
            high_water_uid as i64,
            mailbox.uid_validity as i64,
        )?;
    }

    Ok(summary)
}

fn print_dry_run(uid: u32, resolved: Option<&ResolvedCategory>) {
    match resolved {
        Some(r) => println!(
            "  [dry-run] UID {uid}: '{}' に一致 (確率 {:.2}) -> '{}' へ移動予定",
            r.category_name, r.probability, r.target_folder
        ),
        None => println!("  [dry-run] UID {uid}: 一致するカテゴリなし (振り分けなし)"),
    }
}

fn record_log(
    conn: &Connection,
    account_id: i64,
    message: &FetchedMessage,
    answers: Option<&[ClassificationAnswer]>,
    resolved: Option<&ResolvedCategory>,
    status: &str,
    error_message: Option<String>,
) -> Result<()> {
    let matched_categories = answers.map(|a| serde_json::to_string(a).unwrap_or_default());
    mail_log::insert(
        conn,
        &NewLogEntry {
            account_id,
            message_uid: message.uid as i64,
            message_id_header: message.message_id.clone(),
            matched_categories,
            resolved_category: resolved.map(|r| r.category_name.clone()),
            moved_to_folder: resolved.map(|r| r.target_folder.clone()),
            status: status.to_string(),
            error_message,
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::error::CoreError;
    use crate::imap_client::test_support::{connect_plain, spawn_fake_server};
    use crate::jev_client::MockClassifier;
    use crate::models::NewAccount;

    /// 常にエラーを返すテスト専用の分類器 (Jev 側の障害をシミュレートする)。
    struct ErroringClassifier;
    impl EmailClassifier for ErroringClassifier {
        fn classify(
            &self,
            _state: &EmailState,
            _questions: &[ClassificationQuestion],
        ) -> Result<Vec<ClassificationAnswer>> {
            Err(CoreError::Jev("simulated failure".to_string()))
        }
    }

    fn seed_account(conn: &Connection, last_uid: i64) -> Account {
        accounts::insert(
            conn,
            &NewAccount {
                name: "test".to_string(),
                imap_host: "imap.example.com".to_string(),
                imap_port: 993,
                imap_use_tls: true,
                username: "user@example.com".to_string(),
                secret_ref: "unused-in-tests".to_string(),
                source_folder: "INBOX".to_string(),
            },
        )
        .unwrap();
        if last_uid != 0 {
            let id = accounts::find_by_name(conn, "test").unwrap().unwrap().id;
            accounts::update_last_uid(conn, id, last_uid, 0).unwrap();
        }
        accounts::find_by_name(conn, "test").unwrap().unwrap()
    }

    fn spam_category(threshold: f64) -> Category {
        Category {
            id: 0,
            name: "spam".to_string(),
            rule_type: "jev_classification".to_string(),
            jev_instructions: Some("Is this spam?".to_string()),
            target_folder: "Junk".to_string(),
            threshold,
            priority: 0,
            create_folder_if_missing: false,
            enabled: true,
        }
    }

    fn ctx<'a>(
        categories: &'a [Category],
        questions: &'a [ClassificationQuestion],
        classifier: &'a dyn EmailClassifier,
        dry_run: bool,
    ) -> ClassificationContext<'a> {
        ClassificationContext {
            categories,
            questions,
            classifier,
            dry_run,
        }
    }

    #[test]
    fn moves_matching_message_and_records_log_and_advances_last_uid() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server();
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let context = ctx(&categories, &questions, &classifier, false);

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.moved, 1);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.errors, 0);

        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].status, "moved");
        assert_eq!(logs[0].resolved_category.as_deref(), Some("spam"));
        assert_eq!(logs[0].moved_to_folder.as_deref(), Some("Junk"));

        // fake サーバーは常に UID 2 を返す。last_uid がそこまで進んでいること。
        let updated = accounts::find_by_name(&conn, "test").unwrap().unwrap();
        assert_eq!(updated.last_uid, 2);
    }

    #[test]
    fn skips_message_below_threshold_but_still_advances_last_uid() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server();
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.1,
        }]);
        let context = ctx(&categories, &questions, &classifier, false);

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.moved, 0);
        assert_eq!(summary.skipped, 1);

        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        assert_eq!(logs[0].status, "skipped");
        assert!(logs[0].moved_to_folder.is_none());

        let updated = accounts::find_by_name(&conn, "test").unwrap().unwrap();
        assert_eq!(updated.last_uid, 2);
    }

    #[test]
    fn dry_run_does_not_write_log_or_advance_last_uid() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server();
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let context = ctx(&categories, &questions, &classifier, true); // dry_run

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.moved, 1);
        assert!(mail_log::list_recent(&conn, Some(account.id), 10)
            .unwrap()
            .is_empty());

        let unchanged = accounts::find_by_name(&conn, "test").unwrap().unwrap();
        assert_eq!(unchanged.last_uid, 0);
    }

    #[test]
    fn classify_error_is_logged_and_stops_before_advancing_past_it() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server();
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = ErroringClassifier;
        let context = ctx(&categories, &questions, &classifier, false);

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.errors, 1);
        assert_eq!(summary.moved, 0);

        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        assert_eq!(logs[0].status, "error");
        assert!(logs[0].error_message.is_some());

        // エラーになったメールより先へは last_uid を進めない (次回再試行するため)。
        let unchanged = accounts::find_by_name(&conn, "test").unwrap().unwrap();
        assert_eq!(unchanged.last_uid, 0);
    }

    #[test]
    fn already_processed_uid_is_not_refetched() {
        let conn = db::open_in_memory().unwrap();
        // fake サーバーは常に UID 2 のメールを返すため、last_uid=2 (処理済み)
        // にしておけば、client 側の安全フィルタにより新規メール0件になる。
        let account = seed_account(&conn, 2);

        let addr = spawn_fake_server();
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![]);
        let context = ctx(&categories, &questions, &classifier, false);

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.moved, 0);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.errors, 0);
        assert!(mail_log::list_recent(&conn, Some(account.id), 10)
            .unwrap()
            .is_empty());
    }
}
