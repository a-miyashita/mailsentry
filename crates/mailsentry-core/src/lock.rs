//! 多重起動防止用のロックファイル (docs/specs/04-scheduling.md #1)。
//!
//! `mailsentry-sorter` (スケジューラからの定期実行) と `mailsentry-cli run`
//! (手動実行) の両方が同じロックを取得することで、二重実行によるメール状態の
//! 競合 (同じメールを2回移動しようとする、`last_uid` の不整合等) を防ぐ。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::{CoreError, Result};

/// これより古いロックファイルは、プロセスが異常終了して残存したものとみなし
/// 陳腐化ロックとして解除する。
const STALE_AFTER: Duration = Duration::from_secs(30 * 60);

/// 取得中のロックを表す。`Drop` でロックファイルを削除する (RAII)。
#[derive(Debug)]
pub struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// ロックを取得する。既に他プロセスが実行中 (かつロックが陳腐化していない)
/// 場合は `Err(CoreError::LockHeld)` を返す。
pub fn acquire(path: &Path) -> Result<LockGuard> {
    match try_create(path) {
        Ok(()) => {
            return Ok(LockGuard {
                path: path.to_path_buf(),
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(CoreError::Io(e)),
    }

    if is_stale(path) {
        let _ = fs::remove_file(path);
        try_create(path).map_err(CoreError::Io)?;
        return Ok(LockGuard {
            path: path.to_path_buf(),
        });
    }

    Err(CoreError::LockHeld)
}

fn try_create(path: &Path) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let pid = std::process::id();
    let started_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    writeln!(file, "pid={pid}")?;
    writeln!(file, "started_at_unix={started_at_unix}")?;
    Ok(())
}

fn is_stale(path: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(path) else {
        return true;
    };
    let started_at_unix = contents
        .lines()
        .find_map(|line| line.strip_prefix("started_at_unix="))
        .and_then(|v| v.parse::<u64>().ok());

    match started_at_unix {
        Some(secs) => {
            let started = UNIX_EPOCH + Duration::from_secs(secs);
            SystemTime::now()
                .duration_since(started)
                .map(|age| age > STALE_AFTER)
                .unwrap_or(false)
        }
        // 解釈できない内容のロックファイルは陳腐化扱いにして解除する。
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn acquire_then_release_allows_reacquiring() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("mailsentry.lock");

        {
            let _guard = acquire(&lock_path).unwrap();
            assert!(lock_path.exists());
        }
        assert!(!lock_path.exists());

        let _guard2 = acquire(&lock_path).unwrap();
    }

    #[test]
    fn second_acquire_fails_while_first_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("mailsentry.lock");

        let _guard = acquire(&lock_path).unwrap();
        let err = acquire(&lock_path).unwrap_err();
        assert!(matches!(err, CoreError::LockHeld));
    }

    #[test]
    fn stale_lock_is_taken_over() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("mailsentry.lock");

        // 1時間前に開始したように見せかけた、陳腐化ロックファイルを用意する。
        let stale_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 3600;
        {
            let mut f = File::create(&lock_path).unwrap();
            writeln!(f, "pid=999999").unwrap();
            writeln!(f, "started_at_unix={stale_unix}").unwrap();
        }

        // 陳腐化ロックは奪取して取得できる。
        let _guard = acquire(&lock_path).unwrap();
    }

    #[test]
    fn malformed_lock_file_is_treated_as_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join("mailsentry.lock");
        fs::write(&lock_path, "not a valid lock file").unwrap();

        let _guard = acquire(&lock_path).unwrap();
    }
}
