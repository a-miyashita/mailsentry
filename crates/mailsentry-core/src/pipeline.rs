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
//! 1. 前回までに失敗したメールを再試行する (`--limit` の件数には数えない)。
//! 2. サーバーから UID の一覧だけを取得し (本文は取らない)、処理済み区間に
//!    含まれない UID を「候補」とする。
//! 3. `--limit` なしなら候補を昇順に全件、`--limit N` ありなら候補のうち
//!    **UID の大きい方 (新しい方) から N 件** を、その順 (降順) で処理対象に選ぶ。
//! 4. 選んだメールを1通ずつ、本文の取得・分類・振り分け・ログ記録の順に処理する
//!    (本文をまとめて読み込むと、件数に比例してメモリを使うため)。
//!    1通終えるごとに処理済み区間を保存する (途中で強制終了しても処理済み分を
//!    失わない)。dry-run では何も保存しない。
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
//!
//! # 失敗の扱い
//!
//! 1通の失敗で後続のメールを止めない。失敗したメールは再試行待ち
//! (`message_retries`) に記録し、処理済み区間に加えて先へ進む。以後は
//! 再試行待ちだけで管理する。ただし、次の場合は障害とみなしてそのアカウントの
//! 処理を打ち切る。
//!
//! - API キー不正・レート制限: どのメールでも失敗するため、すぐ打ち切る。
//!   そのメールは失敗回数に数えず、未処理のまま残す。
//! - 連続 [`MAX_CONSECUTIVE_FAILURES`] 件の失敗: Jev や IMAP の障害とみなす。
//!   再試行の時点で既にこの状態なら、新着は1通だけ試し、それも失敗すれば
//!   記録せずに終える (障害が長引いても再試行待ちを増やさないため)。

use std::io::{Read, Write};
use std::ops::ControlFlow;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::error::{CoreError, Result};
use crate::imap_client::{
    self, FetchedMessage, ImapAccount, ImapConnection, MailboxInfo, TlsStream,
};
use crate::jev_client::{ClassificationAnswer, ClassificationQuestion, EmailClassifier};
use crate::mime;
use crate::models::{Account, Category, NewLogEntry, RetryEntry};
use crate::processed::ProcessedRanges;
use crate::secret::SecretResolver;
use crate::sorting::{self, ResolvedCategory};
use crate::store::Store;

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
    pub options: RunOptions,
    /// [`Store::may_start_from_scratch`] の値。
    pub may_start_from_scratch: bool,
}

/// 実行方法の指定。
#[derive(Debug, Default, Clone, Copy)]
pub struct RunOptions {
    pub dry_run: bool,
    /// 指定時は、未処理メールのうち新しい方 (UID の大きい方) から
    /// この件数だけを対象にする。`None` なら未処理メール全件を昇順で処理する。
    pub limit: Option<usize>,
    /// この時刻を過ぎたら、新しいメールの処理を始めずに終える (実行時間に制限が
    /// ある環境用)。残りは次回の実行で処理する。
    pub stop_at: Option<Instant>,
}

impl RunOptions {
    fn time_is_up(&self) -> bool {
        self.stop_at.is_some_and(|at| Instant::now() >= at)
    }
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
    store: &dyn Store,
    secrets: &dyn SecretResolver,
    target_accounts: &[Account],
    categories: &[Category],
    classifier: &dyn EmailClassifier,
    options: RunOptions,
) -> PipelineSummary {
    let questions = build_questions(categories);
    let ctx = ClassificationContext {
        categories,
        questions: &questions,
        classifier,
        options,
        may_start_from_scratch: store.may_start_from_scratch(),
    };
    let mut summary = PipelineSummary::default();

    for account in target_accounts {
        if options.time_is_up() {
            report_time_is_up(account);
            continue;
        }
        match process_account(store, secrets, account, &ctx) {
            Ok(account_summary) => summary.merge(account_summary),
            Err(e) => {
                eprintln!(
                    "アカウント '{}' の処理中にエラーが発生しました: {}",
                    account.name,
                    with_causes(&e)
                );
                summary.errors += 1;
            }
        }
    }

    summary
}

/// IMAP サーバーへ接続し、アカウントの走査対象フォルダを選択する。
fn open_source_folder(
    secrets: &dyn SecretResolver,
    account: &Account,
) -> Result<(ImapConnection<TlsStream>, MailboxInfo)> {
    let password = secrets.resolve(&account.secret_ref)?;
    let imap_account = ImapAccount {
        host: account.imap_host.clone(),
        port: account.imap_port,
        username: account.username.clone(),
        password,
    };

    let mut imap_conn = imap_client::connect(&imap_account)?;
    let mailbox = imap_conn.select(&account.source_folder)?;
    Ok((imap_conn, mailbox))
}

/// [`mark_all_processed`] の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkProcessedSummary {
    /// 新たに処理済みにした、未処理だったメールの件数。
    pub marked: usize,
    /// 取り消した再試行の件数。
    pub cleared_retries: usize,
}

/// 走査対象フォルダに今あるメールを、分類せずにすべて処理済みにする。
/// 以後の実行では、これより後に届いたメールだけが対象になる。
///
/// UID の一覧だけを取得し、本文は取得しない。Jev にも問い合わせない。
pub fn mark_all_processed(
    store: &dyn Store,
    secrets: &dyn SecretResolver,
    account: &Account,
) -> Result<MarkProcessedSummary> {
    let (mut imap_conn, mailbox) = open_source_folder(secrets, account)?;
    let summary = mark_selected_processed(store, &mut imap_conn, mailbox, account)?;
    imap_conn.logout()?;
    Ok(summary)
}

fn mark_selected_processed<T: Read + Write>(
    store: &dyn Store,
    imap_conn: &mut ImapConnection<T>,
    mailbox: MailboxInfo,
    account: &Account,
) -> Result<MarkProcessedSummary> {
    // UIDVALIDITY が無いと、記録した UID がいつまで有効か判断できない。
    if mailbox.uid_validity == 0 {
        return Err(CoreError::Imap(
            "サーバーが UIDVALIDITY を返さないため、処理済みとして記録できません".to_string(),
        ));
    }
    let uid_validity = mailbox.uid_validity as i64;
    let mut ranges = if account.uid_validity == uid_validity {
        store.load_progress(account)?
    } else {
        ProcessedRanges::default()
    };

    let uids = imap_conn.list_uids_since(0)?;
    let marked = uids.iter().filter(|&&uid| !ranges.contains(uid)).count();
    if let Some(&max_uid) = uids.last() {
        ranges.insert(1, max_uid);
    }
    store.save_progress(account, &ranges, uid_validity)?;

    // 残しておくと、次回の実行で Jev に送られてしまう。
    let cleared_retries = store.list_retries(account)?.len();
    store.delete_all_retries(account)?;

    Ok(MarkProcessedSummary {
        marked,
        cleared_retries,
    })
}

fn process_account(
    store: &dyn Store,
    secrets: &dyn SecretResolver,
    account: &Account,
    ctx: &ClassificationContext<'_>,
) -> Result<PipelineSummary> {
    let (mut imap_conn, mailbox) = open_source_folder(secrets, account)?;
    let summary = process_selected_account(store, &mut imap_conn, mailbox, account, ctx)?;

    imap_conn.logout()?;
    Ok(summary)
}

/// フォルダ選択済みの IMAP セッションに対して、未処理メールの選択〜分類〜
/// 振り分け〜ログ記録〜処理済み区間の更新までを行う。ストリーム型 `T` を
/// 汎用化してあるのは、テストで TLS を介さない fake サーバー接続を使えるように
/// するため (`crate::imap_client::test_support` 参照)。
pub(crate) fn process_selected_account<T: Read + Write>(
    store: &dyn Store,
    imap_conn: &mut ImapConnection<T>,
    mailbox: MailboxInfo,
    account: &Account,
    ctx: &ClassificationContext<'_>,
) -> Result<PipelineSummary> {
    let uid_validity_changed =
        account.uid_validity != 0 && account.uid_validity != mailbox.uid_validity as i64;
    let ranges = if uid_validity_changed {
        if !ctx.may_start_from_scratch {
            return Err(CoreError::UidValidityChanged {
                account: account.name.clone(),
                old: account.uid_validity,
                new: mailbox.uid_validity as i64,
            });
        }
        eprintln!(
            "アカウント '{}': UIDVALIDITY が変化しました ({} -> {})。最初から再走査します。",
            account.name, account.uid_validity, mailbox.uid_validity
        );
        ProcessedRanges::default()
    } else {
        store.load_progress(account)?
    };

    let mut session = AccountSession {
        store,
        imap_conn,
        account,
        uid_validity: mailbox.uid_validity as i64,
        ctx,
        ranges,
        summary: PipelineSummary::default(),
        consecutive_failures: 0,
    };

    if uid_validity_changed && !ctx.options.dry_run {
        store.delete_all_retries(account)?;
    }
    session.save_progress()?;

    if !uid_validity_changed && session.retry_failed_messages()?.is_break() {
        return Ok(session.summary);
    }
    session.process_new_messages()?;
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
    store: &'a dyn Store,
    imap_conn: &'a mut ImapConnection<T>,
    account: &'a Account,
    uid_validity: i64,
    ctx: &'a ClassificationContext<'a>,
    /// 処理済み UID の区間集合。
    ranges: ProcessedRanges,
    summary: PipelineSummary,
    consecutive_failures: u32,
}

impl<T: Read + Write> AccountSession<'_, T> {
    /// 前回までに失敗したメールを再試行する。
    /// `Break` は、新着も処理せずこのアカウントを打ち切るべきことを表す。
    fn retry_failed_messages(&mut self) -> Result<ControlFlow<()>> {
        let pending = self.store.list_retries(self.account)?;
        for uid in pending.iter().map(|r| r.message_uid) {
            if self.outage_suspected() || self.ctx.options.time_is_up() {
                break;
            }
            let Some(message) = self.imap_conn.fetch_message(uid)? else {
                // ユーザーが移動・削除したメールは、再試行の必要がない。
                if !self.ctx.options.dry_run {
                    self.store.delete_retry(self.account, uid)?;
                }
                continue;
            };
            match self.process_message(&message)? {
                Outcome::Done => {
                    if !self.ctx.options.dry_run {
                        self.store.delete_retry(self.account, message.uid)?;
                    }
                }
                Outcome::Failed(e) if affects_every_message(&e) => {
                    self.report_abort();
                    return Ok(ControlFlow::Break(()));
                }
                Outcome::Failed(e) => self.record_failure(&message, &e)?,
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn process_new_messages(&mut self) -> Result<()> {
        // UID の一覧だけ取得し、処理済み区間に含まれないものを候補にする (昇順)。
        let floor = self.ranges.floor();
        let all_uids = self.imap_conn.list_uids_since(floor)?;
        let max_uid = all_uids.last().copied();
        let candidates: Vec<u32> = all_uids
            .into_iter()
            .filter(|&uid| !self.ranges.contains(uid))
            .collect();

        // 処理対象と処理順を決める。
        let newest_first = self.ctx.options.limit.is_some();
        let selected: Vec<u32> = match self.ctx.options.limit {
            Some(limit) => {
                println!(
                    "アカウント '{}': 未処理 {} 件中、新しい方から {} 件を処理します。",
                    self.account.name,
                    candidates.len(),
                    limit.min(candidates.len())
                );
                candidates.iter().rev().take(limit).copied().collect()
            }
            None => {
                println!(
                    "アカウント '{}': {} 件の未処理メールを処理します。",
                    self.account.name,
                    candidates.len()
                );
                candidates.clone()
            }
        };

        for (index, &uid) in selected.iter().enumerate() {
            if self.ctx.options.time_is_up() {
                report_time_is_up(self.account);
                return Ok(());
            }
            // 一覧取得から本文取得までの間に消えたメールは、処理済みとして扱う。
            let message = self.imap_conn.fetch_message(uid)?;
            if let Some(message) = &message {
                let probing = self.outage_suspected();
                if let Outcome::Failed(e) = self.process_message(message)? {
                    if probing || affects_every_message(&e) {
                        self.report_abort();
                        return Ok(());
                    }
                    self.record_failure(message, &e)?;
                }
            }

            if let Some((lo, hi)) =
                completed_span(newest_first, &candidates, index + 1, floor, max_uid)
            {
                self.ranges.insert(lo, hi);
            }
            self.save_progress()?;

            // 消えたメールは試していないので、障害の判断材料にしない。
            if message.is_some() && self.outage_suspected() {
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

        if self.ctx.options.dry_run {
            print_dry_run(message.uid, resolved.as_ref(), &answers);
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
        if self.ctx.options.dry_run {
            return Ok(());
        }
        let now = unix_now();
        let entry = self
            .store
            .record_retry(self.account, message.uid, &error.to_string(), now)?;
        if should_give_up(&entry, now) {
            eprintln!(
                "アカウント '{}' UID {}: {} 回失敗したため再試行を終了します (メールは元のフォルダに残ります)。",
                self.account.name, message.uid, entry.attempts
            );
            self.store.delete_retry(self.account, message.uid)?;
        }
        Ok(())
    }

    fn save_progress(&self) -> Result<()> {
        if self.ctx.options.dry_run {
            return Ok(());
        }
        self.store
            .save_progress(self.account, &self.ranges, self.uid_validity)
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
        if self.ctx.options.dry_run {
            return Ok(());
        }
        let matched_categories = answers.map(|a| serde_json::to_string(a).unwrap_or_default());
        self.store.insert_log(
            self.account,
            &NewLogEntry {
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

/// エラーの文言に、原因となったエラーの文言をつなげる。
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

fn report_time_is_up(account: &Account) {
    println!(
        "アカウント '{}': 実行時間の上限に近づいたため終了しました。残りは次回の実行で処理します。",
        account.name
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imap_client::test_support::{
        connect_plain, spawn_fake_server, spawn_recording_server, FakeMessage,
    };
    use crate::jev_client::{EmailState, MockClassifier};
    use crate::models::NewAccount;
    use crate::store::SqliteStore;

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

    fn seed_account(store: &dyn Store) -> Account {
        store
            .insert_account(&NewAccount {
                name: "test".to_string(),
                imap_host: "imap.example.com".to_string(),
                imap_port: 993,
                imap_use_tls: true,
                username: "user@example.com".to_string(),
                secret_ref: "unused-in-tests".to_string(),
                source_folder: "INBOX".to_string(),
            })
            .unwrap();
        reload(store)
    }

    fn reload(store: &dyn Store) -> Account {
        store.find_account("test").unwrap().unwrap()
    }

    /// 現在の処理済み区間。
    fn ranges(store: &dyn Store) -> Vec<(u32, u32)> {
        store
            .load_progress(&reload(store))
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
            preset_id: None,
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
        store: &dyn Store,
        mailbox_uids: &[u32],
        limit: Option<usize>,
        dry_run: bool,
        classifier: &dyn EmailClassifier,
    ) -> (PipelineSummary, Vec<(i64, String)>) {
        run_with_inbox(
            store,
            fake_messages(mailbox_uids),
            limit,
            dry_run,
            classifier,
        )
    }

    fn run_with_inbox(
        store: &dyn Store,
        inbox: Vec<FakeMessage>,
        limit: Option<usize>,
        dry_run: bool,
        classifier: &dyn EmailClassifier,
    ) -> (PipelineSummary, Vec<(i64, String)>) {
        let logs_before = store.list_recent_logs(None, 100_000).unwrap().len();

        let account = reload(store);
        let addr = spawn_fake_server(inbox);
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();

        let categories = vec![spam_category(0.5)];
        let questions = build_questions(&categories);
        let context = ClassificationContext {
            categories: &categories,
            questions: &questions,
            classifier,
            options: RunOptions {
                dry_run,
                limit,
                stop_at: None,
            },
            may_start_from_scratch: true,
        };
        let summary =
            process_selected_account(store, &mut imap_conn, mailbox, &account, &context).unwrap();

        // ログは新しい順に返るので、増えた分だけを先頭から取る。
        let logs = store.list_recent_logs(None, 100_000).unwrap();
        let added = logs.len() - logs_before;
        let mut entries: Vec<(i64, String)> = logs
            .into_iter()
            .take(added)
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

    fn mark(store: &dyn Store, uids: &[u32], uid_validity: u32) -> Result<MarkProcessedSummary> {
        let addr = spawn_fake_server(fake_messages(uids));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = MailboxInfo {
            uid_validity,
            ..imap_conn.select("INBOX").unwrap()
        };
        mark_selected_processed(store, &mut imap_conn, mailbox, &reload(store))
    }

    #[test]
    fn mark_processed_skips_existing_messages_and_later_runs_handle_only_new_ones() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);

        let summary = mark(&store, &[3, 7, 9], 42).unwrap();
        assert_eq!((summary.marked, summary.cleared_retries), (3, 0));
        assert_eq!(ranges(&store), vec![(1, 9)]);
        assert_eq!(reload(&store).uid_validity, 42);
        assert!(store.list_recent_logs(None, 10).unwrap().is_empty());

        // 既存分は分類されず、後から届いた UID 12 だけが処理される。
        let (_, entries) = run_once(&store, &[3, 7, 9, 12], None, false, &spam(0.9));
        assert_eq!(entries, vec![(12, "moved".to_string())]);
    }

    #[test]
    fn mark_processed_clears_retries_and_counts_only_unprocessed() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        // UID 5 は処理済みだが再試行待ち。
        run_once(&store, &[5], None, false, &ErroringClassifier);
        assert_eq!(store.list_retries(&account).unwrap().len(), 1);

        let summary = mark(&store, &[5, 6], 42).unwrap();
        assert_eq!((summary.marked, summary.cleared_retries), (1, 1));
        assert!(store.list_retries(&account).unwrap().is_empty());

        let (_, entries) = run_once(&store, &[5, 6], None, false, &spam(0.9));
        assert!(entries.is_empty());
    }

    #[test]
    fn mark_processed_discards_ranges_of_old_uid_validity() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let mut old = ProcessedRanges::default();
        old.insert(1, 100);
        store.save_progress(&account, &old, 41).unwrap();

        assert_eq!(mark(&store, &[2, 4], 42).unwrap().marked, 2);
        assert_eq!(ranges(&store), vec![(1, 4)]);
    }

    #[test]
    fn mark_processed_on_empty_folder_records_only_uid_validity() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);

        assert_eq!(mark(&store, &[], 42).unwrap().marked, 0);
        assert!(ranges(&store).is_empty());
        assert_eq!(reload(&store).uid_validity, 42);
    }

    #[test]
    fn mark_processed_without_uid_validity_fails_and_saves_nothing() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);

        assert!(mark(&store, &[1, 2], 0).is_err());
        assert!(ranges(&store).is_empty());
    }

    #[test]
    fn moves_matching_message_records_log_and_marks_range() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);

        let (summary, entries) = run_once(&store, &[2], None, false, &spam(0.9));
        assert_eq!((summary.moved, summary.skipped, summary.errors), (1, 0, 0));
        assert_eq!(entries, vec![(2, "moved".to_string())]);

        let logs = store.list_recent_logs(Some(&account), 10).unwrap();
        assert_eq!(logs[0].resolved_category.as_deref(), Some("spam"));
        assert_eq!(logs[0].moved_to_folder.as_deref(), Some("Junk"));

        assert_eq!(ranges(&store), vec![(1, 2)]);
        assert_eq!(reload(&store).uid_validity, 42, "UIDVALIDITY も記録される");
    }

    #[test]
    fn each_message_is_fetched_only_after_the_previous_one_is_done() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        store.record_retry(&account, 2, "e", unix_now()).unwrap();
        let mut done = ProcessedRanges::default();
        done.insert(1, 2);
        store.save_progress(&account, &done, 42).unwrap();

        let (addr, commands) = spawn_recording_server(fake_messages(&[2, 5, 8]));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();
        let categories = vec![spam_category(0.5)];
        let context = ClassificationContext {
            categories: &categories,
            questions: &build_questions(&categories),
            classifier: &spam(0.9),
            options: RunOptions::default(),
            may_start_from_scratch: true,
        };
        process_selected_account(&store, &mut imap_conn, mailbox, &reload(&store), &context)
            .unwrap();

        let steps: Vec<String> = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("UID FETCH") || c.starts_with("UID COPY"))
            .map(|c| {
                c.split_whitespace()
                    .skip(1)
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        // 再試行 (UID 2) も新着 (UID 5, 8) も、取得と移動が1通ずつ交互に進む。
        assert_eq!(
            steps,
            ["FETCH 2", "COPY 2", "FETCH 5", "COPY 5", "FETCH 8", "COPY 8"]
        );
    }

    #[test]
    fn skips_message_below_threshold_but_still_marks_it_processed() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);

        let (summary, entries) = run_once(&store, &[2], None, false, &spam(0.1));
        assert_eq!((summary.moved, summary.skipped), (0, 1));
        assert_eq!(entries, vec![(2, "skipped".to_string())]);
        assert_eq!(ranges(&store), vec![(1, 2)]);
    }

    #[test]
    fn dry_run_does_not_write_log_or_ranges() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);

        let (summary, entries) = run_once(&store, &[2], None, true, &spam(0.9));
        assert_eq!(summary.moved, 1);
        assert!(entries.is_empty());
        assert!(ranges(&store).is_empty());
    }

    #[test]
    fn already_processed_uids_are_not_judged_again() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let mut r = ProcessedRanges::default();
        r.insert(1, 2);
        store.save_progress(&account, &r, 42).unwrap();

        // 処理済みの UID 2 は (INBOX に残っていても) 再判定されない。
        let (summary, entries) = run_once(&store, &[2], None, false, &spam(0.9));
        assert_eq!((summary.moved, summary.skipped, summary.errors), (0, 0, 0));
        assert!(entries.is_empty());
    }

    #[test]
    fn limit_picks_newest_n_first() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);

        let (summary, entries) =
            run_once(&store, &[10, 20, 30, 40, 50], Some(2), false, &spam(0.9));
        assert_eq!(summary.moved, 2);
        assert_eq!(moved(&entries), vec![40, 50]);
        assert_eq!(ranges(&store), vec![(40, 50)]);
    }

    #[test]
    fn repeated_limit_runs_walk_backward_and_finish_without_duplicates() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);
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
            let (_, entries) = run_once(&store, &uids, Some(2), false, &spam(0.9));
            assert_eq!(moved(&entries), expected_moved);
            assert_eq!(ranges(&store), expected_ranges);
        }
    }

    #[test]
    fn limit_dry_run_previews_the_same_batch_every_time() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);

        for _ in 0..2 {
            let (summary, entries) =
                run_once(&store, &[10, 20, 30, 40, 50], Some(2), true, &spam(0.9));
            assert_eq!(summary.moved, 2);
            assert!(entries.is_empty());
            assert!(ranges(&store).is_empty());
        }
    }

    /// 仕様の確認: 最新 UID 500 のとき N=100 で 401〜500 を処理し、150 通届いて
    /// 最新が 650 になったら、次は 551〜650、その次は 501〜550 と 351〜400。
    /// (件数を 1/10 にして同じ構造を検証する)
    #[test]
    fn new_mail_arriving_mid_sweep_is_handled_newest_first_without_gaps_or_duplicates() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);
        let n = Some(10);

        let initial: Vec<u32> = (1..=50).collect();
        let (_, e) = run_once(&store, &initial, n, false, &spam(0.9));
        assert_eq!(moved(&e), (41..=50).collect::<Vec<i64>>());
        assert_eq!(ranges(&store), vec![(41, 50)]);

        // 15 通届いて最新が 65 になる。
        let after_arrival: Vec<u32> = (1..=65).collect();
        let (_, e) = run_once(&store, &after_arrival, n, false, &spam(0.9));
        assert_eq!(moved(&e), (56..=65).collect::<Vec<i64>>());
        assert_eq!(ranges(&store), vec![(41, 50), (56, 65)]);

        // 未処理のうち新しい方 10 件 = 51〜55 と 36〜40。
        let (_, e) = run_once(&store, &after_arrival, n, false, &spam(0.9));
        assert_eq!(moved(&e), (36..=40).chain(51..=55).collect::<Vec<i64>>());
        assert_eq!(ranges(&store), vec![(36, 65)], "区間は1つにまとまる");

        // 最後まで回し切ると、全 65 通がちょうど1回ずつ処理されている。
        while {
            let (s, _) = run_once(&store, &after_arrival, n, false, &spam(0.9));
            s.moved > 0
        } {}
        let mut all: Vec<i64> = store
            .list_recent_logs(None, 10_000)
            .unwrap()
            .into_iter()
            .map(|e| e.message_uid)
            .collect();
        all.sort_unstable();
        assert_eq!(all, (1..=65).collect::<Vec<i64>>());
        assert_eq!(ranges(&store), vec![(1, 65)]);
    }

    #[test]
    fn mixing_limited_and_unlimited_runs_never_judges_a_message_twice() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);
        let uids: Vec<u32> = (1..=50).collect();

        let (_, e) = run_once(&store, &uids, Some(10), false, &spam(0.9));
        assert_eq!(moved(&e), (41..=50).collect::<Vec<i64>>());

        // `--limit` なしの通常実行は、残りの 1〜40 だけを処理する。
        let (_, e) = run_once(&store, &uids, None, false, &spam(0.9));
        assert_eq!(moved(&e), (1..=40).collect::<Vec<i64>>());
        assert_eq!(ranges(&store), vec![(1, 50)]);
    }

    #[test]
    fn gaps_between_existing_uids_do_not_fragment_the_ranges() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);
        // 3, 5, 9 以外の UID は (移動・削除済みで) 存在しない。
        let uids = [3, 5, 9];

        run_once(&store, &uids, Some(1), false, &spam(0.9));
        assert_eq!(ranges(&store), vec![(9, 9)]);
        run_once(&store, &uids, Some(1), false, &spam(0.9));
        assert_eq!(ranges(&store), vec![(5, 9)], "5〜9 の隙間も含めて1区間");
        run_once(&store, &uids, Some(1), false, &spam(0.9));
        assert_eq!(ranges(&store), vec![(1, 9)]);

        // 昇順の通常実行でも 1 区間にまとまる。
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);
        run_once(&store, &uids, None, false, &spam(0.9));
        assert_eq!(ranges(&store), vec![(1, 9)]);
    }

    #[test]
    fn uid_validity_change_discards_previous_ranges() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let mut r = ProcessedRanges::default();
        r.insert(1, 10);
        store.save_progress(&account, &r, 99).unwrap(); // fake は 42 を返す

        // 番号体系が変わったので、以前の区間 (1〜10) は無効: UID 5, 6 も処理される。
        let (summary, _) = run_once(&store, &[5, 6], None, false, &spam(0.9));
        assert_eq!(summary.moved, 2);
        assert_eq!(ranges(&store), vec![(1, 6)]);
        assert_eq!(reload(&store).uid_validity, 42);
    }

    /// 実行方法を細かく指定して、処理を1回行う。
    fn run_with(
        store: &dyn Store,
        uids: &[u32],
        classifier: &dyn EmailClassifier,
        options: RunOptions,
        may_start_from_scratch: bool,
    ) -> Result<PipelineSummary> {
        let addr = spawn_fake_server(fake_messages(uids));
        let mut imap_conn = connect_plain(addr, "user@example.com", "hunter2").unwrap();
        let mailbox = imap_conn.select("INBOX").unwrap();
        let categories = vec![spam_category(0.5)];
        let context = ClassificationContext {
            categories: &categories,
            questions: &build_questions(&categories),
            classifier,
            options,
            may_start_from_scratch,
        };
        process_selected_account(store, &mut imap_conn, mailbox, &reload(store), &context)
    }

    #[test]
    fn uid_validity_change_stops_when_starting_from_scratch_is_not_allowed() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let mut r = ProcessedRanges::default();
        r.insert(1, 10);
        store.save_progress(&account, &r, 99).unwrap(); // fake は 42 を返す
        store.record_retry(&account, 3, "e", unix_now()).unwrap();

        let run = || run_with(&store, &[5, 6], &spam(0.9), RunOptions::default(), false);
        assert!(matches!(
            run(),
            Err(CoreError::UidValidityChanged {
                old: 99,
                new: 42,
                ..
            })
        ));
        // 何も処理せず、記録も変えない。
        assert!(store.list_recent_logs(None, 10).unwrap().is_empty());
        assert_eq!(ranges(&store), vec![(1, 10)]);
        assert_eq!(reload(&store).uid_validity, 99);
        assert_eq!(store.list_retries(&account).unwrap().len(), 1);

        // 初期化すれば再開できる。
        mark(&store, &[5, 6], 42).unwrap();
        assert_eq!(run().unwrap().moved, 0);
    }

    /// 1通目の分類中に、制限時間 (`stop_at`) を過ぎる分類器。
    struct SlowClassifier(Instant);
    impl EmailClassifier for SlowClassifier {
        fn classify(
            &self,
            state: &EmailState,
            questions: &[ClassificationQuestion],
        ) -> Result<Vec<ClassificationAnswer>> {
            std::thread::sleep(self.0.saturating_duration_since(Instant::now()));
            spam(0.9).classify(state, questions)
        }
    }

    #[test]
    fn stops_between_messages_when_time_is_up_and_resumes_next_time() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_account(&store);
        let stop_at = Instant::now() + std::time::Duration::from_secs(1);
        let options = RunOptions {
            stop_at: Some(stop_at),
            ..RunOptions::default()
        };

        let uids = [1, 2, 3];
        let summary = run_with(&store, &uids, &SlowClassifier(stop_at), options, true).unwrap();
        assert_eq!((summary.moved, summary.errors), (1, 0));
        assert_eq!(ranges(&store), vec![(1, 1)]);

        // 既に過ぎていれば、1通も処理しない。
        let summary = run_with(&store, &uids, &spam(0.9), options, true).unwrap();
        assert_eq!(summary.moved, 0);

        let summary = run_with(&store, &uids, &spam(0.9), RunOptions::default(), true).unwrap();
        assert_eq!(summary.moved, 2);
        assert_eq!(ranges(&store), vec![(1, 3)]);
    }

    #[test]
    fn with_causes_includes_the_underlying_error() {
        let error = CoreError::Io(std::io::Error::other("connection refused"));
        assert_eq!(with_causes(&error), "I/O エラー: connection refused");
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

    /// `--limit` なしで1回分の処理を行う (受信箱は (UID, 本文) で指定)。
    fn run_bodies(
        store: &dyn Store,
        inbox: &[(u32, &'static str)],
        classifier: &dyn EmailClassifier,
    ) -> PipelineSummary {
        run_bodies_limited(store, inbox, None, classifier)
    }

    fn run_bodies_limited(
        store: &dyn Store,
        inbox: &[(u32, &'static str)],
        limit: Option<usize>,
        classifier: &dyn EmailClassifier,
    ) -> PipelineSummary {
        let inbox = inbox
            .iter()
            .map(|&(uid, body)| FakeMessage {
                uid,
                body,
                ..FakeMessage::default()
            })
            .collect();
        run_with_inbox(store, inbox, limit, false, classifier).0
    }

    fn up_to(uid: u32) -> ProcessedRanges {
        let mut ranges = ProcessedRanges::default();
        ranges.insert(1, uid);
        ranges
    }

    fn pending_uids(store: &dyn Store, account: &Account) -> Vec<u32> {
        let pending = store.list_retries(account).unwrap();
        pending.iter().map(|r| r.message_uid).collect()
    }

    #[test]
    fn one_failing_message_does_not_block_the_rest() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let inbox = [(2, "ok"), (3, "poison"), (4, "ok"), (5, "ok")];

        let summary = run_bodies(&store, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (3, 1));
        assert_eq!(ranges(&store), vec![(1, 5)]);
        assert_eq!(pending_uids(&store, &account), vec![3]);

        let logs = store.list_recent_logs(Some(&account), 10).unwrap();
        let failed = logs.iter().find(|l| l.message_uid == 3).unwrap();
        assert_eq!(failed.status, "error");
        assert!(failed.error_message.is_some());

        // 次回は失敗分だけを再試行し、処理済みのメールは分類し直さない。
        let summary = run_bodies(&store, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (0, 1));
        assert_eq!(store.list_retries(&account).unwrap()[0].attempts, 2);
    }

    #[test]
    fn retry_that_succeeds_is_removed_from_pending() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        run_bodies(&store, &[(2, "poison"), (3, "ok")], &PoisonClassifier);
        assert_eq!(pending_uids(&store, &account), vec![2]);

        let recovered = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.9,
        }]);
        let summary = run_bodies(&store, &[(2, "poison"), (3, "ok")], &recovered);
        assert_eq!((summary.moved, summary.errors), (1, 0));
        assert!(pending_uids(&store, &account).is_empty());
    }

    #[test]
    fn retry_is_dropped_when_message_left_the_folder() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        run_bodies(&store, &[(2, "poison"), (3, "ok")], &PoisonClassifier);

        let summary = run_bodies(&store, &[(3, "ok")], &PoisonClassifier);
        assert_eq!(summary.errors, 0);
        assert!(pending_uids(&store, &account).is_empty());
    }

    #[test]
    fn long_outage_does_not_pile_up_pending_messages_and_recovers() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let inbox: Vec<(u32, &'static str)> = (2..12).map(|uid| (uid, "ok")).collect();

        // 3件連続の失敗で打ち切る。
        assert_eq!(run_bodies(&store, &inbox, &ErroringClassifier).errors, 3);
        assert_eq!(pending_uids(&store, &account), vec![2, 3, 4]);

        // 障害が続く間は、再試行3件と新着1件を試すだけで先へ進まない。
        for _ in 0..3 {
            assert_eq!(run_bodies(&store, &inbox, &ErroringClassifier).errors, 4);
            assert_eq!(pending_uids(&store, &account), vec![2, 3, 4]);
            assert_eq!(ranges(&store), vec![(1, 4)]);
        }

        // 復旧したら全件処理される。
        let summary = run_bodies(&store, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (10, 0));
        assert_eq!(ranges(&store), vec![(1, 11)]);
        assert!(pending_uids(&store, &account).is_empty());
    }

    #[test]
    fn new_mail_is_processed_even_when_three_pending_messages_keep_failing() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let mut inbox = vec![(2, "poison"), (3, "poison"), (4, "poison")];
        run_bodies(&store, &inbox, &PoisonClassifier);

        inbox.extend([(5, "ok"), (6, "ok")]);
        let summary = run_bodies(&store, &inbox, &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (2, 3));
        assert_eq!(ranges(&store), vec![(1, 6)]);
        assert_eq!(pending_uids(&store, &account), vec![2, 3, 4]);
    }

    #[test]
    fn rate_limit_stops_immediately_without_counting_as_failure() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);

        let summary = run_bodies(&store, &[(2, "a"), (3, "b")], &RateLimitedClassifier);
        assert_eq!(summary.errors, 1);
        assert!(ranges(&store).is_empty());
        assert!(pending_uids(&store, &account).is_empty());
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
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        store.save_progress(&account, &up_to(2), 42).unwrap();
        for _ in 1..MAX_ATTEMPTS {
            store.record_retry(&account, 2, "old", 0).unwrap();
        }

        let inbox = [(2, "poison")];
        assert_eq!(run_bodies(&store, &inbox, &PoisonClassifier).errors, 1);
        assert!(pending_uids(&store, &account).is_empty());
        assert_eq!(run_bodies(&store, &inbox, &PoisonClassifier).errors, 0);
    }

    #[test]
    fn uid_validity_change_discards_pending_retries() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        // fake サーバーの UIDVALIDITY は 42。
        store.save_progress(&account, &up_to(9), 41).unwrap();
        store.record_retry(&account, 9, "old", 0).unwrap();

        let summary = run_bodies(&store, &[(2, "ok")], &PoisonClassifier);
        assert_eq!((summary.skipped, summary.errors), (1, 0));
        assert_eq!(ranges(&store), vec![(1, 2)]);
        assert!(pending_uids(&store, &account).is_empty());
    }

    #[test]
    fn limited_run_records_failures_and_retries_them_outside_the_limit() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let inbox = [(10, "ok"), (20, "ok"), (30, "poison"), (40, "ok")];

        // 新しい方から 40, 30。30 は失敗するが、再試行待ちとして先へ進む。
        let s = run_bodies_limited(&store, &inbox, Some(2), &PoisonClassifier);
        assert_eq!((s.skipped, s.errors), (1, 1));
        assert_eq!(ranges(&store), vec![(30, 40)]);
        assert_eq!(pending_uids(&store, &account), vec![30]);

        // 次回は 30 の再試行に加えて、未処理の 20, 10 を処理する。
        let s = run_bodies_limited(&store, &inbox, Some(2), &PoisonClassifier);
        assert_eq!((s.skipped, s.errors), (2, 1));
        assert_eq!(ranges(&store), vec![(1, 40)]);
        assert_eq!(pending_uids(&store, &account), vec![30]);
    }

    #[test]
    fn limited_run_stopped_by_an_outage_keeps_the_rest_unprocessed() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let uids: Vec<u32> = (1..=10).collect();

        let (s, _) = run_once(&store, &uids, Some(8), false, &ErroringClassifier);
        assert_eq!(s.errors, 3);
        assert_eq!(ranges(&store), vec![(8, 10)]);
        assert_eq!(pending_uids(&store, &account), vec![8, 9, 10]);

        // 復旧後は再試行分と残りが、それぞれ1回ずつ処理される。
        let (_, entries) = run_once(&store, &uids, None, false, &spam(0.9));
        assert_eq!(moved(&entries), (1..=10).collect::<Vec<i64>>());
        assert_eq!(ranges(&store), vec![(1, 10)]);
        assert!(pending_uids(&store, &account).is_empty());
    }

    #[test]
    fn dry_run_failure_changes_nothing() {
        let store = SqliteStore::open_in_memory().unwrap();
        let account = seed_account(&store);
        let (s, entries) = run_once(&store, &[2], None, true, &ErroringClassifier);
        assert_eq!(s.errors, 1);
        assert!(entries.is_empty());
        assert!(ranges(&store).is_empty());
        assert!(pending_uids(&store, &account).is_empty());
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
