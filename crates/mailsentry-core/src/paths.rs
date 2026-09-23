use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{CoreError, Result};

/// MailSentry の設定・データ格納ディレクトリ (既定: `~/.mailsentry`) を表す。
///
/// XDG Base Directory 等の OS 規約には従わず、常にホームディレクトリ直下の
/// 固定名ディレクトリを使う (docs/specs/00-overview.md #4)。
#[derive(Debug, Clone)]
pub struct MailSentryPaths {
    root: PathBuf,
}

impl MailSentryPaths {
    /// ユーザーのホームディレクトリ配下の `.mailsentry` を指す値を作る。
    /// ディレクトリの作成は行わない ([`Self::ensure_created`] を別途呼ぶこと)。
    pub fn resolve() -> Result<Self> {
        let home = home::home_dir().ok_or(CoreError::HomeDirNotFound)?;
        Ok(Self {
            root: home.join(".mailsentry"),
        })
    }

    /// 明示的なルートディレクトリを指定して構築する
    /// (`--config-dir` オプションやテストで使用)。
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("mailsentry.db")
    }

    pub fn secret_key_path(&self) -> PathBuf {
        self.root.join("secret.key")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join("mailsentry.lock")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// ディレクトリが存在しなければ作成し、Linux では所有者のみアクセス可能な
    /// パーミッション (0700) を設定する。Windows ではユーザープロファイル配下の
    /// 既定 ACL に委ね、明示的な変更は行わない (docs/adrs/0003-secret-storage.md)。
    pub fn ensure_created(&self) -> Result<()> {
        ensure_dir(&self.root)?;
        ensure_dir(&self.logs_dir())?;
        Ok(())
    }
}

fn ensure_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::create_dir_all(path).map_err(|source| CoreError::ConfigDirCreate {
            path: path.to_path_buf(),
            source,
        })?;
    }
    set_dir_private(path)
}

#[cfg(unix)]
pub(crate) fn set_dir_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| {
        CoreError::SetPermissions {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(not(unix))]
pub(crate) fn set_dir_private(_path: &Path) -> Result<()> {
    Ok(())
}

/// DB ファイルや鍵ファイルなど、機微情報を含むファイルに対して
/// Linux では `0600` を設定する。Windows では既定 ACL に委ねる。
#[cfg(unix)]
pub(crate) fn set_file_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        CoreError::SetPermissions {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(not(unix))]
pub(crate) fn set_file_private(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative_to_root() {
        let paths = MailSentryPaths::with_root("/tmp/example/.mailsentry");
        assert_eq!(
            paths.db_path(),
            Path::new("/tmp/example/.mailsentry/mailsentry.db")
        );
        assert_eq!(
            paths.secret_key_path(),
            Path::new("/tmp/example/.mailsentry/secret.key")
        );
        assert_eq!(
            paths.lock_path(),
            Path::new("/tmp/example/.mailsentry/mailsentry.lock")
        );
    }

    #[test]
    fn ensure_created_makes_root_and_logs_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".mailsentry");
        let paths = MailSentryPaths::with_root(&root);

        paths.ensure_created().unwrap();

        assert!(paths.root().is_dir());
        assert!(paths.logs_dir().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_created_sets_0700_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".mailsentry");
        let paths = MailSentryPaths::with_root(&root);
        paths.ensure_created().unwrap();

        let mode = fs::metadata(paths.root()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
