//! MailSentry の共通ライブラリ。
//!
//! 振り分けプログラム (`mailsentry-sorter`) と設定プログラム (`mailsentry-cli`、
//! および将来の `mailsentry-gui`) の両方から利用される、設定ディレクトリ解決・
//! DB アクセス・シークレット管理を提供する。IMAP/Jev 連携は Phase 2/3 で
//! 本クレートに追加される予定。
//!
//! 詳細仕様は `docs/specs/`、設計判断の根拠は `docs/adrs/` を参照。

pub mod accounts;
pub mod categories;
pub mod db;
pub mod error;
pub mod imap_client;
pub mod log;
pub mod models;
pub mod paths;
pub mod secret;
pub mod settings;

pub use error::{CoreError, Result};
pub use paths::MailSentryPaths;
