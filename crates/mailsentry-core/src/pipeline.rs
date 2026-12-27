//! 振り分けパイプライン: IMAP から未処理メールを取得し、Jev で分類して
//! フォルダへ振り分ける一連の処理 (docs/specs/01-architecture.md #3、
//! docs/plans/01-mvp-implementation-plan.md Phase 4)。
//!
//! `mailsentry-sorter` (スケジューラからの定期実行) と `mailsentry-cli run`
//! (手動実行) の両方から共通で呼び出される。
//!
//! **UID 進捗の扱い:** メールは UID 昇順に処理し、1通終えるごとに
//! `accounts.last_uid` を進める (途中で強制終了しても処理済み分を失わない)。
//!
//! **失敗の扱い:** 1通の失敗で後続のメールを止めない。失敗したメールは
//! 再試行待ち (`message_retries`) に記録して先へ進み、次回の実行の最初に
//! 再試行する。ただし、次の場合は障害とみなしてそのアカウントの処理を打ち切る。
//!
//! - API キー不正・レート制限: どのメールでも失敗するため、すぐ打ち切る。
//!   そのメールは失敗回数に数えず、`last_uid` も進めない。
//! - 連続 [`MAX_CONSECUTIVE_FAILURES`] 件の失敗: Jev や IMAP の障害とみなす。
//!   再試行の時点で既にこの状態なら、新着は1通だけ試し、それも失敗すれば
//!   記録せずに終える (障害が長引いても再試行待ちを増やさないため)。

use std::io::{Read, Write};
use std::ops::ControlFlow;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::error::{CoreError, Result};
use crate::imap_client::{self, FetchedMessage, ImapAccount, ImapConnection, MailboxInfo};
use crate::jev_client::{ClassificationAnswer, ClassificationQuestion, EmailClassifier};
use crate::models::{Account, Category, NewLogEntry, RetryEntry};
use crate::secret::SecretBox;
use crate::sorting::{self, ResolvedCategory};
use crate::{accounts, log as mail_log, mime, retries};

/// これだけ連続で失敗したら、個々のメールではなくサービス側の障害とみなす。
const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// 再試行を諦める条件。回数と経過時間の両方を満たすまで続ける
/// (実行間隔が短くても、数時間程度の障害で諦めないようにするため)。
const MAX_ATTEMPTS: u32 = 5;
const MIN_RETRY_PERIOD_SECS: i64 = 24 * 60 * 60;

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
    let uid_validity_changed =
        account.uid_validity != 0 && account.uid_validity != mailbox.uid_validity as i64;
    let since_uid = if uid_validity_changed {
        eprintln!(
            "アカウント '{}': UIDVALIDITY が変化しました ({} -> {})。最初から再走査します。",
            account.name, account.uid_validity, mailbox.uid_validity
        );
        0
    } else {
        account.last_uid.max(0) as u32
    };

    let mut session = AccountSession {
        conn,
        imap_conn,
        account,
        uid_validity: mailbox.uid_validity as i64,
        ctx,
        summary: PipelineSummary::default(),
        consecutive_failures: 0,
    };

    if uid_validity_changed && !ctx.dry_run {
        retries::delete_all(conn, account.id)?;
    }
    session.save_progress(since_uid)?;

    if !uid_validity_changed && session.retry_failed_messages()?.is_break() {
        return Ok(session.summary);
    }
    session.process_new_messages(since_uid)?;
    Ok(session.summary)
}

/// 1通の処理結果。
enum Outcome {
    /// 移動、または対象外と判定した。
    Done,
    /// このメールの処理に失敗した。
    Failed(CoreError),
}

/// 1アカウント分の処理状態。
struct AccountSession<'a, T: Read + Write> {
    conn: &'a Connection,
    imap_conn: &'a mut ImapConnection<T>,
    account: &'a Account,
    uid_validity: i64,
    ctx: &'a ClassificationContext<'a>,
    summary: PipelineSummary,
    consecutive_failures: u32,
}

impl<T: Read + Write> AccountSession<'_, T> {
    /// 前回までに失敗したメールを再試行する。
    /// `Break` は、新着も処理せずこのアカウントを打ち切るべきことを表す。
    fn retry_failed_messages(&mut self) -> Result<ControlFlow<()>> {
        let pending = retries::list(self.conn, self.account.id)?;
        let uids: Vec<u32> = pending.iter().map(|r| r.message_uid).collect();
        let mut messages = self.imap_conn.fetch_uids(&uids)?;
        messages.sort_by_key(|m| m.uid);

        // ユーザーが移動・削除したメールは、再試行の必要がない。
        if !self.ctx.dry_run {
            for uid in uids {
                if !messages.iter().any(|m| m.uid == uid) {
                    retries::delete(self.conn, self.account.id, uid)?;
                }
            }
        }

        for message in &messages {
            if self.outage_suspected() {
                break;
            }
            match self.process_message(message)? {
                Outcome::Done => {
                    if !self.ctx.dry_run {
                        retries::delete(self.conn, self.account.id, message.uid)?;
                    }
                }
                Outcome::Failed(e) if affects_every_message(&e) => {
                    self.report_abort();
                    return Ok(ControlFlow::Break(()));
                }
                Outcome::Failed(e) => self.record_failure(message, &e)?,
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn process_new_messages(&mut self, since_uid: u32) -> Result<()> {
        let mut messages = self.imap_conn.fetch_since_uid(since_uid)?;
        messages.sort_by_key(|m| m.uid);

        println!(
            "アカウント '{}': {} 件の未処理メールを処理します。",
            self.account.name,
            messages.len()
        );

        for message in &messages {
            let probing = self.outage_suspected();
            if let Outcome::Failed(e) = self.process_message(message)? {
                if probing || affects_every_message(&e) {
                    self.report_abort();
                    return Ok(());
                }
                self.record_failure(message, &e)?;
            }
            self.save_progress(message.uid)?;

            if self.outage_suspected() {
                self.report_abort();
                return Ok(());
            }
        }
        Ok(())
    }

    /// 1通を分類し、必要なら移動して、結果をログに記録する。
    fn process_message(&mut self, message: &FetchedMessage) -> Result<Outcome> {
        let state = mime::to_email_state(&message.raw());
        let answers = match self.ctx.classifier.classify(&state, self.ctx.questions) {
            Ok(answers) => answers,
            Err(e) => return self.fail(message, None, "Jev 分類", e),
        };
        let resolved = sorting::resolve_category(self.ctx.categories, &answers);

        if self.ctx.dry_run {
            print_dry_run(message.uid, resolved.as_ref());
        } else if let Some(r) = &resolved {
            if let Err(e) = self.imap_conn.move_message(
                message.uid,
                &r.target_folder,
                r.create_folder_if_missing,
            ) {
                return self.fail(message, Some(&answers), "フォルダ移動", e);
            }
            println!(
                "  UID {}: '{}' (確率 {:.2}) -> '{}' へ移動しました",
                message.uid, r.category_name, r.probability, r.target_folder
            );
        }

        let status = if resolved.is_some() {
            self.summary.moved += 1;
            "moved"
        } else {
            self.summary.skipped += 1;
            "skipped"
        };
        self.record_log(message, Some(&answers), resolved.as_ref(), status, None)?;
        self.consecutive_failures = 0;
        Ok(Outcome::Done)
    }

    fn fail(
        &mut self,
        message: &FetchedMessage,
        answers: Option<&[ClassificationAnswer]>,
        step: &str,
        error: CoreError,
    ) -> Result<Outcome> {
        eprintln!(
            "アカウント '{}' UID {}: {step}に失敗しました: {error}",
            self.account.name, message.uid
        );
        self.record_log(message, answers, None, "error", Some(error.to_string()))?;
        self.summary.errors += 1;
        self.consecutive_failures += 1;
        Ok(Outcome::Failed(error))
    }

    /// 失敗を再試行待ちに記録する。上限に達したメールは諦め、受信箱に残す。
    fn record_failure(&self, message: &FetchedMessage, error: &CoreError) -> Result<()> {
        if self.ctx.dry_run {
            return Ok(());
        }
        let now = unix_now();
        let entry = retries::record_failure(
            self.conn,
            self.account.id,
            message.uid,
            &error.to_string(),
            now,
        )?;
        if should_give_up(&entry, now) {
            eprintln!(
                "アカウント '{}' UID {}: {} 回失敗したため再試行を終了します (メールは元のフォルダに残ります)。",
                self.account.name, message.uid, entry.attempts
            );
            retries::delete(self.conn, self.account.id, message.uid)?;
        }
        Ok(())
    }

    fn save_progress(&self, last_uid: u32) -> Result<()> {
        if self.ctx.dry_run {
            return Ok(());
        }
        accounts::update_last_uid(
            self.conn,
            self.account.id,
            last_uid as i64,
            self.uid_validity,
        )
    }

    fn outage_suspected(&self) -> bool {
        self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES
    }

    fn report_abort(&self) {
        eprintln!(
            "アカウント '{}': 障害の可能性があるため処理を中断しました。残りは次回の実行で処理します。",
            self.account.name
        );
    }

    fn record_log(
        &self,
        message: &FetchedMessage,
        answers: Option<&[ClassificationAnswer]>,
        resolved: Option<&ResolvedCategory>,
        status: &str,
        error_message: Option<String>,
    ) -> Result<()> {
        if self.ctx.dry_run {
            return Ok(());
        }
        let matched_categories = answers.map(|a| serde_json::to_string(a).unwrap_or_default());
        mail_log::insert(
            self.conn,
            &NewLogEntry {
                account_id: self.account.id,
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
}

/// メールの内容に関係なく、以降もすべて失敗するとわかっているエラーか。
fn affects_every_message(error: &CoreError) -> bool {
    matches!(error, CoreError::JevAuth | CoreError::JevRateLimited)
}

fn should_give_up(entry: &RetryEntry, now: i64) -> bool {
    entry.attempts >= MAX_ATTEMPTS && now - entry.first_failed_at >= MIN_RETRY_PERIOD_SECS
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::imap_client::test_support::{
        connect_plain, spawn_fake_server, spawn_fake_server_with,
    };
    use crate::jev_client::{EmailState, MockClassifier};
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

    /// 本文に "poison" を含むメールだけ失敗する分類器。
    struct PoisonClassifier;
    impl EmailClassifier for PoisonClassifier {
        fn classify(
            &self,
            state: &EmailState,
            _questions: &[ClassificationQuestion],
        ) -> Result<Vec<ClassificationAnswer>> {
            if state.body.contains("poison") {
                return Err(CoreError::Jev("HTTP 400".to_string()));
            }
            Ok(vec![ClassificationAnswer {
                category_name: "spam".to_string(),
                probability: 0.1,
            }])
        }
    }

    struct RateLimitedClassifier;
    impl EmailClassifier for RateLimitedClassifier {
        fn classify(
            &self,
            _state: &EmailState,
            _questions: &[ClassificationQuestion],
        ) -> Result<Vec<ClassificationAnswer>> {
            Err(CoreError::JevRateLimited)
        }
    }

    /// 現在の DB の状態から1回分の処理を行う (受信箱の内容は `inbox` で固定)。
    fn run_once(
        conn: &Connection,
        inbox: &[(u32, &str)],
        classifier: &dyn EmailClassifier,
    ) -> PipelineSummary {
        let account = accounts::find_by_name(conn, "test").unwrap().unwrap();
        let addr = spawn_fake_server_with(inbox);
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();
        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let context = ctx(&categories, &questions, classifier, false);
        process_selected_account(conn, &mut imap_conn, mailbox, &account, &context).unwrap()
    }

    fn last_uid(conn: &Connection) -> i64 {
        let account = accounts::find_by_name(conn, "test").unwrap().unwrap();
        account.last_uid
    }

    fn pending_uids(conn: &Connection, account: &Account) -> Vec<u32> {
        let pending = retries::list(conn, account.id).unwrap();
        pending.iter().map(|r| r.message_uid).collect()
    }

    #[test]
    fn one_failing_message_does_not_block_the_rest() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);
        let inbox = [(2, "ok"), (3, "poison"), (4, "ok"), (5, "ok")];

        let summary = run_once(&conn, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (3, 1));
        assert_eq!(last_uid(&conn), 5);
        assert_eq!(pending_uids(&conn, &account), vec![3]);

        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        let failed = logs.iter().find(|l| l.message_uid == 3).unwrap();
        assert_eq!(failed.status, "error");
        assert!(failed.error_message.is_some());

        // 次回は失敗分だけを再試行し、処理済みのメールは分類し直さない。
        let summary = run_once(&conn, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (0, 1));
        assert_eq!(retries::list(&conn, account.id).unwrap()[0].attempts, 2);
    }

    #[test]
    fn retry_that_succeeds_is_removed_from_pending() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);
        run_once(&conn, &[(2, "poison"), (3, "ok")], &PoisonClassifier);
        assert_eq!(pending_uids(&conn, &account), vec![2]);

        let recovered = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let summary = run_once(&conn, &[(2, "poison"), (3, "ok")], &recovered);
        assert_eq!((summary.moved, summary.errors), (1, 0));
        assert!(pending_uids(&conn, &account).is_empty());
    }

    #[test]
    fn retry_is_dropped_when_message_left_the_folder() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);
        run_once(&conn, &[(2, "poison"), (3, "ok")], &PoisonClassifier);

        let summary = run_once(&conn, &[(3, "ok")], &PoisonClassifier);
        assert_eq!(summary.errors, 0);
        assert!(pending_uids(&conn, &account).is_empty());
    }

    #[test]
    fn long_outage_does_not_pile_up_pending_messages_and_recovers() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);
        let inbox: Vec<(u32, &str)> = (2..12).map(|uid| (uid, "ok")).collect();

        // 3件連続の失敗で打ち切る。
        assert_eq!(run_once(&conn, &inbox, &ErroringClassifier).errors, 3);
        assert_eq!(pending_uids(&conn, &account), vec![2, 3, 4]);

        // 障害が続く間は、再試行3件と新着1件を試すだけで先へ進まない。
        for _ in 0..3 {
            assert_eq!(run_once(&conn, &inbox, &ErroringClassifier).errors, 4);
            assert_eq!(pending_uids(&conn, &account), vec![2, 3, 4]);
            assert_eq!(last_uid(&conn), 4);
        }

        // 復旧したら全件処理される。
        let summary = run_once(&conn, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (10, 0));
        assert_eq!(last_uid(&conn), 11);
        assert!(pending_uids(&conn, &account).is_empty());
    }

    #[test]
    fn new_mail_is_processed_even_when_three_pending_messages_keep_failing() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);
        let mut inbox = vec![(2, "poison"), (3, "poison"), (4, "poison")];
        run_once(&conn, &inbox, &PoisonClassifier);

        inbox.extend([(5, "ok"), (6, "ok")]);
        let summary = run_once(&conn, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (2, 3));
        assert_eq!(last_uid(&conn), 6);
        assert_eq!(pending_uids(&conn, &account), vec![2, 3, 4]);
    }

    #[test]
    fn rate_limit_stops_immediately_without_counting_as_failure() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let summary = run_once(&conn, &[(2, "a"), (3, "b")], &RateLimitedClassifier);
        assert_eq!(summary.errors, 1);
        assert_eq!(last_uid(&conn), 0);
        assert!(pending_uids(&conn, &account).is_empty());
    }

    #[test]
    fn gives_up_only_after_enough_attempts_and_time() {
        let entry = |attempts| RetryEntry {
            message_uid: 1,
            attempts,
            first_failed_at: 1_000,
            last_error: String::new(),
        };
        let day_later = 1_000 + MIN_RETRY_PERIOD_SECS;
        assert!(!should_give_up(&entry(MAX_ATTEMPTS), day_later - 1));
        assert!(!should_give_up(&entry(MAX_ATTEMPTS - 1), day_later));
        assert!(should_give_up(&entry(MAX_ATTEMPTS), day_later));
    }

    #[test]
    fn exhausted_message_is_no_longer_retried() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 2);
        for _ in 1..MAX_ATTEMPTS {
            retries::record_failure(&conn, account.id, 2, "old", 0).unwrap();
        }

        let inbox = [(2, "poison")];
        assert_eq!(run_once(&conn, &inbox, &PoisonClassifier).errors, 1);
        assert!(pending_uids(&conn, &account).is_empty());
        assert_eq!(run_once(&conn, &inbox, &PoisonClassifier).errors, 0);
    }

    #[test]
    fn uid_validity_change_discards_pending_retries() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);
        // fake サーバーの UIDVALIDITY は 42。
        accounts::update_last_uid(&conn, account.id, 9, 41).unwrap();
        retries::record_failure(&conn, account.id, 9, "old", 0).unwrap();

        let summary = run_once(&conn, &[(2, "ok")], &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (1, 0));
        assert_eq!(last_uid(&conn), 2);
        assert!(pending_uids(&conn, &account).is_empty());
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
