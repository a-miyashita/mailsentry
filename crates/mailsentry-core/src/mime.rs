//! 受信メール (RFC 5322 / MIME) を、分類器へ渡せるテキストへ正規化する
//! (docs/specs/03-classification-jev.md #2)。
//!
//! 生のメールは本文が base64 / quoted-printable で符号化され、文字コードも
//! UTF-8 とは限らない (日本語では ISO-2022-JP / Shift_JIS も多い)。生のまま
//! 渡すと分類器には意味のない文字列に見えるため、ここで必ずデコードする。

use mail_parser::decoders::html::html_to_text;
use mail_parser::{Message, MessageParser};

use crate::jev_client::EmailState;

/// 分類の手がかりになるヘッダーだけを、この順序で渡す。
/// `Received` や `DKIM-Signature` 等は長いだけで判定に寄与しないため除く。
const RELEVANT_HEADERS: &[&str] = &[
    "From",
    "Reply-To",
    "Return-Path",
    "To",
    "Cc",
    "Subject",
    "Date",
    "List-Id",
    "List-Unsubscribe",
    "Precedence",
    "Authentication-Results",
    "Received-SPF",
];

/// ヘッダー1件あたりの上限文字数 (宛先が大量に並ぶメール等への対策)。
const MAX_HEADER_CHARS: usize = 1_000;

/// text/plain がこの文字数未満なら、「HTML 対応ソフトでご覧ください」のような
/// 形だけの代替本文の可能性があるとみて HTML 側の本文と比べる。
const STUB_TEXT_CHARS: usize = 200;

/// 生のメール全体から、デコード済みの分類用テキストを組み立てる。
/// 壊れたメールでもエラーにはせず、読み取れた範囲を返す。
pub fn to_email_state(raw: &[u8]) -> EmailState {
    let message = MessageParser::default().parse(raw);

    let mut headers = relevant_headers(raw);
    let body = match &message {
        Some(message) => {
            let names: Vec<&str> = message
                .attachments()
                .filter_map(|part| part.attachment_name())
                .collect();
            if !names.is_empty() {
                push_header(&mut headers, "Attachments", &names.join(", "));
            }
            body_text(message)
        }
        None => String::from_utf8_lossy(raw).into_owned(),
    };

    EmailState { headers, body }
}

/// ヘッダーの値に含まれる RFC 2047 の符号化語 (`=?UTF-8?B?...?=` 等) を
/// デコードし、折り返しを解除して1行にする。
pub fn decode_header_value(value: &[u8]) -> String {
    // From 等も非構造化ヘッダー (Subject) として解釈させる。構文の壊れた
    // アドレスでも内容を落とさずに済み、出力も `名前 <addr>` の形を保てる。
    let mut field = b"Subject: ".to_vec();
    field.extend_from_slice(value.trim_ascii());
    field.extend_from_slice(b"\r\n\r\n");

    let decoded = MessageParser::default()
        .parse_headers(&field)
        .and_then(|message| message.subject().map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(value).into_owned());
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn body_text(message: &Message<'_>) -> String {
    let text = join_parts(message.text_bodies().map(|part| part.into_owned()));
    if text.trim().chars().count() >= STUB_TEXT_CHARS {
        return text;
    }
    let html = join_parts(message.html_bodies().map(|part| html_to_text(&part)));
    if html.trim().chars().count() > text.trim().chars().count() {
        html
    } else {
        text
    }
}

fn join_parts(parts: impl Iterator<Item = String>) -> String {
    parts.collect::<Vec<_>>().join("\n")
}

fn relevant_headers(raw: &[u8]) -> String {
    let fields = header_fields(raw);
    let mut result = String::new();
    for wanted in RELEVANT_HEADERS {
        for (name, value) in &fields {
            if name.eq_ignore_ascii_case(wanted.as_bytes()) {
                push_header(&mut result, wanted, &decode_header_value(value));
            }
        }
    }
    result
}

fn push_header(result: &mut String, name: &str, value: &str) {
    result.push_str(name);
    result.push_str(": ");
    result.extend(value.chars().take(MAX_HEADER_CHARS));
    result.push('\n');
}

/// ヘッダー部を (名前, 値) に分割する。折り返し行は直前の値に連結する。
fn header_fields(raw: &[u8]) -> Vec<(&[u8], Vec<u8>)> {
    let mut fields: Vec<(&[u8], Vec<u8>)> = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break; // 空行から先は本文。
        }
        if line[0] == b' ' || line[0] == b'\t' {
            if let Some((_, value)) = fields.last_mut() {
                value.extend_from_slice(b"\r\n");
                value.extend_from_slice(line);
            }
        } else if let Some(colon) = line.iter().position(|&b| b == b':') {
            fields.push((line[..colon].trim_ascii(), line[colon + 1..].to_vec()));
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;

    /// 「請求書を送付します」を ISO-2022-JP で符号化したバイト列。
    const INVOICE_ISO_2022_JP: &[u8] = b"\x1b$B@A5a=q$rAwIU$7$^$9\x1b(B";
    /// 「会議」を Shift_JIS で符号化したバイト列。
    const MEETING_SHIFT_JIS: &[u8] = b"\x89\xef\x8b\x63";

    fn message(headers: &str, body: &[u8]) -> Vec<u8> {
        let mut raw = headers.replace('\n', "\r\n").into_bytes();
        raw.extend_from_slice(b"\r\n\r\n");
        raw.extend_from_slice(body);
        raw
    }

    #[test]
    fn decodes_base64_utf8_body_and_encoded_headers() {
        let subject = BASE64.encode("重要なお知らせ");
        let from = BASE64.encode("山田太郎");
        let raw = message(
            &format!(
                "From: =?UTF-8?B?{from}?= <yamada@example.com>\nSubject: =?UTF-8?B?{subject}?=\n\
                 Content-Type: text/plain; charset=UTF-8\nContent-Transfer-Encoding: base64"
            ),
            BASE64.encode("こんにちは。明日の件です。").as_bytes(),
        );

        let state = to_email_state(&raw);
        assert_eq!(
            state.headers,
            "From: 山田太郎 <yamada@example.com>\nSubject: 重要なお知らせ\n"
        );
        assert_eq!(state.body.trim(), "こんにちは。明日の件です。");
    }

    #[test]
    fn decodes_iso_2022_jp_body_and_subject() {
        let subject = BASE64.encode(INVOICE_ISO_2022_JP);
        let raw = message(
            &format!(
                "Subject: =?ISO-2022-JP?B?{subject}?=\n\
                 Content-Type: text/plain; charset=ISO-2022-JP\nContent-Transfer-Encoding: 7bit"
            ),
            INVOICE_ISO_2022_JP,
        );

        let state = to_email_state(&raw);
        assert_eq!(state.headers, "Subject: 請求書を送付します\n");
        assert_eq!(state.body.trim(), "請求書を送付します");
    }

    #[test]
    fn decodes_shift_jis_quoted_printable() {
        let encoded: String = MEETING_SHIFT_JIS
            .iter()
            .map(|b| format!("={b:02X}"))
            .collect();
        let raw = message(
            "Content-Type: text/plain; charset=Shift_JIS\n\
             Content-Transfer-Encoding: quoted-printable",
            encoded.as_bytes(),
        );
        assert_eq!(to_email_state(&raw).body.trim(), "会議");
    }

    #[test]
    fn html_only_message_becomes_plain_text() {
        let raw = message(
            "Content-Type: text/html; charset=UTF-8",
            "<html><head><style>p{color:red}</style></head>\
             <body><p>セール開催中</p><p>A &amp; B</p></body></html>"
                .as_bytes(),
        );
        let body = to_email_state(&raw).body;
        assert!(body.contains("セール開催中"));
        assert!(body.contains("A & B"));
        assert!(!body.contains('<'));
        assert!(!body.contains("color"));
    }

    fn alternative(text: &str, html: &str) -> Vec<u8> {
        message(
            "Content-Type: multipart/alternative; boundary=b",
            format!(
                "--b\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n{text}\r\n\
                 --b\r\nContent-Type: text/html; charset=UTF-8\r\n\r\n{html}\r\n--b--\r\n"
            )
            .as_bytes(),
        )
    }

    #[test]
    fn multipart_alternative_prefers_text_part() {
        let text = "本文です。".repeat(60);
        let body = to_email_state(&alternative(&text, "<p>HTML 版</p>")).body;
        assert_eq!(body.trim(), text);
    }

    #[test]
    fn stub_text_part_falls_back_to_html() {
        let raw = alternative(
            "HTML 対応ソフトでご覧ください。",
            "<p>本日限り、全品半額のご案内です。詳しくは会員ページをご確認ください。</p>",
        );
        assert!(to_email_state(&raw).body.contains("全品半額"));
    }

    #[test]
    fn attachment_is_listed_by_name_but_its_content_is_not_passed() {
        let content = BASE64.encode("secret-attachment-content");
        let raw = message(
            "Subject: file\nContent-Type: multipart/mixed; boundary=b",
            format!(
                "--b\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n添付します\r\n\
                 --b\r\nContent-Type: application/pdf; name=\"invoice.pdf\"\r\n\
                 Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{content}\r\n--b--\r\n"
            )
            .as_bytes(),
        );
        let state = to_email_state(&raw);
        assert!(state.headers.contains("Attachments: invoice.pdf"));
        assert!(state.body.contains("添付します"));
        assert!(!state.body.contains(&content));
        assert!(!state.body.contains("secret-attachment-content"));
    }

    #[test]
    fn keeps_only_relevant_headers_and_unfolds_them() {
        let raw = message(
            "Received: from a.example by b.example\nSubject: first\n second\n\
             X-Noise: noise\nFrom: a@example.com",
            b"body",
        );
        assert_eq!(
            to_email_state(&raw).headers,
            "From: a@example.com\nSubject: first second\n"
        );
    }

    #[test]
    fn keeps_sender_authentication_headers_on_one_line() {
        let raw = message(
            "From: a@example.com\nReturn-Path: <bounce@other.example>\n\
             Received-SPF: fail (other.example)\n\
             Authentication-Results: mx.example.com;\n\tspf=fail;\n\tdmarc=fail",
            b"body",
        );
        assert_eq!(
            to_email_state(&raw).headers,
            "From: a@example.com\nReturn-Path: <bounce@other.example>\n\
             Authentication-Results: mx.example.com; spf=fail; dmarc=fail\n\
             Received-SPF: fail (other.example)\n"
        );
    }

    #[test]
    fn malformed_input_does_not_panic() {
        for raw in [
            &b""[..],
            b"\r\n\r\n",
            b"\xff\xfe\x00garbage",
            b" folded without a header\r\n\r\nx",
            b"Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n",
            b"Content-Type: text/plain; charset=no-such-charset\r\n\r\nabc",
            b"Subject: =?ISO-2022-JP?B?%%%?=\r\n\r\nabc",
        ] {
            let _ = to_email_state(raw);
        }
    }
}
