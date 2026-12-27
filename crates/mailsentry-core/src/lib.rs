//! MailSentry の共通ライブラリ。
//!
//! 振り分けプログラム (`mailsentry-sorter`) と設定プログラム (`mailsentry-cli`、
//! および将来の `mailsentry-gui`) の両方から利用される、設定ディレクトリ解決・
//! DB アクセス・シークレット管理・IMAP/Jev 連携・振り分けロジックを提供する。
//!
//! 詳細仕様は `docs/specs/`、設計判断の根拠は `docs/adrs/` を参照。

pub mod accounts;
pub mod categories;
pub mod db;
#[cfg(feature = "aws")]
pub mod dynamodb_store;
pub mod error;
pub mod imap_client;
pub mod jev_client;
pub mod lock;
pub mod log;
pub mod mime;
pub mod models;
pub mod paths;
pub mod pipeline;
pub mod presets;
pub mod processed;
pub mod provision;
pub mod retries;
pub mod secret;
pub mod settings;
pub mod sorting;
#[cfg(feature = "aws")]
pub mod ssm_secrets;
pub mod store;
#[cfg(test)]
mod store_contract;

#[cfg(feature = "aws")]
pub use dynamodb_store::DynamoDbStore;
pub use error::{CoreError, Result};
pub use paths::MailSentryPaths;
pub use secret::SecretResolver;
#[cfg(feature = "aws")]
pub use ssm_secrets::SsmSecrets;
pub use store::{SqliteStore, Store};
