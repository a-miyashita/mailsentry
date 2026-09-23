//! IMAP で取得した生のメールを、Jev に渡す [`EmailState`] へ整形する。
//!
//! 生のヘッダー/本文をそのまま渡すと、`From: =?UTF-8?B?...?=` のような
//! RFC 2047 エンコード済みの表示名や、base64/quoted-printable・HTML のままの
//! 本文が Jev に届き、なりすましの判別などの精度が落ちる。ここで MIME を解釈し、
//! 判定に有用なヘッダーだけをデコードして取り出し、本文をプレーンテキスト化する。

use mail_parser::{Address, MessageParser, MimeHeaders};

use crate::jev_client::EmailState;

/// 判定材料として Jev に渡す、デコード不要な (ほぼ ASCII の) ヘッダー。
/// 送信元の真正性 (SPF/DKIM/DMARC 結果や封筒送信元) を示す。
const RAW_HEADERS: &[&str] = &["Return-Path", "Authentication-Results", "Received-SPF"];

/// `BODY[HEADER]` と `BODY[TEXT]` の生バイト列から [`EmailState`] を組み立てる。
/// MIME として解釈できない場合は、生データを緩やかに文字列化して渡す。
pub fn build_email_state(header: &[u8], body: &[u8]) -> EmailState {
    let mut raw = Vec::with_capacity(header.len() + body.len());
    raw.extend_from_slice(header);
    raw.extend_from_slice(body);

    let Some(message) = MessageParser::default().parse(&raw) else {
        return EmailState {
            headers: String::from_utf8_lossy(header).into_owned(),
            body: String::from_utf8_lossy(body).into_owned(),
        };
    };

    let mut headers = String::new();
    push_address(&mut headers, "From", message.from());
    push_address(&mut headers, "Reply-To", message.reply_to());
    push_address(&mut headers, "To", message.to());
    if let Some(subject) = message.subject() {
        push_line(&mut headers, "Subject", subject);
    }
    if let Some(date) = message.date() {
        push_line(&mut headers, "Date", &date.to_rfc3339());
    }
    for name in RAW_HEADERS {
        if let Some(value) = message.header_raw(*name) {
            push_line(&mut headers, name, value);
        }
    }
    let attachments: Vec<String> = message
        .attachments()
        .map(|part| part.attachment_name().unwrap_or("(名前なし)").to_string())
        .collect();
    if !attachments.is_empty() {
        push_line(&mut headers, "Attachments", &attachments.join(", "));
    }

    let mut text_parts = Vec::new();
    let mut pos = 0;
    while let Some(text) = message.body_text(pos) {
        text_parts.push(text.into_owned());
        pos += 1;
    }

    EmailState {
        headers: headers.trim_end().to_string(),
        body: text_parts.join("\n\n"),
    }
}

fn push_line(out: &mut String, name: &str, value: &str) {
    // ヘッダーの折り返し (CRLF + 空白) は1行にまとめる。
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    out.push_str(name);
    out.push_str(": ");
    out.push_str(&value);
    out.push('\n');
}

fn push_address(out: &mut String, name: &str, address: Option<&Address<'_>>) {
    let Some(address) = address else { return };
    let rendered: Vec<String> = address
        .iter()
        .map(|addr| match (addr.name(), addr.address()) {
            (Some(n), Some(a)) => format!("{n} <{a}>"),
            (None, Some(a)) => a.to_string(),
            (Some(n), None) => n.to_string(),
            (None, None) => String::new(),
        })
        .filter(|s| !s.is_empty())
        .collect();
    if !rendered.is_empty() {
        push_line(out, name, &rendered.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(raw: &str) -> (Vec<u8>, Vec<u8>) {
        let (h, b) = raw.split_once("\r\n\r\n").unwrap();
        (format!("{h}\r\n\r\n").into_bytes(), b.as_bytes().to_vec())
    }

    #[test]
    fn decodes_encoded_display_name_and_subject() {
        // "アマゾン" / "お知らせ" を UTF-8 base64 の RFC 2047 でエンコード。
        let raw = "From: =?UTF-8?B?44Ki44Oe44K+44Oz?= <spoofed@random-sender-host.example>\r\n\
                   Subject: =?UTF-8?B?44GK55+l44KJ44Gb?=\r\n\
                   Content-Type: text/plain; charset=UTF-8\r\n\r\nhello";
        let (h, b) = split(raw);
        let state = build_email_state(&h, &b);
        assert!(state
            .headers
            .contains("From: アマゾン <spoofed@random-sender-host.example>"));
        assert!(state.headers.contains("Subject: お知らせ"));
        assert_eq!(state.body, "hello");
    }

    #[test]
    fn decodes_iso_2022_jp_body_and_quoted_printable() {
        // "こんにちは" の ISO-2022-JP (7bit)。
        let raw = "From: a@example.com\r\n\
                   Content-Type: text/plain; charset=ISO-2022-JP\r\n\
                   Content-Transfer-Encoding: 7bit\r\n\r\n\
                   \x1b$B$3$s$K$A$O\x1b(B";
        let (h, b) = split(raw);
        assert_eq!(build_email_state(&h, &b).body.trim(), "こんにちは");

        let raw = "From: a@example.com\r\n\
                   Content-Type: text/plain; charset=UTF-8\r\n\
                   Content-Transfer-Encoding: quoted-printable\r\n\r\n\
                   =E3=81=93=E3=82=93=E3=81=AB=E3=81=A1=E3=81=AF";
        let (h, b) = split(raw);
        assert_eq!(build_email_state(&h, &b).body.trim(), "こんにちは");
    }

    #[test]
    fn html_only_body_is_converted_to_plain_text() {
        let raw = "From: a@example.com\r\n\
                   Content-Type: text/html; charset=UTF-8\r\n\r\n\
                   <html><body><p>Click <a href=\"http://evil.example/x\">here</a></p></body></html>";
        let (h, b) = split(raw);
        let state = build_email_state(&h, &b);
        assert!(state.body.contains("Click"));
        assert!(!state.body.contains("<p>"));
    }

    #[test]
    fn multipart_alternative_uses_text_part_and_lists_attachments() {
        let raw = "From: a@example.com\r\n\
                   Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n\
                   --outer\r\n\
                   Content-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n\
                   --inner\r\nContent-Type: text/plain\r\n\r\nplain body\r\n\
                   --inner\r\nContent-Type: text/html\r\n\r\n<p>html body</p>\r\n\
                   --inner--\r\n\
                   --outer\r\n\
                   Content-Type: application/pdf; name=\"invoice.pdf\"\r\n\
                   Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n\
                   Content-Transfer-Encoding: base64\r\n\r\nJVBERi0=\r\n\
                   --outer--\r\n";
        let (h, b) = split(raw);
        let state = build_email_state(&h, &b);
        assert_eq!(state.body.trim(), "plain body");
        assert!(state.headers.contains("Attachments: invoice.pdf"));
    }

    #[test]
    fn keeps_authentication_headers_on_one_line() {
        let raw = "From: a@example.com\r\n\
                   Return-Path: <bounce@other.example>\r\n\
                   Authentication-Results: mx.example.com;\r\n\
                   \tspf=fail smtp.mailfrom=other.example;\r\n\
                   \tdmarc=fail\r\n\
                   Content-Type: text/plain\r\n\r\nbody";
        let (h, b) = split(raw);
        let state = build_email_state(&h, &b);
        assert!(state
            .headers
            .contains("Return-Path: <bounce@other.example>"));
        assert!(state
            .headers
            .contains("Authentication-Results: mx.example.com; spf=fail smtp.mailfrom=other.example; dmarc=fail"));
    }

    #[test]
    fn empty_input_yields_empty_state() {
        let state = build_email_state(b"", b"");
        assert!(state.headers.is_empty());
        assert!(state.body.is_empty());
    }
}
