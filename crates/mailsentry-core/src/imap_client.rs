//! IMAP 接続・フォルダ操作 (docs/specs/01-architecture.md の `imap_client` モジュール)。
//!
//! TLS には `rustls` (純 Rust 実装) を使い、`native-tls` 経由の OpenSSL への
//! 動的リンクを避ける (docs/adrs/0001-storage-engine.md と同じ方針)。
//!
//! フォルダ間の移動は IMAP の `MOVE` 拡張 (RFC 6851) がすべてのサーバーで
//! 使えるとは限らないため、`COPY` + `\Deleted` フラグ付与 + `EXPUNGE` の
//! 組み合わせで実装している (docs/specs/01-architecture.md #3)。
//!
//! 本文は受信したバイト列のまま保持する (文字コードが UTF-8 とは限らないため)。
//! MIME・文字コードのデコードは [`crate::mime`] が担う。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use imap_proto::types::{Address, Envelope};

use crate::error::{CoreError, Result};
use crate::mime;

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
    /// ヘッダー部分 (`BODY.PEEK[HEADER]`) の生データ。
    pub header: Vec<u8>,
    /// 本文部分 (`BODY.PEEK[TEXT]`) の生データ。
    pub body: Vec<u8>,
}

impl FetchedMessage {
    /// ヘッダーと本文を結合した、メール全体の生データを返す。
    pub fn raw(&self) -> Vec<u8> {
        let mut raw = Vec::with_capacity(self.header.len() + self.body.len() + 2);
        raw.extend_from_slice(&self.header);
        // 通常 BODY[HEADER] は末尾の空行を含むが、含めないサーバーにも備える。
        if !raw.ends_with(b"\r\n\r\n") && !raw.ends_with(b"\n\n") {
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(&self.body);
        raw
    }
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
        let mut messages = self.fetch(&format!("{}:*", since_uid.saturating_add(1)))?;
        // フォルダが空の場合など、サーバー実装によっては範囲外の応答が
        // 返ることがあるため、念のため二重にフィルタする。
        messages.retain(|m| m.uid > since_uid);
        Ok(messages)
    }

    /// 選択中のフォルダから、指定した UID のメールを取得する。
    /// 既に移動・削除されて存在しない UID は、結果に含まれない。
    pub fn fetch_uids(&mut self, uids: &[u32]) -> Result<Vec<FetchedMessage>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let set = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut messages = self.fetch(&set)?;
        messages.retain(|m| uids.contains(&m.uid));
        Ok(messages)
    }

    fn fetch(&mut self, uid_set: &str) -> Result<Vec<FetchedMessage>> {
        let fetches = self
            .session
            .uid_fetch(uid_set, "(ENVELOPE BODY.PEEK[HEADER] BODY.PEEK[TEXT])")
            .map_err(|e| CoreError::Imap(e.to_string()))?;

        let mut messages = Vec::new();
        for fetch in fetches.iter() {
            let Some(uid) = fetch.uid else { continue };
            let envelope = fetch.envelope();
            messages.push(FetchedMessage {
                uid,
                message_id: envelope.and_then(envelope_message_id),
                subject: envelope.and_then(envelope_subject),
                from: envelope.and_then(envelope_from),
                header: fetch.header().map(<[u8]>::to_vec).unwrap_or_default(),
                body: fetch.text().map(<[u8]>::to_vec).unwrap_or_default(),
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
    envelope.subject.map(mime::decode_header_value)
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
    match addr.name.map(mime::decode_header_value) {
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

    /// 最小限の IMAP4rev1 応答を返す fake サーバー。
    /// LOGIN / SELECT / LIST / UID FETCH / UID COPY / UID STORE / EXPUNGE /
    /// LOGOUT に対して、テストが必要とする範囲だけ応答する。
    pub(crate) fn spawn_fake_server() -> std::net::SocketAddr {
        spawn_fake_server_with(&[(2, "This is the body.")])
    }

    /// 受信箱に指定した (UID, 本文) のメールがある fake サーバーを起動する。
    /// COPY / EXPUNGE には成功を返すだけで、受信箱の内容は変化しない。
    pub(crate) fn spawn_fake_server_with(inbox: &[(u32, &str)]) -> std::net::SocketAddr {
        let inbox: Vec<(u32, String)> = inbox
            .iter()
            .map(|(uid, text)| (*uid, text.to_string()))
            .collect();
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
                    let set = rest.split(' ').nth(2).unwrap_or("");
                    for (uid, text) in select_uids(&inbox, set) {
                        write_message(&mut writer, *uid, text);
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

    /// `UID FETCH` の対象を選ぶ。実サーバーと同じく、`n:*` は該当が無くても
    /// 末尾の1通を返す (RFC 3501 #6.4.8)。
    fn select_uids<'a>(inbox: &'a [(u32, String)], set: &str) -> Vec<&'a (u32, String)> {
        match set.strip_suffix(":*") {
            Some(from) => {
                let from: u32 = from.parse().unwrap();
                let last = inbox.last().map(|(uid, _)| *uid);
                inbox
                    .iter()
                    .filter(|(uid, _)| *uid >= from || Some(*uid) == last)
                    .collect()
            }
            None => {
                let uids: Vec<u32> = set.split(',').map(|u| u.parse().unwrap()).collect();
                inbox.iter().filter(|(uid, _)| uids.contains(uid)).collect()
            }
        }
    }

    fn write_message(writer: &mut impl Write, uid: u32, text: &str) {
        let header = "From: Alice <alice@example.com>\r\nSubject: hello\r\n";
        write_line(
            writer,
            &format!(
                "* 1 FETCH (UID {uid} ENVELOPE (\"Mon, 1 Jan 2024 00:00:00 +0000\" \
                 \"hello\" ((\"Alice\" NIL \"alice\" \"example.com\")) NIL NIL NIL \
                 NIL NIL NIL NIL) BODY[HEADER] {{{}}}",
                header.len()
            ),
        );
        write_raw(writer, header);
        write_line(writer, &format!(" BODY[TEXT] {{{}}}", text.len()));
        write_raw(writer, text);
        write_line(writer, ")");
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
    use test_support::{connect_plain, spawn_fake_server, spawn_fake_server_with};

    fn connect(addr: std::net::SocketAddr) -> Result<ImapConnection<TcpStream>> {
        connect_plain(addr, "user@example.com", "hunter2")
    }

    #[test]
    fn login_select_list_and_logout_against_fake_server() {
        let addr = spawn_fake_server();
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
        let addr = spawn_fake_server();
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        let messages = conn.fetch_since_uid(1).unwrap();
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.uid, 2);
        assert_eq!(msg.subject.as_deref(), Some("hello"));
        assert_eq!(msg.from.as_deref(), Some("Alice <alice@example.com>"));
        assert_eq!(
            msg.raw(),
            b"From: Alice <alice@example.com>\r\nSubject: hello\r\n\r\nThis is the body."
        );
    }

    #[test]
    fn fetch_uids_returns_only_requested_and_existing_messages() {
        let addr = spawn_fake_server_with(&[(2, "two"), (5, "five"), (9, "nine")]);
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        assert!(conn.fetch_uids(&[]).unwrap().is_empty());
        let uids: Vec<u32> = conn
            .fetch_uids(&[2, 7, 9])
            .unwrap()
            .iter()
            .map(|m| m.uid)
            .collect();
        assert_eq!(uids, vec![2, 9]);
    }

    #[test]
    fn folder_exists_true_for_known_folder_false_for_unknown() {
        let addr = spawn_fake_server();
        let mut conn = connect(addr).unwrap();

        assert!(conn.folder_exists("INBOX").unwrap());
        assert!(!conn.folder_exists("NoSuchFolder").unwrap());
    }

    #[test]
    fn move_message_to_existing_folder_succeeds() {
        let addr = spawn_fake_server();
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        conn.move_message(2, "Junk", false).unwrap();
    }

    #[test]
    fn move_message_creates_missing_folder_when_allowed() {
        let addr = spawn_fake_server();
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        conn.move_message(2, "NewFolder", true).unwrap();
    }

    #[test]
    fn move_message_fails_when_folder_missing_and_not_allowed() {
        let addr = spawn_fake_server();
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        let err = conn.move_message(2, "NewFolder", false).unwrap_err();
        assert!(matches!(err, CoreError::ImapFolderNotFound { .. }));
    }
}
