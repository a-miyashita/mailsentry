//! スケジューラ (Windows タスクスケジューラ / Linux cron) への登録
//! (docs/specs/04-scheduling.md)。
//!
//! 文字列/コマンド引数の組み立てロジックはプラットフォームに依らず常に
//! コンパイル・テストできるようにしてある。実際に OS のコマンド
//! (`crontab` / `schtasks`) を呼び出す部分だけを、実行時に対象 OS で
//! 分岐させている (`install`/`uninstall`/`status`)。
//! Windows 側は実機での検証がまだ済んでいない
//! (docs/plans/01-mvp-implementation-plan.md Phase 7 参照)。

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

/// mailsentry が管理する行であることを示す目印。この文字列を含む行だけを
/// 追加・更新・削除の対象にする。
pub const MARKER: &str = "# mailsentry-sorter (managed by mailsentry-cli; do not edit this line)";

pub const TASK_NAME: &str = "MailSentry Sorter";

const DEFAULT_INTERVAL_MINUTES: u32 = 15;

/// `install` の結果、実際に何を登録した (または登録予定な) かを表す。
pub struct InstallPlan {
    /// 人間向けの表示 (cron エントリ、または schtasks コマンド)。
    pub description: String,
}

/// 現在の実行ファイルと同じディレクトリにある `mailsentry-sorter` を既定の
/// パスとする (パッケージング時は同じ bin ディレクトリに配置される想定。
/// `cargo run`/`cargo build` の場合も target ディレクトリ内で成立する)。
pub fn default_sorter_path() -> Result<PathBuf> {
    let current = std::env::current_exe().context("自身の実行ファイルパスの取得に失敗しました")?;
    let dir = current
        .parent()
        .context("実行ファイルの親ディレクトリを特定できませんでした")?;
    let file_name = if cfg!(windows) {
        "mailsentry-sorter.exe"
    } else {
        "mailsentry-sorter"
    };
    Ok(dir.join(file_name))
}

/// `settings.poll_interval_minutes` の既定値。
pub fn default_interval_minutes() -> u32 {
    DEFAULT_INTERVAL_MINUTES
}

// ---------------------------------------------------------------------
// Linux: cron
// ---------------------------------------------------------------------

/// crontab に追加する1行を組み立てる。
pub fn build_cron_line(
    sorter_path: &Path,
    config_dir: &Path,
    interval_minutes: u32,
    log_path: &Path,
) -> String {
    format!(
        "*/{interval} * * * * {sorter} --config-dir {config} >> {log} 2>&1 {marker}",
        interval = interval_minutes,
        sorter = shell_quote(sorter_path),
        config = shell_quote(config_dir),
        log = shell_quote(log_path),
        marker = MARKER,
    )
}

/// パスをシェルのシングルクォート文字列として安全に埋め込む。
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// 既存の crontab 内容に、マーカー付きの行を追加または置換する
/// (既存のマーカー行があれば新しい内容で置き換える)。
pub fn merge_crontab(existing: &str, new_line: &str) -> String {
    let mut lines: Vec<&str> = existing.lines().filter(|l| !l.contains(MARKER)).collect();
    lines.push(new_line);
    let mut result = lines.join("\n");
    result.push('\n');
    result
}

/// マーカー付きの行を crontab 内容から取り除く。取り除いた場合は
/// `(新しい内容, true)`、対象が無かった場合は `(元の内容, false)` を返す。
pub fn remove_from_crontab(existing: &str) -> (String, bool) {
    let mut removed = false;
    let lines: Vec<&str> = existing
        .lines()
        .filter(|l| {
            let is_marker = l.contains(MARKER);
            removed |= is_marker;
            !is_marker
        })
        .collect();
    let mut result = lines.join("\n");
    if !result.is_empty() {
        result.push('\n');
    }
    (result, removed)
}

/// マーカー付きの行を crontab 内容から探して返す。
pub fn find_in_crontab(existing: &str) -> Option<&str> {
    existing.lines().find(|l| l.contains(MARKER))
}

/// 現在の crontab 内容を読み取る。crontab が未設定の場合は空文字列を返す。
fn read_crontab() -> Result<String> {
    let output = Command::new("crontab").arg("-l").output().context(
        "`crontab` コマンドの実行に失敗しました (インストールされていない可能性があります)",
    )?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.to_lowercase().contains("no crontab") {
            Ok(String::new())
        } else {
            bail!("`crontab -l` に失敗しました: {stderr}");
        }
    }
}

fn write_crontab(content: &str) -> Result<()> {
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()
        .context("`crontab -` の起動に失敗しました")?;
    child
        .stdin
        .take()
        .expect("stdin は Stdio::piped() で確保済み")
        .write_all(content.as_bytes())
        .context("crontab への書き込みに失敗しました")?;
    let status = child
        .wait()
        .context("crontab コマンドの終了待機に失敗しました")?;
    if !status.success() {
        bail!(
            "crontab の更新に失敗しました (終了コード: {:?})",
            status.code()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Windows: schtasks
// ---------------------------------------------------------------------

pub fn build_schtasks_create_args(
    sorter_path: &Path,
    config_dir: &Path,
    interval_minutes: u32,
) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/TR".to_string(),
        format!(
            "\"{}\" --config-dir \"{}\"",
            sorter_path.display(),
            config_dir.display()
        ),
        "/SC".to_string(),
        "MINUTE".to_string(),
        "/MO".to_string(),
        interval_minutes.to_string(),
        "/RL".to_string(),
        "LIMITED".to_string(),
        "/F".to_string(),
    ]
}

pub fn build_schtasks_delete_args() -> Vec<String> {
    vec![
        "/Delete".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
        "/F".to_string(),
    ]
}

pub fn build_schtasks_query_args() -> Vec<String> {
    vec![
        "/Query".to_string(),
        "/TN".to_string(),
        TASK_NAME.to_string(),
    ]
}

fn run_schtasks(args: &[String]) -> Result<std::process::Output> {
    Command::new("schtasks")
        .args(args)
        .output()
        .context("`schtasks` コマンドの実行に失敗しました")
}

// ---------------------------------------------------------------------
// 共通の操作 (OS ごとに実行時分岐)
// ---------------------------------------------------------------------

/// 登録する。`apply` が false の場合は内容を組み立てて表示するだけで、
/// 実際の登録は行わない (`--print-only`)。
pub fn install(
    sorter_path: &Path,
    config_dir: &Path,
    log_path: &Path,
    interval_minutes: u32,
    apply: bool,
) -> Result<InstallPlan> {
    if cfg!(target_os = "windows") {
        let args = build_schtasks_create_args(sorter_path, config_dir, interval_minutes);
        let description = format!("schtasks {}", args.join(" "));
        if apply {
            let output = run_schtasks(&args)?;
            if !output.status.success() {
                bail!(
                    "タスクの登録に失敗しました: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        Ok(InstallPlan { description })
    } else {
        let line = build_cron_line(sorter_path, config_dir, interval_minutes, log_path);
        if apply {
            let existing = read_crontab()?;
            let merged = merge_crontab(&existing, &line);
            write_crontab(&merged)?;
        }
        Ok(InstallPlan { description: line })
    }
}

/// 登録済みかどうか、登録内容とともに返す。
pub fn status() -> Result<Option<String>> {
    if cfg!(target_os = "windows") {
        let args = build_schtasks_query_args();
        let output = run_schtasks(&args)?;
        if output.status.success() {
            Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
        } else {
            Ok(None)
        }
    } else {
        let existing = read_crontab()?;
        Ok(find_in_crontab(&existing).map(str::to_string))
    }
}

/// 登録を解除する。何かを削除した場合 true を返す。
pub fn uninstall() -> Result<bool> {
    if cfg!(target_os = "windows") {
        let args = build_schtasks_delete_args();
        let output = run_schtasks(&args)?;
        Ok(output.status.success())
    } else {
        let existing = read_crontab()?;
        let (updated, removed) = remove_from_crontab(&existing);
        if removed {
            write_crontab(&updated)?;
        }
        Ok(removed)
    }
}

/// 標準入力から y/n の確認を取る (既定は N)。
pub fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N]: ");
    io::stdout().flush().ok();
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("入力の読み取りに失敗しました")?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_cron_line_contains_expected_fields() {
        let line = build_cron_line(
            Path::new("/usr/local/bin/mailsentry-sorter"),
            Path::new("/home/user/.mailsentry"),
            15,
            Path::new("/home/user/.mailsentry/logs/cron.log"),
        );
        assert!(line.starts_with("*/15 * * * * "));
        assert!(line.contains("mailsentry-sorter"));
        assert!(line.contains("--config-dir"));
        assert!(line.contains(".mailsentry"));
        assert!(line.contains("cron.log"));
        assert!(line.ends_with(MARKER));
    }

    #[test]
    fn merge_crontab_appends_when_absent() {
        let existing = "0 0 * * * /usr/bin/other-job\n";
        let line = "*/15 * * * * /bin/x -- foo bar";
        // マーカーの無いテスト用の行なので、実際の merge では常に追加される。
        let merged = merge_crontab(existing, &format!("{line} {MARKER}"));
        assert!(merged.contains("other-job"));
        assert!(merged.contains(MARKER));
        assert_eq!(merged.lines().count(), 2);
    }

    #[test]
    fn merge_crontab_replaces_existing_marker_line() {
        let existing = format!("0 0 * * * /usr/bin/other-job\n*/30 * * * * old-command {MARKER}\n");
        let new_line = format!("*/15 * * * * new-command {MARKER}");
        let merged = merge_crontab(&existing, &new_line);

        assert!(merged.contains("other-job"));
        assert!(!merged.contains("old-command"));
        assert!(merged.contains("new-command"));
        assert_eq!(merged.lines().count(), 2);
    }

    #[test]
    fn remove_from_crontab_removes_only_marked_line() {
        let existing = format!("0 0 * * * /usr/bin/other-job\n*/15 * * * * mailsentry {MARKER}\n");
        let (updated, removed) = remove_from_crontab(&existing);

        assert!(removed);
        assert!(updated.contains("other-job"));
        assert!(!updated.contains(MARKER));
    }

    #[test]
    fn remove_from_crontab_is_noop_when_absent() {
        let existing = "0 0 * * * /usr/bin/other-job\n";
        let (updated, removed) = remove_from_crontab(existing);

        assert!(!removed);
        assert_eq!(updated, existing);
    }

    #[test]
    fn find_in_crontab_locates_marker_line() {
        let existing = format!("0 0 * * * /usr/bin/other-job\n*/15 * * * * mailsentry {MARKER}\n");
        let found = find_in_crontab(&existing);
        assert!(found.is_some());
        assert!(found.unwrap().contains("mailsentry"));
    }

    #[test]
    fn build_schtasks_create_args_contains_task_name_and_interval() {
        let args = build_schtasks_create_args(
            Path::new(r"C:\MailSentry\mailsentry-sorter.exe"),
            Path::new(r"C:\Users\me\.mailsentry"),
            20,
        );
        assert!(args.contains(&"/Create".to_string()));
        assert!(args.contains(&TASK_NAME.to_string()));
        assert!(args.contains(&"20".to_string()));
        assert!(args.iter().any(|a| a.contains("mailsentry-sorter.exe")));
    }

    #[test]
    fn build_schtasks_delete_and_query_args_reference_task_name() {
        assert!(build_schtasks_delete_args().contains(&TASK_NAME.to_string()));
        assert!(build_schtasks_query_args().contains(&TASK_NAME.to_string()));
    }
}
