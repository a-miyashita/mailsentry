//! 振り分けパイプライン: IMAP から未処理メールを取得し、Jev で分類して
//! フォルダへ振り分ける一連の処理 (docs/specs/01-architecture.md #3、
//! docs/plans/01-mvp-implementation-plan.md Phase 4)。
//!
//! `mailsentry-sorter` (スケジューラからの定期実行) と `mailsentry-cli run`
//! (手動実行) の両方から共通で呼び出される。
//!
//! **UID 進捗の扱い (`--limit` 未指定時):** メールは UID 昇順に処理し、
//! `accounts.last_uid` は「連続して成功 (moved/skipped) した」末尾の UID
//! まで進める。分類/移動でエラーが起きた時点でそのアカウントの処理を
//! 打ち切ることで、エラーになったメールを失わず次回実行時に再試行できる
//! ようにしている。
//!
//! **`--limit N` 指定時の挙動:** 未処理メールのうち UID が大きい方 (新しい方)
//! から N 件だけを処理する。dry-run では単に「次に処理される N 件」を表示する
//! だけで状態は変えないが、実際の振り分けでは繰り返し実行すると徐々に
//! 古い方へ遡っていくよう、2つの値を `accounts` に永続化する。
//!
//! - `scan_window_top_uid`: 今回のバックワード走査を開始した時点での
//!   最上位 UID。走査が完了するまで不変。
//! - `scan_ceiling_uid`: 次に処理すべき範囲の上限 (呼び出しのたびに縮む)。
//!
//! 境界 (`scan_ceiling_uid`) より上は既に処理済みなので、次回はその境界以下
//! から改めて新しい方 N 件を選ぶ。境界が `last_uid` まで下がりきったら
//! (=残っていた候補を全て処理し終えたら)、`last_uid` を `scan_window_top_uid`
//! (今回の走査を開始した時点での最上位 UID。**境界の値ではない**、そこまで
//! しか進めないと途中で処理済みになった新しいメールを未処理扱いに戻して
//! しまう) まで一気に進め、両方の値をクリアする (通常の昇順走査と合流する)。
//! UIDVALIDITY が変化した場合は、両方とも無効化して新しい UID 体系で
//! 最初から数え直す。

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
    /// 指定時は、未処理メールのうち新しい方 (UID の大きい方) から
    /// この件数だけを対象にする。`None` なら未処理メール全件を昇順で処理する。
    pub limit: Option<usize>,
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
#[allow(clippy::too_many_arguments)]
pub fn run(
    conn: &Connection,
    secret_box: &SecretBox,
    target_accounts: &[Account],
    categories: &[Category],
    classifier: &dyn EmailClassifier,
    dry_run: bool,
    limit: Option<usize>,
) -> PipelineSummary {
    let questions = build_questions(categories);
    let ctx = ClassificationContext {
        categories,
        questions: &questions,
        classifier,
        dry_run,
        limit,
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
    if uid_validity_changed {
        eprintln!(
            "アカウント '{}': UIDVALIDITY が変化しました ({} -> {})。最初から再走査します。",
            account.name, account.uid_validity, mailbox.uid_validity
        );
    }
    let since_uid = if uid_validity_changed {
        0
    } else {
        account.last_uid.max(0) as u32
    };

    let mut messages = imap_conn.fetch_since_uid(since_uid)?;
    messages.sort_by_key(|m| m.uid);

    match ctx.limit {
        Some(limit) => process_limited_batch(
            conn,
            imap_conn,
            mailbox,
            account,
            ctx,
            &messages,
            since_uid,
            uid_validity_changed,
            limit,
        ),
        None => process_all_ascending(conn, imap_conn, mailbox, account, ctx, &messages, since_uid),
    }
}

/// `--limit` 未指定時の既定動作: 未処理メール全件を UID 昇順に処理し、
/// `last_uid` を連続成功分まで進める。
fn process_all_ascending<T: Read + Write>(
    conn: &Connection,
    imap_conn: &mut ImapConnection<T>,
    mailbox: MailboxInfo,
    account: &Account,
    ctx: &ClassificationContext<'_>,
    messages: &[FetchedMessage],
    since_uid: u32,
) -> Result<PipelineSummary> {
    println!(
        "アカウント '{}': {} 件の未処理メールを処理します。",
        account.name,
        messages.len()
    );

    let mut summary = PipelineSummary::default();
    let mut high_water_uid = since_uid;

    for message in messages {
        match handle_message(conn, imap_conn, account, ctx, message)? {
            MessageOutcome::Moved => {
                summary.moved += 1;
                high_water_uid = message.uid;
            }
            MessageOutcome::Skipped => {
                summary.skipped += 1;
                high_water_uid = message.uid;
            }
            MessageOutcome::Error => {
                summary.errors += 1;
                break;
            }
        }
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

/// `--limit N` 指定時の動作: 未処理メールのうち新しい方 (UID 降順) から N 件を
/// 処理する。モジュール冒頭のドキュメント参照。
#[allow(clippy::too_many_arguments)]
fn process_limited_batch<T: Read + Write>(
    conn: &Connection,
    imap_conn: &mut ImapConnection<T>,
    mailbox: MailboxInfo,
    account: &Account,
    ctx: &ClassificationContext<'_>,
    messages: &[FetchedMessage],
    since_uid: u32,
    uid_validity_changed: bool,
    limit: usize,
) -> Result<PipelineSummary> {
    // 進行中のバックワード走査があるか判定する。UIDVALIDITY が変わった場合や、
    // 走査開始時の最上位 UID が既に last_uid 以下になっている場合は無効
    // (=まだ何も遡っていない、または前回の走査が完了済み) として扱う。
    let in_progress = !uid_validity_changed && account.scan_window_top_uid > since_uid as i64;

    // window_top: 今回の走査全体を通じて固定される最上位 UID。
    // ceiling: 次に処理すべき範囲の上限 (今回の呼び出しで使う値)。
    // 走査が新規なら、現在フェッチできた中の最大 UID を window_top として
    // 採用する (=これが「今回の走査で対象にする範囲」の上端になる)。
    let window_top = if in_progress {
        Some(account.scan_window_top_uid as u32)
    } else {
        messages.iter().map(|m| m.uid).max()
    };
    let ceiling = if in_progress {
        Some(account.scan_ceiling_uid as u32)
    } else {
        window_top
    };

    let mut candidates: Vec<&FetchedMessage> = messages
        .iter()
        .filter(|m| ceiling.is_none_or(|c| m.uid <= c))
        .collect();
    candidates.sort_by_key(|m| std::cmp::Reverse(m.uid));
    let total_candidates = candidates.len();

    let batch: Vec<&FetchedMessage> = candidates.into_iter().take(limit).collect();

    println!(
        "アカウント '{}': 未処理 {} 件中、新しい方から {} 件を処理します。",
        account.name,
        total_candidates,
        batch.len()
    );

    let mut summary = PipelineSummary::default();
    let mut stop_uid: Option<u32> = None;

    for message in &batch {
        match handle_message(conn, imap_conn, account, ctx, message)? {
            MessageOutcome::Moved => summary.moved += 1,
            MessageOutcome::Skipped => summary.skipped += 1,
            MessageOutcome::Error => {
                summary.errors += 1;
                stop_uid = Some(message.uid);
                break;
            }
        }
    }

    if !ctx.dry_run {
        // window_top が None になるのは、フェッチした未処理メールが1通も
        // 無かった場合のみ (この場合 candidates/batch も空)。
        let window_top_uid = window_top.map(i64::from).unwrap_or(since_uid as i64);

        match stop_uid {
            // エラーになった UID から次回再試行できるよう、そこを境界にする
            // (window_top は今回の走査の開始点として固定のまま持ち越す)。
            Some(uid) => {
                accounts::update_scan_ceiling(
                    conn,
                    account.id,
                    uid as i64,
                    window_top_uid,
                    mailbox.uid_validity as i64,
                )?;
            }
            // 境界以下の候補を全て処理し終えた: 遡り切ったので、走査を開始した
            // 時点の最上位 UID まで一気に last_uid を進める (境界の値ではない
            // ことに注意。境界までしか進めないと、途中で処理済みになった
            // より新しいメールを未処理扱いに戻してしまう)。
            None if batch.len() == total_candidates => {
                accounts::update_last_uid(
                    conn,
                    account.id,
                    window_top_uid,
                    mailbox.uid_validity as i64,
                )?;
            }
            // まだ境界より下に未処理の候補が残っている: 境界だけ進める
            // (batch は降順なので最後の要素が最小 UID)。
            None => {
                let new_ceiling = batch.last().map_or(since_uid, |m| m.uid).saturating_sub(1);
                accounts::update_scan_ceiling(
                    conn,
                    account.id,
                    new_ceiling as i64,
                    window_top_uid,
                    mailbox.uid_validity as i64,
                )?;
            }
        }
    }

    Ok(summary)
}

enum MessageOutcome {
    Moved,
    Skipped,
    Error,
}

/// 1通のメールに対する分類〜振り分け〜ログ記録。呼び出し側 (昇順の全件走査、
/// または `--limit` の降順バッチ処理) から共通で呼ばれる。
fn handle_message<T: Read + Write>(
    conn: &Connection,
    imap_conn: &mut ImapConnection<T>,
    account: &Account,
    ctx: &ClassificationContext<'_>,
    message: &FetchedMessage,
) -> Result<MessageOutcome> {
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
            return Ok(MessageOutcome::Error);
        }
    };

    let resolved = sorting::resolve_category(ctx.categories, &answers);

    if ctx.dry_run {
        print_dry_run(message.uid, resolved.as_ref());
        return Ok(match resolved {
            Some(_) => MessageOutcome::Moved,
            None => MessageOutcome::Skipped,
        });
    }

    match &resolved {
        Some(r) => {
            if let Err(e) =
                imap_conn.move_message(message.uid, &r.target_folder, r.create_folder_if_missing)
            {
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
                return Ok(MessageOutcome::Error);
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
            Ok(MessageOutcome::Moved)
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
            Ok(MessageOutcome::Skipped)
        }
    }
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
    use crate::imap_client::test_support::{connect_plain, spawn_fake_server, FakeMessage};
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

    fn reload(conn: &Connection) -> Account {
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
        limit: Option<usize>,
    ) -> ClassificationContext<'a> {
        ClassificationContext {
            categories,
            questions,
            classifier,
            dry_run,
            limit,
        }
    }

    /// 同じ内容のダミーメッセージを、指定した UID のリストで作る。
    fn fake_messages(uids: &[u32]) -> Vec<FakeMessage> {
        uids.iter()
            .map(|&uid| FakeMessage {
                uid,
                ..FakeMessage::default()
            })
            .collect()
    }

    #[test]
    fn moves_matching_message_and_records_log_and_advances_last_uid() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[2]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let context = ctx(&categories, &questions, &classifier, false, None);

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

        let updated = reload(&conn);
        assert_eq!(updated.last_uid, 2);
    }

    #[test]
    fn skips_message_below_threshold_but_still_advances_last_uid() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[2]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.1,
        }]);
        let context = ctx(&categories, &questions, &classifier, false, None);

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.moved, 0);
        assert_eq!(summary.skipped, 1);

        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        assert_eq!(logs[0].status, "skipped");
        assert!(logs[0].moved_to_folder.is_none());

        let updated = reload(&conn);
        assert_eq!(updated.last_uid, 2);
    }

    #[test]
    fn dry_run_does_not_write_log_or_advance_last_uid() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[2]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let context = ctx(&categories, &questions, &classifier, true, None); // dry_run

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.moved, 1);
        assert!(mail_log::list_recent(&conn, Some(account.id), 10)
            .unwrap()
            .is_empty());

        let unchanged = reload(&conn);
        assert_eq!(unchanged.last_uid, 0);
    }

    #[test]
    fn classify_error_is_logged_and_stops_before_advancing_past_it() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[2]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = ErroringClassifier;
        let context = ctx(&categories, &questions, &classifier, false, None);

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.errors, 1);
        assert_eq!(summary.moved, 0);

        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        assert_eq!(logs[0].status, "error");
        assert!(logs[0].error_message.is_some());

        let unchanged = reload(&conn);
        assert_eq!(unchanged.last_uid, 0);
    }

    #[test]
    fn already_processed_uid_is_not_refetched() {
        let conn = db::open_in_memory().unwrap();
        // fake サーバーは常に UID 2 のメールを返すため、last_uid=2 (処理済み)
        // にしておけば、client 側の安全フィルタにより新規メール0件になる。
        let account = seed_account(&conn, 2);

        let addr = spawn_fake_server(fake_messages(&[2]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![]);
        let context = ctx(&categories, &questions, &classifier, false, None);

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        assert_eq!(summary.moved, 0);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.errors, 0);
        assert!(mail_log::list_recent(&conn, Some(account.id), 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn limited_batch_picks_newest_first_and_leaves_ceiling_when_more_remain() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[10, 20, 30, 40, 50]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let context = ctx(&categories, &questions, &classifier, false, Some(2));

        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();
        assert_eq!(summary.moved, 2);

        // 新しい方 (UID 50, 40) だけが処理されている。
        let mut logged_uids: Vec<i64> = mail_log::list_recent(&conn, Some(account.id), 10)
            .unwrap()
            .into_iter()
            .map(|e| e.message_uid)
            .collect();
        logged_uids.sort_unstable();
        assert_eq!(logged_uids, vec![40, 50]);

        let updated = reload(&conn);
        assert_eq!(
            updated.last_uid, 0,
            "まだ遡り切っていないので last_uid は動かない"
        );
        assert_eq!(updated.scan_window_top_uid, 50, "走査開始時の最上位");
        assert_eq!(updated.scan_ceiling_uid, 39, "次回は 39 以下から");
    }

    #[test]
    fn limited_batch_completes_full_sweep_across_repeated_calls() {
        let conn = db::open_in_memory().unwrap();
        let mut account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[10, 20, 30, 40, 50]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let context = ctx(&categories, &questions, &classifier, false, Some(2));

        // 1回目: 50, 40
        let mailbox = imap_conn.select("INBOX").unwrap();
        process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();
        account = reload(&conn);
        assert_eq!(account.last_uid, 0);
        assert_eq!(account.scan_ceiling_uid, 39);

        // 2回目: 30, 20
        let mailbox = imap_conn.select("INBOX").unwrap();
        process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();
        account = reload(&conn);
        assert_eq!(account.last_uid, 0);
        assert_eq!(account.scan_ceiling_uid, 19);

        // 3回目: 10 (これで全件処理完了 -> last_uid は境界の値ではなく
        // 走査開始時の最上位 (50) まで一気に進む)。
        let mailbox = imap_conn.select("INBOX").unwrap();
        process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context).unwrap();
        account = reload(&conn);
        assert_eq!(account.last_uid, 50);
        assert_eq!(account.scan_ceiling_uid, 0);
        assert_eq!(account.scan_window_top_uid, 0);

        // 5通すべてが1回ずつ処理されている (重複処理なし)。
        let mut logged_uids: Vec<i64> = mail_log::list_recent(&conn, Some(account.id), 10)
            .unwrap()
            .into_iter()
            .map(|e| e.message_uid)
            .collect();
        logged_uids.sort_unstable();
        assert_eq!(logged_uids, vec![10, 20, 30, 40, 50]);
    }

    #[test]
    fn limited_batch_dry_run_previews_repeatedly_without_persisting_state() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[10, 20, 30, 40, 50]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let classifier = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let context = ctx(&categories, &questions, &classifier, true, Some(2)); // dry_run

        for _ in 0..2 {
            let mailbox = imap_conn.select("INBOX").unwrap();
            let summary =
                process_selected_account(&conn, &mut imap_conn, mailbox, &account, &context)
                    .unwrap();
            assert_eq!(summary.moved, 2);
        }

        // dry-run は何回呼んでも状態を変えないので、常に同じ (新しい方2件) を
        // 表示し続ける。
        let unchanged = reload(&conn);
        assert_eq!(unchanged.last_uid, 0);
        assert_eq!(unchanged.scan_ceiling_uid, 0);
        assert_eq!(unchanged.scan_window_top_uid, 0);
        assert!(mail_log::list_recent(&conn, Some(account.id), 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn limited_batch_error_then_recovery_completes_the_sweep() {
        let conn = db::open_in_memory().unwrap();
        let mut account = seed_account(&conn, 0);

        let addr = spawn_fake_server(fake_messages(&[10, 20, 30]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);

        // 1回目: 常にエラーになる分類器で失敗させる。降順の先頭 (UID 30) で
        // 止まるはず。
        let erroring = ErroringClassifier;
        let erroring_ctx = ctx(&categories, &questions, &erroring, false, Some(2));
        let mailbox = imap_conn.select("INBOX").unwrap();
        let summary =
            process_selected_account(&conn, &mut imap_conn, mailbox, &account, &erroring_ctx)
                .unwrap();
        assert_eq!(summary.errors, 1);

        account = reload(&conn);
        assert_eq!(account.last_uid, 0);
        assert_eq!(
            account.scan_ceiling_uid, 30,
            "エラーになった UID 自体から再試行する"
        );
        assert_eq!(account.scan_window_top_uid, 30);

        // 2回目以降: 復旧した分類器で再試行すると、エラーだった 30 からやり直し、
        // 最終的に全件処理し終える。
        let recovered = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let recovered_ctx = ctx(&categories, &questions, &recovered, false, Some(2));

        let mailbox = imap_conn.select("INBOX").unwrap();
        process_selected_account(&conn, &mut imap_conn, mailbox, &account, &recovered_ctx).unwrap();
        account = reload(&conn);
        assert_eq!(account.last_uid, 0);
        assert_eq!(account.scan_ceiling_uid, 19);

        let mailbox = imap_conn.select("INBOX").unwrap();
        process_selected_account(&conn, &mut imap_conn, mailbox, &account, &recovered_ctx).unwrap();
        account = reload(&conn);
        assert_eq!(account.last_uid, 30);
        assert_eq!(account.scan_ceiling_uid, 0);

        // UID 30 は「エラー (1回目)」と「移動成功 (再試行後)」の両方が
        // 履歴として残る。10/20/30 それぞれ最終的に "moved" が1件ずつある。
        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        let moved_uids: std::collections::BTreeSet<i64> = logs
            .iter()
            .filter(|e| e.status == "moved")
            .map(|e| e.message_uid)
            .collect();
        assert_eq!(
            moved_uids,
            std::collections::BTreeSet::from([10, 20, 30]),
            "3件とも最終的には moved になっている"
        );
        let error_count = logs.iter().filter(|e| e.status == "error").count();
        assert_eq!(error_count, 1, "UID 30 の初回失敗が1件だけ記録されている");
    }
}
