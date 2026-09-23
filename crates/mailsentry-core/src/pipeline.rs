//! 振り分けパイプライン: IMAP から未処理メールを取得し、Jev で分類して
//! フォルダへ振り分ける一連の処理 (docs/specs/01-architecture.md #3、
//! docs/plans/01-mvp-implementation-plan.md Phase 4)。
//!
//! `mailsentry-sorter` (スケジューラからの定期実行) と `mailsentry-cli run`
//! (手動実行) の両方から共通で呼び出される。
//!
//! # 処理対象の決め方
//!
//! アカウントごとに「処理済み UID の区間集合」([`crate::processed`]) を持ち、
//! 1回の実行は次の手順で進む。
//!
//! 1. サーバーから UID の一覧だけを取得する (本文は取らない)。
//! 2. 処理済み区間に含まれない UID を「候補」とする。
//! 3. `--limit` なしなら候補を昇順に全件、`--limit N` ありなら候補のうち
//!    **UID の大きい方 (新しい方) から N 件** を、その順 (降順) で処理対象に選ぶ。
//! 4. 選んだ分の本文だけを取得し、分類・振り分け・ログ記録を順に行う。
//!    エラーが起きたらそのアカウントの処理はそこで打ち切る (エラーになった
//!    メールは未処理のまま残り、次回の候補に入る)。
//! 5. 完了した分を処理済み区間に加える (dry-run では何も保存しない)。
//!
//! 処理済みかどうかは UID の集合だけで決まるので、`--limit` の有無・大きさを
//! 実行ごとに変えても、途中で新着が届いても、もれなく・だぶりなく処理される。
//! 例えば最新 UID が 500 のとき `--limit 100` で 401〜500 を処理し、150 通届いて
//! 最新が 650 になったら、次は 551〜650、その次は 501〜550 と 351〜400、と進む。
//!
//! # 区間の記録の仕方
//!
//! 完了した UID そのものに加え、その間にある「今は存在しない UID」の隙間も
//! 1つの区間としてまとめて記録する。UID は同一 UIDVALIDITY の間は再利用されず、
//! 新着は常に既存の最大 UID より大きくなるので、存在しない UID が後から現れる
//! ことはなく、こうしても取りこぼしは起きない (区間が細切れにならない)。
//! 具体的には、完了した部分が候補の「新しい側から連続した部分」(`--limit`) なら
//! `[その最小 UID, 今回見えた最大 UID]`、「古い側から連続した部分」(昇順) なら
//! `[floor + 1, その最大 UID]` を記録する (`floor` は 1 から途切れなく処理済みの
//! 末尾)。候補を全部処理し終えた場合は、端を `floor + 1` / 最大 UID まで
//! 広げる。UIDVALIDITY が変化した場合は、以前の区間を捨てて最初からやり直す。

use std::collections::HashMap;
use std::io::{Read, Write};

use rusqlite::Connection;

use crate::email_text::build_email_state;
use crate::error::Result;
use crate::imap_client::{self, FetchedMessage, ImapAccount, ImapConnection, MailboxInfo};
use crate::jev_client::{ClassificationAnswer, ClassificationQuestion, EmailClassifier};
use crate::models::{Account, Category, NewLogEntry};
use crate::processed::{self, ProcessedRanges};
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

/// フォルダ選択済みの IMAP セッションに対して、未処理メールの選択〜分類〜
/// 振り分け〜ログ記録〜処理済み区間の更新までを行う。ストリーム型 `T` を
/// 汎用化してあるのは、テストで TLS を介さない fake サーバー接続を使えるように
/// するため (`crate::imap_client::test_support` 参照)。
pub(crate) fn process_selected_account<T: Read + Write>(
    conn: &Connection,
    imap_conn: &mut ImapConnection<T>,
    mailbox: MailboxInfo,
    account: &Account,
    ctx: &ClassificationContext<'_>,
) -> Result<PipelineSummary> {
    let uid_validity_changed =
        account.uid_validity != 0 && account.uid_validity != mailbox.uid_validity as i64;
    let mut ranges = if uid_validity_changed {
        eprintln!(
            "アカウント '{}': UIDVALIDITY が変化しました ({} -> {})。最初から再走査します。",
            account.name, account.uid_validity, mailbox.uid_validity
        );
        ProcessedRanges::default()
    } else {
        processed::load(conn, account.id)?
    };
    let floor = ranges.floor();

    // 1〜2. UID の一覧だけ取得し、処理済み区間に含まれないものを候補にする (昇順)。
    let all_uids = imap_conn.list_uids_since(floor)?;
    let max_uid = all_uids.last().copied();
    let candidates: Vec<u32> = all_uids
        .into_iter()
        .filter(|&uid| !ranges.contains(uid))
        .collect();

    // 3. 処理対象と処理順を決める。
    let selected: Vec<u32> = match ctx.limit {
        Some(limit) => {
            println!(
                "アカウント '{}': 未処理 {} 件中、新しい方から {} 件を処理します。",
                account.name,
                candidates.len(),
                limit.min(candidates.len())
            );
            candidates.iter().rev().take(limit).copied().collect()
        }
        None => {
            println!(
                "アカウント '{}': {} 件の未処理メールを処理します。",
                account.name,
                candidates.len()
            );
            candidates.clone()
        }
    };

    // 4. 選んだ分だけ本文を取得して、順に処理する。
    let mut fetched: HashMap<u32, FetchedMessage> = imap_conn
        .fetch_messages(&selected)?
        .into_iter()
        .map(|m| (m.uid, m))
        .collect();

    let mut summary = PipelineSummary::default();
    // 処理順の先頭から連続して完了した件数。
    let mut completed = 0usize;
    for uid in &selected {
        // 一覧取得から本文取得までの間に消えたメールは、もう処理する対象がない。
        let Some(message) = fetched.remove(uid) else {
            completed += 1;
            continue;
        };
        match handle_message(conn, imap_conn, account, ctx, &message)? {
            MessageOutcome::Moved => {
                summary.moved += 1;
                completed += 1;
            }
            MessageOutcome::Skipped => {
                summary.skipped += 1;
                completed += 1;
            }
            MessageOutcome::Error => {
                summary.errors += 1;
                break;
            }
        }
    }

    // 5. 完了した分を処理済み区間に加えて保存する (dry-run では何も変えない)。
    if !ctx.dry_run {
        let newest_first = ctx.limit.is_some();
        if let Some((lo, hi)) = completed_span(newest_first, &candidates, completed, floor, max_uid)
        {
            ranges.insert(lo, hi);
        }
        processed::save(conn, account.id, &ranges)?;
        if account.uid_validity != mailbox.uid_validity as i64 {
            accounts::update_uid_validity(conn, account.id, mailbox.uid_validity as i64)?;
        }
    }

    Ok(summary)
}

/// 候補 (昇順) のうち、処理順の先頭から `completed` 件が完了したときに、
/// 処理済み区間に加えるべき `[lo, hi]` を返す (完了なしなら `None`)。
///
/// - `newest_first` (`--limit`): 完了したのは候補の新しい側から連続した部分。
///   それより新しい候補は無いので `[その最小 UID, 最大 UID]`。全候補が完了した
///   なら、下端は `floor + 1` まで広げる。
/// - 昇順: 完了したのは候補の古い側から連続した部分。それより古い候補は無い
///   ので `[floor + 1, その最大 UID]`。全候補が完了したなら上端は最大 UID まで
///   広げる。
fn completed_span(
    newest_first: bool,
    candidates: &[u32],
    completed: usize,
    floor: u32,
    max_uid: Option<u32>,
) -> Option<(u32, u32)> {
    if completed == 0 || candidates.is_empty() {
        return None;
    }
    let max_uid = max_uid?;
    let all_done = completed >= candidates.len();
    let floor_next = floor.saturating_add(1);

    if newest_first {
        let lowest_done = candidates[candidates.len() - completed];
        Some((if all_done { floor_next } else { lowest_done }, max_uid))
    } else {
        let highest_done = candidates[completed - 1];
        Some((floor_next, if all_done { max_uid } else { highest_done }))
    }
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
    let state = build_email_state(&message.header, &message.body);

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
        print_dry_run(message.uid, resolved.as_ref(), &answers);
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

fn print_dry_run(uid: u32, resolved: Option<&ResolvedCategory>, answers: &[ClassificationAnswer]) {
    match resolved {
        Some(r) => println!(
            "  [dry-run] UID {uid}: '{}' に一致 (確率 {:.2}) -> '{}' へ移動予定",
            r.category_name, r.probability, r.target_folder
        ),
        None => println!("  [dry-run] UID {uid}: 一致するカテゴリなし (振り分けなし)"),
    }
    println!("    判定確率: {}", format_answers(answers));
}

fn format_answers(answers: &[ClassificationAnswer]) -> String {
    if answers.is_empty() {
        return "(なし)".to_string();
    }
    let mut sorted: Vec<&ClassificationAnswer> = answers.iter().collect();
    sorted.sort_by(|a, b| a.category_name.cmp(&b.category_name));
    sorted
        .iter()
        .map(|a| format!("{}={:.2}", a.category_name, a.probability))
        .collect::<Vec<_>>()
        .join(", ")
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
    use crate::jev_client::EmailState;

    #[test]
    fn format_answers_lists_all_probabilities_sorted_by_name() {
        let answers = vec![
            ClassificationAnswer {
                category_name: "spam".to_string(),
                probability: 0.3,
            },
            ClassificationAnswer {
                category_name: "invoice".to_string(),
                probability: 0.05,
            },
        ];
        assert_eq!(format_answers(&answers), "invoice=0.05, spam=0.30");
        assert_eq!(format_answers(&[]), "(なし)");
    }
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

    fn seed_account(conn: &Connection) -> Account {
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
        reload(conn)
    }

    fn reload(conn: &Connection) -> Account {
        accounts::find_by_name(conn, "test").unwrap().unwrap()
    }

    /// 現在の処理済み区間。
    fn ranges(conn: &Connection) -> Vec<(u32, u32)> {
        processed::load(conn, reload(conn).id)
            .unwrap()
            .as_slice()
            .to_vec()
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

    /// 常に指定した確率で "spam" と判定する分類器。
    fn spam(probability: f64) -> MockClassifier {
        MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability,
        }])
    }

    fn fake_messages(uids: &[u32]) -> Vec<FakeMessage> {
        uids.iter()
            .map(|&uid| FakeMessage {
                uid,
                ..FakeMessage::default()
            })
            .collect()
    }

    /// 指定した UID のメールがあるメールボックスに対して、1回分の処理を行う。
    /// この実行で新しく記録されたログ (UID と状態) を UID 昇順で返す。
    fn run_once(
        conn: &Connection,
        mailbox_uids: &[u32],
        limit: Option<usize>,
        dry_run: bool,
        classifier: &dyn EmailClassifier,
    ) -> (PipelineSummary, Vec<(i64, String)>) {
        let max_id_before = mail_log::list_recent(conn, None, 100_000)
            .unwrap()
            .iter()
            .map(|e| e.id)
            .max()
            .unwrap_or(0);

        let account = reload(conn);
        let addr = spawn_fake_server(fake_messages(mailbox_uids));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let context = ClassificationContext {
            categories: &categories,
            questions: &questions,
            classifier,
            dry_run,
            limit,
        };
        let summary =
            process_selected_account(conn, &mut imap_conn, mailbox, &account, &context).unwrap();

        let mut entries: Vec<(i64, String)> = mail_log::list_recent(conn, None, 100_000)
            .unwrap()
            .into_iter()
            .filter(|e| e.id > max_id_before)
            .map(|e| (e.message_uid, e.status))
            .collect();
        entries.sort();
        (summary, entries)
    }

    /// 上の `run_once` の結果から、"moved" になった UID だけを取り出す。
    fn moved(entries: &[(i64, String)]) -> Vec<i64> {
        entries
            .iter()
            .filter(|(_, status)| status == "moved")
            .map(|(uid, _)| *uid)
            .collect()
    }

    #[test]
    fn moves_matching_message_records_log_and_marks_range() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn);

        let (summary, entries) = run_once(&conn, &[2], None, false, &spam(0.9));
        assert_eq!((summary.moved, summary.skipped, summary.errors), (1, 0, 0));
        assert_eq!(entries, vec![(2, "moved".to_string())]);

        let logs = mail_log::list_recent(&conn, Some(account.id), 10).unwrap();
        assert_eq!(logs[0].resolved_category.as_deref(), Some("spam"));
        assert_eq!(logs[0].moved_to_folder.as_deref(), Some("Junk"));

        assert_eq!(ranges(&conn), vec![(1, 2)]);
        assert_eq!(reload(&conn).uid_validity, 42, "UIDVALIDITY も記録される");
    }

    #[test]
    fn skips_message_below_threshold_but_still_marks_it_processed() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);

        let (summary, entries) = run_once(&conn, &[2], None, false, &spam(0.1));
        assert_eq!((summary.moved, summary.skipped), (0, 1));
        assert_eq!(entries, vec![(2, "skipped".to_string())]);
        assert_eq!(ranges(&conn), vec![(1, 2)]);
    }

    #[test]
    fn dry_run_does_not_write_log_or_ranges() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);

        let (summary, entries) = run_once(&conn, &[2], None, true, &spam(0.9));
        assert_eq!(summary.moved, 1);
        assert!(entries.is_empty());
        assert!(ranges(&conn).is_empty());
    }

    #[test]
    fn classify_error_is_logged_and_the_message_stays_unprocessed() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);

        let (summary, entries) = run_once(&conn, &[2], None, false, &ErroringClassifier);
        assert_eq!(summary.errors, 1);
        assert_eq!(entries, vec![(2, "error".to_string())]);
        assert!(ranges(&conn).is_empty(), "次回再試行できるよう未処理のまま");
    }

    #[test]
    fn already_processed_uids_are_not_judged_again() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn);
        let mut r = ProcessedRanges::default();
        r.insert(1, 2);
        processed::save(&conn, account.id, &r).unwrap();

        // 処理済みの UID 2 は (INBOX に残っていても) 再判定されない。
        let (summary, entries) = run_once(&conn, &[2], None, false, &spam(0.9));
        assert_eq!((summary.moved, summary.skipped, summary.errors), (0, 0, 0));
        assert!(entries.is_empty());
    }

    #[test]
    fn limit_picks_newest_n_first() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);

        let (summary, entries) = run_once(&conn, &[10, 20, 30, 40, 50], Some(2), false, &spam(0.9));
        assert_eq!(summary.moved, 2);
        assert_eq!(moved(&entries), vec![40, 50]);
        assert_eq!(ranges(&conn), vec![(40, 50)]);
    }

    #[test]
    fn repeated_limit_runs_walk_backward_and_finish_without_duplicates() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);
        let uids = [10, 20, 30, 40, 50];

        // (この回で移動される UID, この回の後の処理済み区間)
        type Step = (&'static [i64], Vec<(u32, u32)>);
        let steps: [Step; 4] = [
            (&[40, 50], vec![(40, 50)]),
            (&[20, 30], vec![(20, 50)]),
            (&[10], vec![(1, 50)]),
            (&[], vec![(1, 50)]),
        ];
        for (expected_moved, expected_ranges) in steps {
            let (_, entries) = run_once(&conn, &uids, Some(2), false, &spam(0.9));
            assert_eq!(moved(&entries), expected_moved);
            assert_eq!(ranges(&conn), expected_ranges);
        }
    }

    #[test]
    fn limit_dry_run_previews_the_same_batch_every_time() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);

        for _ in 0..2 {
            let (summary, entries) =
                run_once(&conn, &[10, 20, 30, 40, 50], Some(2), true, &spam(0.9));
            assert_eq!(summary.moved, 2);
            assert!(entries.is_empty());
            assert!(ranges(&conn).is_empty());
        }
    }

    #[test]
    fn limit_error_then_recovery_retries_from_the_failed_message() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);
        let uids = [10, 20, 30];

        // 降順の先頭 (30) で失敗する: 何も処理済みにならない。
        let (summary, entries) = run_once(&conn, &uids, Some(2), false, &ErroringClassifier);
        assert_eq!(summary.errors, 1);
        assert_eq!(entries, vec![(30, "error".to_string())]);
        assert!(ranges(&conn).is_empty());

        // 復旧後は 30 からやり直し、最終的に全件が1回ずつ移動される。
        let mut all_moved = Vec::new();
        for _ in 0..3 {
            let (_, entries) = run_once(&conn, &uids, Some(2), false, &spam(0.9));
            all_moved.extend(moved(&entries));
        }
        all_moved.sort_unstable();
        assert_eq!(all_moved, vec![10, 20, 30]);
        assert_eq!(ranges(&conn), vec![(1, 30)]);
    }

    /// 仕様の確認: 最新 UID 500 のとき N=100 で 401〜500 を処理し、150 通届いて
    /// 最新が 650 になったら、次は 551〜650、その次は 501〜550 と 351〜400。
    /// (件数を 1/10 にして同じ構造を検証する)
    #[test]
    fn new_mail_arriving_mid_sweep_is_handled_newest_first_without_gaps_or_duplicates() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);
        let n = Some(10);

        let initial: Vec<u32> = (1..=50).collect();
        let (_, e) = run_once(&conn, &initial, n, false, &spam(0.9));
        assert_eq!(moved(&e), (41..=50).collect::<Vec<i64>>());
        assert_eq!(ranges(&conn), vec![(41, 50)]);

        // 15 通届いて最新が 65 になる。
        let after_arrival: Vec<u32> = (1..=65).collect();
        let (_, e) = run_once(&conn, &after_arrival, n, false, &spam(0.9));
        assert_eq!(moved(&e), (56..=65).collect::<Vec<i64>>());
        assert_eq!(ranges(&conn), vec![(41, 50), (56, 65)]);

        // 未処理のうち新しい方 10 件 = 51〜55 と 36〜40。
        let (_, e) = run_once(&conn, &after_arrival, n, false, &spam(0.9));
        assert_eq!(moved(&e), (36..=40).chain(51..=55).collect::<Vec<i64>>());
        assert_eq!(ranges(&conn), vec![(36, 65)], "区間は1つにまとまる");

        // 最後まで回し切ると、全 65 通がちょうど1回ずつ処理されている。
        while {
            let (s, _) = run_once(&conn, &after_arrival, n, false, &spam(0.9));
            s.moved > 0
        } {}
        let mut all: Vec<i64> = mail_log::list_recent(&conn, None, 10_000)
            .unwrap()
            .into_iter()
            .map(|e| e.message_uid)
            .collect();
        all.sort_unstable();
        assert_eq!(all, (1..=65).collect::<Vec<i64>>());
        assert_eq!(ranges(&conn), vec![(1, 65)]);
    }

    #[test]
    fn mixing_limited_and_unlimited_runs_never_judges_a_message_twice() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);
        let uids: Vec<u32> = (1..=50).collect();

        let (_, e) = run_once(&conn, &uids, Some(10), false, &spam(0.9));
        assert_eq!(moved(&e), (41..=50).collect::<Vec<i64>>());

        // `--limit` なしの通常実行は、残りの 1〜40 だけを処理する。
        let (_, e) = run_once(&conn, &uids, None, false, &spam(0.9));
        assert_eq!(moved(&e), (1..=40).collect::<Vec<i64>>());
        assert_eq!(ranges(&conn), vec![(1, 50)]);
    }

    #[test]
    fn gaps_between_existing_uids_do_not_fragment_the_ranges() {
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);
        // 3, 5, 9 以外の UID は (移動・削除済みで) 存在しない。
        let uids = [3, 5, 9];

        run_once(&conn, &uids, Some(1), false, &spam(0.9));
        assert_eq!(ranges(&conn), vec![(9, 9)]);
        run_once(&conn, &uids, Some(1), false, &spam(0.9));
        assert_eq!(ranges(&conn), vec![(5, 9)], "5〜9 の隙間も含めて1区間");
        run_once(&conn, &uids, Some(1), false, &spam(0.9));
        assert_eq!(ranges(&conn), vec![(1, 9)]);

        // 昇順の通常実行でも 1 区間にまとまる。
        let conn = db::open_in_memory().unwrap();
        seed_account(&conn);
        run_once(&conn, &uids, None, false, &spam(0.9));
        assert_eq!(ranges(&conn), vec![(1, 9)]);
    }

    #[test]
    fn uid_validity_change_discards_previous_ranges() {
        let conn = db::open_in_memory().unwrap();
        let account = seed_account(&conn);
        let mut r = ProcessedRanges::default();
        r.insert(1, 10);
        processed::save(&conn, account.id, &r).unwrap();
        accounts::update_uid_validity(&conn, account.id, 99).unwrap(); // fake は 42 を返す

        // 番号体系が変わったので、以前の区間 (1〜10) は無効: UID 5, 6 も処理される。
        let (summary, _) = run_once(&conn, &[5, 6], None, false, &spam(0.9));
        assert_eq!(summary.moved, 2);
        assert_eq!(ranges(&conn), vec![(1, 6)]);
        assert_eq!(reload(&conn).uid_validity, 42);
    }

    #[test]
    fn completed_span_covers_the_expected_ranges() {
        let c = [10, 20, 30, 40, 50];
        // 新しい方から。
        assert_eq!(completed_span(true, &c, 0, 0, Some(50)), None);
        assert_eq!(completed_span(true, &c, 2, 0, Some(50)), Some((40, 50)));
        assert_eq!(completed_span(true, &c, 5, 0, Some(50)), Some((1, 50)));
        assert_eq!(completed_span(true, &c, 5, 7, Some(60)), Some((8, 60)));
        // 昇順。
        assert_eq!(completed_span(false, &c, 2, 0, Some(50)), Some((1, 20)));
        assert_eq!(completed_span(false, &c, 5, 0, Some(55)), Some((1, 55)));
        assert_eq!(completed_span(false, &[], 0, 3, None), None);
    }
}
