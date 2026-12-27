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
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use imap_proto::types::{Address, Envelope};

use crate::error::{CoreError, Result};
use crate::mime;

/// 接続の確立を待つ時間の上限 (アドレス1つあたり)。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// データが届かない (送れない) 状態を待つ時間の上限。
const IO_TIMEOUT: Duration = Duration::from_secs(60);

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

/// `fetch_message` で取得したメール1件分。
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

    let tcp = connect_tcp(&account.host, account.port)?;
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

/// 応答しないサーバーを待ち続けないよう、時間制限を付けて接続する。
fn connect_tcp(host: &str, port: u16) -> Result<TcpStream> {
    let mut last_error = std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("ホスト '{host}' のアドレスが見つかりません"),
    );
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(tcp) => {
                tcp.set_read_timeout(Some(IO_TIMEOUT))?;
                tcp.set_write_timeout(Some(IO_TIMEOUT))?;
                return Ok(tcp);
            }
            Err(e) => last_error = e,
        }
    }
    Err(last_error.into())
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

    /// 選択中のフォルダにある、`since_uid` より大きい UID の一覧を昇順で返す
    /// (呼び出し前に [`Self::select`] していること)。UID 以外は転送しないため、
    /// 未処理メールが大量にあっても軽い。
    pub fn list_uids_since(&mut self, since_uid: u32) -> Result<Vec<u32>> {
        let query = format!("UID {}:*", since_uid.saturating_add(1));
        let found = self
            .session
            .uid_search(&query)
            .map_err(|e| CoreError::Imap(e.to_string()))?;
        // `N:*` は N が現在の最大 UID より大きいと、サーバーによっては最大 UID の
        // メール1通を返す (RFC 3501 の `*` の解釈) ため、範囲外は自前で捨てる。
        let mut uids: Vec<u32> = found.into_iter().filter(|&u| u > since_uid).collect();
        uids.sort_unstable();
        Ok(uids)
    }

    /// 指定した UID のメールの本文・ヘッダーを取得する (呼び出し前に
    /// [`Self::select`] していること)。メールが存在しなければ `None` を返す。
    /// `BODY.PEEK` を使うため `\Seen` は変化しない。
    ///
    /// 添付ファイルを含む全体をメモリに載せるため、複数件をまとめて取得する
    /// 手段は用意していない。
    pub fn fetch_message(&mut self, uid: u32) -> Result<Option<FetchedMessage>> {
        let fetches = self
            .session
            .uid_fetch(
                uid.to_string(),
                "(ENVELOPE BODY.PEEK[HEADER] BODY.PEEK[TEXT])",
            )
            .map_err(|e| CoreError::Imap(e.to_string()))?;

        // 他のメールのフラグ変更などが、応答に混ざることがある (RFC 3501 #7)。
        let message = fetches.iter().find(|f| f.uid == Some(uid)).map(|fetch| {
            let envelope = fetch.envelope();
            FetchedMessage {
                uid,
                message_id: envelope.and_then(envelope_message_id),
                subject: envelope.and_then(envelope_subject),
                from: envelope.and_then(envelope_from),
                header: fetch.header().map(<[u8]>::to_vec).unwrap_or_default(),
                body: fetch.text().map(<[u8]>::to_vec).unwrap_or_default(),
            }
        });
        Ok(message)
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
    use std::sync::Mutex;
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
    /// LOGIN / SELECT / LIST / UID SEARCH / UID FETCH / UID COPY / UID STORE /
    /// EXPUNGE / LOGOUT に対して、テストが必要とする範囲だけ応答する。
    /// COPY / EXPUNGE には成功を返すだけで、受信箱の内容は変化しない。
    pub(crate) fn spawn_fake_server(messages: Vec<FakeMessage>) -> std::net::SocketAddr {
        spawn_recording_server(messages).0
    }

    /// [`spawn_fake_server`] に加え、受け取ったコマンド (タグを除く) の記録を返す。
    pub(crate) fn spawn_recording_server(
        messages: Vec<FakeMessage>,
    ) -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&commands);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // 応答を細かく分けて書くため、Nagle と遅延 ACK でテストが遅くならないようにする。
            stream.set_nodelay(true).unwrap();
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
                recorder.lock().unwrap().push(rest.to_string());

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
                } else if upper.starts_with("UID SEARCH") {
                    // `UID SEARCH UID <lo>:*` -> lo 以上の UID を返す。
                    let lo = rest
                        .split_whitespace()
                        .last()
                        .and_then(|range| range.split(':').next())
                        .and_then(|n| n.parse::<u32>().ok())
                        .unwrap_or(1);
                    let uids: Vec<String> = messages
                        .iter()
                        .filter(|m| m.uid >= lo)
                        .map(|m| m.uid.to_string())
                        .collect();
                    if uids.is_empty() {
                        write_line(&mut writer, "* SEARCH");
                    } else {
                        write_line(&mut writer, &format!("* SEARCH {}", uids.join(" ")));
                    }
                    write_line(&mut writer, &format!("{tag} OK UID SEARCH completed"));
                } else if upper.starts_with("UID FETCH") {
                    // `UID FETCH <set> (...)`: カンマ区切りの UID だけ返す。
                    let requested: Vec<u32> = rest
                        .split_whitespace()
                        .nth(2)
                        .unwrap_or("")
                        .split(',')
                        .filter_map(|n| n.parse().ok())
                        .collect();
                    for (idx, msg) in messages
                        .iter()
                        .filter(|m| requested.contains(&m.uid))
                        .enumerate()
                    {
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

        (addr, commands)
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
    fn connect_tcp_sets_timeouts() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = connect_tcp("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
        assert_eq!(tcp.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(tcp.write_timeout().unwrap(), Some(IO_TIMEOUT));
    }

    #[test]
    fn fetch_message_parses_envelope_and_body() {
        let addr = spawn_fake_server(vec![FakeMessage::default()]);
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        let msg = conn.fetch_message(2).unwrap().unwrap();
        assert_eq!(msg.uid, 2);
        assert_eq!(msg.subject.as_deref(), Some("hello"));
        assert_eq!(msg.from.as_deref(), Some("Alice <alice@example.com>"));
        assert_eq!(
            msg.raw(),
            b"From: Alice <alice@example.com>\r\nSubject: hello\r\n\r\nThis is the body."
        );
    }

    fn many(uids: &[u32]) -> Vec<FakeMessage> {
        uids.iter()
            .map(|&uid| FakeMessage {
                uid,
                ..FakeMessage::default()
            })
            .collect()
    }

    #[test]
    fn list_uids_since_returns_sorted_uids_above_the_watermark() {
        let addr = spawn_fake_server(many(&[30, 10, 20, 40]));
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        assert_eq!(conn.list_uids_since(0).unwrap(), vec![10, 20, 30, 40]);
        assert_eq!(conn.list_uids_since(20).unwrap(), vec![30, 40]);
        // 範囲外 (最大 UID 以上) は空 (サーバーが最大 UID を返しても捨てる)。
        assert!(conn.list_uids_since(40).unwrap().is_empty());
    }

    #[test]
    fn fetch_message_returns_only_the_requested_uid() {
        let addr = spawn_fake_server(many(&[1, 2, 3]));
        let mut conn = connect(addr).unwrap();
        conn.select("INBOX").unwrap();

        assert_eq!(conn.fetch_message(3).unwrap().unwrap().uid, 3);
        assert!(conn.fetch_message(999).unwrap().is_none());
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
