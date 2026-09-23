//! IMAP 接続・フォルダ操作 (docs/specs/01-architecture.md の `imap_client` モジュール)。
//!
//! TLS には `rustls` (純 Rust 実装) を使い、`native-tls` 経由の OpenSSL への
//! 動的リンクを避ける (docs/adrs/0001-storage-engine.md と同じ方針)。
//!
//! フォルダ間の移動は IMAP の `MOVE` 拡張 (RFC 6851) がすべてのサーバーで
//! 使えるとは限らないため、`COPY` + `\Deleted` フラグ付与 + `EXPUNGE` の
//! 組み合わせで実装している (docs/specs/01-architecture.md #3)。
//!
//! ヘッダー・本文の文字コード変換 (RFC 2047 の `=?UTF-8?B?...?=` 等) は
//! 簡易的な UTF-8 lossy 変換に留めている。正しいデコードは Phase 3
//! (Jev へ渡すテキストの正規化) で対応する。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use imap_proto::types::{Address, Envelope};

use crate::error::{CoreError, Result};

/// IMAP 接続に必要な情報。パスワードは復号済みの平文で渡すこと
/// (復号は呼び出し側が [`crate::secret::SecretBox`] で行う)。
pub struct ImapAccount {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

/// `rustls` で確立した TLS 接続の型。
pub type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// 確立済みの IMAP セッション。ストリーム型 `T` に対して汎用化してあり、
/// テストでは TLS を介さないプレーンな `TcpStream` 接続にも使える。
pub struct ImapConnection<T: Read + Write> {
    session: imap::Session<T>,
}

#[derive(Debug, Clone, Copy)]
pub struct MailboxInfo {
    pub uid_validity: u32,
    pub exists: u32,
}

/// `fetch_since_uid` で取得したメール1件分。
#[derive(Debug, Clone)]
pub struct FetchedMessage {
    pub uid: u32,
    pub message_id: Option<String>,
    pub subject: Option<String>,
    pub from: Option<String>,
    /// ヘッダー部分 (`BODY.PEEK[HEADER]`)。
    pub header: String,
    /// 本文部分 (`BODY.PEEK[TEXT]`)。
    pub body: String,
}

/// TLS (rustls) 経由で IMAP サーバーに接続し、ログインする。
pub fn connect(account: &ImapAccount) -> Result<ImapConnection<TlsStream>> {
    let mut root_store = rustls::RootCertStore::empty();
    let native_certs = rustls_native_certs::load_native_certs().map_err(|source| {
        CoreError::Tls(format!(
            "システムのルート証明書の読み込みに失敗しました: {source}"
        ))
    })?;
    for cert in native_certs {
        root_store
            .add(&rustls::Certificate(cert.0))
            .map_err(|source| {
                CoreError::Tls(format!("ルート証明書の登録に失敗しました: {source}"))
            })?;
    }

    let tls_config = rustls::ClientConfig::builder()
        .with_safe_defaults()
        .with_root_certificates(root_store)
        .with_no_client_auth();

    let server_name = rustls::ServerName::try_from(account.host.as_str())
        .map_err(|_| CoreError::Tls(format!("不正なホスト名です: {}", account.host)))?;

    let tcp = TcpStream::connect((account.host.as_str(), account.port))?;
    let tls_conn = rustls::ClientConnection::new(Arc::new(tls_config), server_name)
        .map_err(|source| CoreError::Tls(source.to_string()))?;
    let stream = rustls::StreamOwned::new(tls_conn, tcp);

    let mut client = imap::Client::new(stream);
    client.read_greeting().map_err(|source| {
        CoreError::Imap(format!("サーバーからの応答取得に失敗しました: {source}"))
    })?;

    let session = client
        .login(&account.username, &account.password)
        .map_err(|(source, _client)| CoreError::ImapLogin(source.to_string()))?;

    Ok(ImapConnection { session })
}

impl<T: Read + Write> ImapConnection<T> {
    /// サーバー上のフォルダ (メールボックス) 名を列挙する。
    pub fn list_folders(&mut self) -> Result<Vec<String>> {
        let pattern = quote_string("*");
        let folders = self
            .session
            .list(None, Some(pattern.as_str()))
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        Ok(folders.iter().map(|f| f.name().to_string()).collect())
    }

    pub fn folder_exists(&mut self, folder: &str) -> Result<bool> {
        let pattern = quote_string(folder);
        let folders = self
            .session
            .list(None, Some(pattern.as_str()))
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        Ok(!folders.is_empty())
    }

    pub fn create_folder(&mut self, folder: &str) -> Result<()> {
        self.session
            .create(folder)
            .map_err(|e| CoreError::Imap(e.to_string()))
    }

    /// フォルダを選択し、UIDVALIDITY・メール件数を返す。
    pub fn select(&mut self, folder: &str) -> Result<MailboxInfo> {
        let mailbox = self
            .session
            .select(folder)
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        Ok(MailboxInfo {
            uid_validity: mailbox.uid_validity.unwrap_or(0),
            exists: mailbox.exists,
        })
    }

    /// 選択中のフォルダから `since_uid` より大きい UID のメールを取得する
    /// (呼び出し前に [`Self::select`] していること)。`BODY.PEEK` を使うため
    /// `\Seen` フラグは変化しない。
    pub fn fetch_since_uid(&mut self, since_uid: u32) -> Result<Vec<FetchedMessage>> {
        let range = format!("{}:*", since_uid.saturating_add(1));
        let fetches = self
            .session
            .uid_fetch(&range, "(ENVELOPE BODY.PEEK[HEADER] BODY.PEEK[TEXT])")
            .map_err(|e| CoreError::Imap(e.to_string()))?;

        let mut messages = Vec::new();
        for fetch in fetches.iter() {
            let Some(uid) = fetch.uid else { continue };
            // フォルダが空の場合など、サーバー実装によっては範囲外の応答が
            // 返ることがあるため、念のため二重にフィルタする。
            if uid <= since_uid {
                continue;
            }

            let envelope = fetch.envelope();
            messages.push(FetchedMessage {
                uid,
                message_id: envelope.and_then(envelope_message_id),
                subject: envelope.and_then(envelope_subject),
                from: envelope.and_then(envelope_from),
                header: fetch.header().map(decode_lossy).unwrap_or_default(),
                body: fetch.text().map(decode_lossy).unwrap_or_default(),
            });
        }
        Ok(messages)
    }

    /// メールを `target_folder` へ移動する。
    /// `create_if_missing` が false でフォルダが存在しない場合はエラーになる。
    pub fn move_message(
        &mut self,
        uid: u32,
        target_folder: &str,
        create_if_missing: bool,
    ) -> Result<()> {
        if !self.folder_exists(target_folder)? {
            if create_if_missing {
                self.create_folder(target_folder)?;
            } else {
                return Err(CoreError::ImapFolderNotFound {
                    folder: target_folder.to_string(),
                });
            }
        }

        let uid_str = uid.to_string();
        self.session
            .uid_copy(&uid_str, target_folder)
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        // uid_store/expunge は変更されたメッセージ一覧を返すが、ここでは不要。
        let _ = self
            .session
            .uid_store(&uid_str, "+FLAGS (\\Deleted)")
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        let _ = self
            .session
            .expunge()
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        Ok(())
    }

    pub fn logout(mut self) -> Result<()> {
        self.session
            .logout()
            .map_err(|e| CoreError::Imap(e.to_string()))
    }
}

fn envelope_subject(envelope: &Envelope<'_>) -> Option<String> {
    envelope.subject.map(decode_lossy)
}

fn envelope_message_id(envelope: &Envelope<'_>) -> Option<String> {
    envelope.message_id.map(decode_lossy)
}

fn envelope_from(envelope: &Envelope<'_>) -> Option<String> {
    envelope
        .from
        .as_ref()
        .and_then(|addrs| addrs.first())
        .map(format_address)
}

fn format_address(addr: &Address<'_>) -> String {
    let mailbox = addr.mailbox.map(decode_lossy).unwrap_or_default();
    let host = addr.host.map(decode_lossy).unwrap_or_default();
    let email = format!("{mailbox}@{host}");
    match addr.name.map(decode_lossy) {
        Some(name) if !name.is_empty() => format!("{name} <{email}>"),
        _ => email,
    }
}

fn decode_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `LIST` コマンドの mailbox-pattern 引数用に IMAP のクォート文字列
/// (`"..."`、`\` と `"` をエスケープ) を組み立てる。`imap` クレートの `select`/
/// `create` とは異なり `list` はパターンを自動でクォートしないため、
/// こちらで明示的に行う。
fn quote_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// テスト用の fake IMAP サーバー・接続ヘルパー。`imap_client` 自身のテストに
/// 加え、`pipeline` モジュールの結合テストからも再利用する
/// (`crate::imap_client::test_support` として参照する)。
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

    /// テスト専用: TLS を介さずプレーンな TCP で接続する
    /// (fake サーバーとのやり取りを検証するため)。
    pub(crate) fn connect_plain(
        addr: std::net::SocketAddr,
        username: &str,
        password: &str,
    ) -> Result<ImapConnection<TcpStream>> {
        let tcp = TcpStream::connect(addr)?;
        let mut client = imap::Client::new(tcp);
        client
            .read_greeting()
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        let session = client
            .login(username, password)
            .map_err(|(e, _client)| CoreError::ImapLogin(e.to_string()))?;
        Ok(ImapConnection { session })
    }

    /// fake サーバーが `UID FETCH` に応答するメッセージ1件分。
    #[derive(Clone)]
    pub(crate) struct FakeMessage {
        pub uid: u32,
        pub subject: &'static str,
        pub from_name: &'static str,
        pub from_mailbox: &'static str,
        pub from_host: &'static str,
        pub header: &'static str,
        pub body: &'static str,
    }

    impl Default for FakeMessage {
        fn default() -> Self {
            Self {
                uid: 2,
                subject: "hello",
                from_name: "Alice",
                from_mailbox: "alice",
                from_host: "example.com",
                header: "From: Alice <alice@example.com>\r\nSubject: hello\r\n",
                body: "This is the body.",
            }
        }
    }

    /// 最小限の IMAP4rev1 応答を返す fake サーバー。
    /// LOGIN / SELECT / LIST / UID FETCH / UID COPY / UID STORE / EXPUNGE /
    /// LOGOUT に対して、テストが必要とする範囲だけ応答する。`UID FETCH` は
    /// 要求された範囲に関わらず `messages` を全件返す (呼び出し側の
    /// `fetch_since_uid` が自前で範囲外の UID を捨てるため、テストでは
    /// これで十分)。
    pub(crate) fn spawn_fake_server(messages: Vec<FakeMessage>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);

            write_line(&mut writer, "* OK fake IMAP ready");

            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let line = line.trim_end();
                if line.is_empty() {
                    continue;
                }
                let mut parts = line.splitn(2, ' ');
                let tag = parts.next().unwrap_or("*");
                let rest = parts.next().unwrap_or("");
                let upper = rest.to_ascii_uppercase();

                if upper.starts_with("LOGIN") {
                    write_line(&mut writer, &format!("{tag} OK LOGIN completed"));
                } else if upper.starts_with("SELECT") {
                    write_line(&mut writer, "* 3 EXISTS");
                    write_line(&mut writer, "* 0 RECENT");
                    write_line(&mut writer, "* OK [UIDVALIDITY 42] UIDs valid");
                    write_line(&mut writer, "* OK [UIDNEXT 4] Predicted next UID");
                    write_line(
                        &mut writer,
                        &format!("{tag} OK [READ-WRITE] SELECT completed"),
                    );
                } else if upper.starts_with("LIST") {
                    let pattern = extract_last_quoted(rest).unwrap_or("*");
                    for name in ["INBOX", "Junk"] {
                        if pattern == "*" || pattern == name {
                            write_line(
                                &mut writer,
                                &format!("* LIST (\\HasNoChildren) \"/\" \"{name}\""),
                            );
                        }
                    }
                    write_line(&mut writer, &format!("{tag} OK LIST completed"));
                } else if upper.starts_with("UID FETCH") {
                    for (idx, msg) in messages.iter().enumerate() {
                        write_line(
                            &mut writer,
                            &format!(
                                "* {seq} FETCH (UID {uid} ENVELOPE (\"Mon, 1 Jan 2024 00:00:00 +0000\" \
                                 \"{subject}\" ((\"{from_name}\" NIL \"{from_mailbox}\" \"{from_host}\")) \
                                 NIL NIL NIL NIL NIL NIL NIL) BODY[HEADER] {{{header_len}}}",
                                seq = idx + 1,
                                uid = msg.uid,
                                subject = msg.subject,
                                from_name = msg.from_name,
                                from_mailbox = msg.from_mailbox,
                                from_host = msg.from_host,
                                header_len = msg.header.len(),
                            ),
                        );
                        write_raw(&mut writer, msg.header);
                        write_line(&mut writer, &format!(" BODY[TEXT] {{{}}}", msg.body.len()));
                        write_raw(&mut writer, msg.body);
                        write_line(&mut writer, ")");
                    }
                    write_line(&mut writer, &format!("{tag} OK UID FETCH completed"));
                } else if upper.starts_with("CREATE") {
                    write_line(&mut writer, &format!("{tag} OK CREATE completed"));
                } else if upper.starts_with("UID COPY") {
                    write_line(&mut writer, &format!("{tag} OK UID COPY completed"));
                } else if upper.starts_with("UID STORE") {
                    write_line(&mut writer, &format!("{tag} OK UID STORE completed"));
                } else if upper.starts_with("EXPUNGE") {
                    write_line(&mut writer, &format!("{tag} OK EXPUNGE completed"));
                } else if upper.starts_with("LOGOUT") {
                    write_line(&mut writer, "* BYE logging out");
                    write_line(&mut writer, &format!("{tag} OK LOGOUT completed"));
                    break;
                } else {
                    write_line(&mut writer, &format!("{tag} BAD unknown command"));
                }
            }
        });

        addr
    }

    fn write_line(writer: &mut impl Write, line: &str) {
        writer.write_all(line.as_bytes()).unwrap();
        writer.write_all(b"\r\n").unwrap();
        writer.flush().unwrap();
    }

    fn write_raw(writer: &mut impl Write, data: &str) {
        writer.write_all(data.as_bytes()).unwrap();
        writer.flush().unwrap();
    }

    /// `LIST "" "INBOX"` のような行から末尾の引用文字列 (パターン) を取り出す。
    fn extract_last_quoted(s: &str) -> Option<&str> {
        let parts: Vec<&str> = s.split('"').collect();
        parts
            .len()
            .checked_sub(2)
            .and_then(|i| parts.get(i))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_support::{connect_plain, spawn_fake_server, FakeMessage};

    fn connect(addr: std::net::SocketAddr) -> Result<ImapConnection<TcpStream>> {
        connect_plain(addr, "user@example.com", "hunter2")
    }

    #[test]
    fn login_select_list_and_logout_against_fake_server() {
        let addr = spawn_fake_server(vec![FakeMessage::default()]);
        let mut conn = connect(addr).unwrap();

        let folders = conn.list_folders().unwrap();
        assert!(folders.contains(&"INBOX".to_string()));
        assert!(folders.contains(&"Junk".to_string()));

        let mailbox = conn.select("INBOX").unwrap();
        assert_eq!(mailbox.uid_validity, 42);
        assert_eq!(mailbox.exists, 3);

        conn.logout().unwrap();
    }

    #[test]
    fn fetch_since_uid_parses_envelope_and_body() {
        let addr = spawn_fake_server(vec![FakeMessage::default()]);
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        let messages = conn.fetch_since_uid(1).unwrap();
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.uid, 2);
        assert_eq!(msg.subject.as_deref(), Some("hello"));
        assert_eq!(msg.from.as_deref(), Some("Alice <alice@example.com>"));
        assert!(msg.header.contains("Subject: hello"));
        assert!(msg.body.contains("This is the body."));
    }

    #[test]
    fn folder_exists_true_for_known_folder_false_for_unknown() {
        let addr = spawn_fake_server(vec![FakeMessage::default()]);
        let mut conn = connect(addr).unwrap();

        assert!(conn.folder_exists("INBOX").unwrap());
        assert!(!conn.folder_exists("NoSuchFolder").unwrap());
    }

    #[test]
    fn move_message_to_existing_folder_succeeds() {
        let addr = spawn_fake_server(vec![FakeMessage::default()]);
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        conn.move_message(2, "Junk", false).unwrap();
    }

    #[test]
    fn move_message_creates_missing_folder_when_allowed() {
        let addr = spawn_fake_server(vec![FakeMessage::default()]);
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        conn.move_message(2, "NewFolder", true).unwrap();
    }

    #[test]
    fn move_message_fails_when_folder_missing_and_not_allowed() {
        let addr = spawn_fake_server(vec![FakeMessage::default()]);
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        let err = conn.move_message(2, "NewFolder", false).unwrap_err();
        assert!(matches!(err, CoreError::ImapFolderNotFound { .. }));
    }
}
