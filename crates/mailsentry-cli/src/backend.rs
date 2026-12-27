//! 設定・処理状態の保存先と、それに対応するシークレット・ロックの扱い。

use std::marker::PhantomData;

use anyhow::{bail, Context, Result};
#[cfg(feature = "aws")]
use mailsentry_core::dynamodb_store::DynamoDbLock;
use mailsentry_core::secret::SecretBox;
use mailsentry_core::{lock, CoreError, MailSentryPaths, SecretResolver, SqliteStore, Store};
#[cfg(feature = "aws")]
use mailsentry_core::{DynamoDbStore, SsmSecrets};

/// DynamoDB のロックの有効期間。異常終了で残っても、これを過ぎれば取得できる。
#[cfg(feature = "aws")]
const LOCK_LEASE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// 取得中のロック。破棄すると解放される。
pub enum LockGuard<'a> {
    Local(#[allow(dead_code)] lock::LockGuard, PhantomData<&'a ()>),
    #[cfg(feature = "aws")]
    Aws(#[allow(dead_code)] DynamoDbLock<'a>),
}

pub enum Backend {
    /// `~/.mailsentry` の SQLite・鍵ファイル・ロックファイル。
    Local {
        paths: MailSentryPaths,
        store: SqliteStore,
        secret_box: SecretBox,
    },
    /// DynamoDB と SSM Parameter Store。ローカルのファイルは使わない。
    #[cfg(feature = "aws")]
    Aws {
        store: DynamoDbStore,
        secrets: SsmSecrets,
    },
}

impl Backend {
    pub fn local(paths: MailSentryPaths) -> Result<Self> {
        paths.ensure_created()?;
        Ok(Self::Local {
            store: SqliteStore::open(&paths.db_path())?,
            secret_box: SecretBox::load_or_create(&paths.secret_key_path())?,
            paths,
        })
    }

    #[cfg(feature = "aws")]
    pub fn dynamodb(table: String) -> Result<Self> {
        Ok(Self::Aws {
            store: DynamoDbStore::connect(table)?,
            secrets: SsmSecrets::connect()?,
        })
    }

    /// 指定を無視して SQLite を使うと誤った場所に書き込むため、エラーにする。
    #[cfg(not(feature = "aws"))]
    pub fn dynamodb(_table: String) -> Result<Self> {
        bail!(
            "この mailsentry-cli は DynamoDB に対応していません。\
             `--features aws` を付けてビルドしたものを使ってください。"
        )
    }

    pub fn store(&self) -> &dyn Store {
        match self {
            Self::Local { store, .. } => store,
            #[cfg(feature = "aws")]
            Self::Aws { store, .. } => store,
        }
    }

    pub fn secrets(&self) -> &dyn SecretResolver {
        match self {
            Self::Local { secret_box, .. } => secret_box,
            #[cfg(feature = "aws")]
            Self::Aws { secrets, .. } => secrets,
        }
    }

    /// ローカルのファイルを使う場合だけ、その場所を返す。
    pub fn local_paths(&self) -> Option<&MailSentryPaths> {
        match self {
            Self::Local { paths, .. } => Some(paths),
            #[cfg(feature = "aws")]
            Self::Aws { .. } => None,
        }
    }

    /// 振り分け処理と競合する操作の前に、ロックを取得する。
    pub fn acquire_lock(&self) -> Result<LockGuard<'_>> {
        let acquired = match self {
            Self::Local { paths, .. } => {
                lock::acquire(&paths.lock_path()).map(|guard| LockGuard::Local(guard, PhantomData))
            }
            #[cfg(feature = "aws")]
            Self::Aws { store, .. } => store.acquire_lock(LOCK_LEASE).map(LockGuard::Aws),
        };
        match acquired {
            Err(CoreError::LockHeld) => {
                bail!("既に振り分け処理が実行中です (別プロセスがロックを保持しています)。")
            }
            other => Ok(other?),
        }
    }

    /// 保存先に記録する、シークレットへの参照を作る。
    ///
    /// ローカルでは `value` (省略時は対話入力) を暗号化したもの、DynamoDB では
    /// `parameter` (SSM パラメータの名前) をそのまま使う。
    pub fn secret_ref(
        &self,
        value: Option<String>,
        parameter: Option<String>,
        label: &str,
    ) -> Result<String> {
        match self {
            Self::Local { secret_box, .. } => {
                if parameter.is_some() {
                    bail!("SSM パラメータは、DynamoDB を使う場合にのみ指定できます。");
                }
                let value = match value {
                    Some(value) => value,
                    None => rpassword::prompt_password(format!("{label}: "))
                        .with_context(|| format!("{label}の入力に失敗しました"))?,
                };
                Ok(secret_box.encrypt(&value)?)
            }
            #[cfg(feature = "aws")]
            Self::Aws { .. } => {
                if value.is_some() {
                    bail!(
                        "DynamoDB を使う場合、{label}は直接指定できません。\
                         SSM Parameter Store に保存し、パラメータの名前を指定してください。"
                    );
                }
                parameter.with_context(|| {
                    format!("{label}を保存した SSM パラメータの名前を指定してください。")
                })
            }
        }
    }
}
