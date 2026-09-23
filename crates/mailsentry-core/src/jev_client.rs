//! Jev (TypeSafe AI) によるメール分類の抽象化 (docs/specs/03-classification-jev.md)。
//!
//! **注意:** Jev は 2026年9月にリリースされたばかりの新しいサービスであり、
//! ここでのリクエスト/レスポンス形式は公開情報 (製品サイト・Cloudflare AI
//! ドキュメント等) から組み立てた暫定仕様である。実運用前に必ず TypeSafe AI
//! 公式の API リファレンスと突合すること。[`EmailClassifier`] trait の背後に
//! 実装を隠しているため、スキーマ変更の影響は本ファイル内に閉じ込められる。

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

/// Jev へ渡す1メール分の状態 (ヘッダー + 本文の抜粋)。
#[derive(Debug, Clone)]
pub struct EmailState {
    /// From/Subject/Date などのヘッダー抜粋。
    pub headers: String,
    /// 本文 (プレーンテキスト化・要約済みのものを想定)。
    pub body: String,
}

impl EmailState {
    /// Jev の `state` フィールドに渡す1本のテキストを組み立てる。
    /// コンテキストウィンドウ (約32,000トークン) を超えないよう、本文は
    /// おおまかな文字数上限で切り詰める簡易実装
    /// (正確なトークナイザによる計算は行わない)。
    pub fn to_state_text(&self) -> String {
        const MAX_BODY_CHARS: usize = 20_000;
        let body: String = self.body.chars().take(MAX_BODY_CHARS).collect();
        format!("{}\n\n{}", self.headers, body)
    }
}

/// 1カテゴリ分の判定質問 (`categories.jev_instructions` に対応)。
#[derive(Debug, Clone)]
pub struct ClassificationQuestion {
    pub category_name: String,
    pub instructions: String,
}

/// 判定結果 (カテゴリ名と確率)。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClassificationAnswer {
    pub category_name: String,
    pub probability: f64,
}

/// Jev によるメール分類の抽象インタフェース。
/// 本番実装は [`JevClassifier`]、テスト/ドライラン用に [`MockClassifier`] を使う。
pub trait EmailClassifier {
    fn classify(
        &self,
        state: &EmailState,
        questions: &[ClassificationQuestion],
    ) -> Result<Vec<ClassificationAnswer>>;
}

const DEFAULT_ENDPOINT: &str = "https://api.typesafe.ai/v1/systemone";
const DEFAULT_MODEL: &str = "jev-latest";
const DEFAULT_MAX_ATTEMPTS: u32 = 3;
const DEFAULT_BACKOFF_BASE: Duration = Duration::from_millis(200);

/// TypeSafe AI の Jev API を呼び出す本番実装。
pub struct JevClassifier {
    http: reqwest::blocking::Client,
    endpoint: String,
    api_key: String,
    model: String,
    max_attempts: u32,
    backoff_base: Duration,
}

impl JevClassifier {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            http: reqwest::blocking::Client::new(),
            endpoint: DEFAULT_ENDPOINT.to_string(),
            api_key: api_key.into(),
            model: DEFAULT_MODEL.to_string(),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            backoff_base: DEFAULT_BACKOFF_BASE,
        }
    }

    /// エンドポイントを上書きする (`settings.jev_endpoint` による上書き、
    /// またはテストでのフェイクサーバー指定に使う)。
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }

    pub fn with_backoff_base(mut self, backoff_base: Duration) -> Self {
        self.backoff_base = backoff_base;
        self
    }
}

#[derive(Serialize)]
struct JevQuestion<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    instructions: &'a str,
}

#[derive(Serialize)]
struct JevRequest<'a> {
    model: &'a str,
    state: String,
    questions: BTreeMap<&'a str, JevQuestion<'a>>,
}

#[derive(Deserialize, Debug, Default)]
struct JevResponse {
    #[serde(default)]
    answers: HashMap<String, JevAnswer>,
}

/// 実際の Jev API のレスポンスでは、`noul` (二値確率) 質問の結果は
/// `{"type":"noul","noul":0.98}` のように確率がそのまま数値で入っている
/// (2026-09-23、実 API に対して確認済み。ネストしたオブジェクトではない)。
#[derive(Deserialize, Debug)]
struct JevAnswer {
    noul: Option<f64>,
}

impl EmailClassifier for JevClassifier {
    fn classify(
        &self,
        state: &EmailState,
        questions: &[ClassificationQuestion],
    ) -> Result<Vec<ClassificationAnswer>> {
        if questions.is_empty() {
            return Ok(Vec::new());
        }

        let mut question_map = BTreeMap::new();
        for q in questions {
            question_map.insert(
                q.category_name.as_str(),
                JevQuestion {
                    kind: "noul",
                    instructions: &q.instructions,
                },
            );
        }
        let request_body = JevRequest {
            model: &self.model,
            state: state.to_state_text(),
            questions: question_map,
        };

        let mut attempt = 0u32;
        loop {
            attempt += 1;
            match self.try_classify(&request_body) {
                Ok(answers) => return Ok(answers),
                Err(err) if attempt < self.max_attempts && is_retryable(&err) => {
                    let backoff = self.backoff_base * 2u32.saturating_pow(attempt - 1);
                    std::thread::sleep(backoff);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

impl JevClassifier {
    fn try_classify(&self, request_body: &JevRequest<'_>) -> Result<Vec<ClassificationAnswer>> {
        let response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(request_body)
            .send()
            .map_err(|e| CoreError::Jev(format!("リクエスト送信に失敗しました: {e}")))?;

        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(CoreError::JevAuth);
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(CoreError::JevRateLimited);
        }
        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            return Err(CoreError::Jev(format!("HTTP {status}: {body}")));
        }

        let body_text = response
            .text()
            .map_err(|e| CoreError::Jev(format!("レスポンス本文の取得に失敗しました: {e}")))?;
        let parsed: JevResponse = serde_json::from_str(&body_text).map_err(|e| {
            CoreError::Jev(format!(
                "レスポンスの解析に失敗しました: {e} (本文: {})",
                truncate_for_error(&body_text)
            ))
        })?;

        Ok(parsed
            .answers
            .into_iter()
            .filter_map(|(name, answer)| {
                answer.noul.map(|probability| ClassificationAnswer {
                    category_name: name,
                    probability,
                })
            })
            .collect())
    }
}

/// ネットワークエラー・5xx・レート制限はリトライ対象、認証エラーは対象外
/// (docs/specs/03-classification-jev.md #4)。
fn is_retryable(err: &CoreError) -> bool {
    matches!(err, CoreError::Jev(_) | CoreError::JevRateLimited)
}

/// エラーメッセージに埋め込むレスポンス本文を、長すぎる場合に切り詰める。
fn truncate_for_error(body: &str) -> String {
    const MAX_LEN: usize = 500;
    if body.len() <= MAX_LEN {
        body.to_string()
    } else {
        let mut truncated: String = body.chars().take(MAX_LEN).collect();
        truncated.push_str("...(truncated)");
        truncated
    }
}

/// テスト・ドライラン用のモック実装。常に固定の判定結果を返す。
pub struct MockClassifier {
    answers: Vec<ClassificationAnswer>,
}

impl MockClassifier {
    pub fn new(answers: Vec<ClassificationAnswer>) -> Self {
        Self { answers }
    }
}

impl EmailClassifier for MockClassifier {
    fn classify(
        &self,
        _state: &EmailState,
        _questions: &[ClassificationQuestion],
    ) -> Result<Vec<ClassificationAnswer>> {
        Ok(self.answers.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn sample_state() -> EmailState {
        EmailState {
            headers: "From: a@example.com\r\nSubject: hi\r\n".to_string(),
            body: "hello world".to_string(),
        }
    }

    fn sample_questions() -> Vec<ClassificationQuestion> {
        vec![ClassificationQuestion {
            category_name: "spam".to_string(),
            instructions: "Is this spam?".to_string(),
        }]
    }

    /// 指定したレスポンス列を順番に返す fake HTTP サーバー。
    /// リクエスト本文 (JSON 文字列) を `mpsc::Receiver` 経由で回収できる。
    fn spawn_fake_server(responses: Vec<(u16, String)>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let responses = Arc::new(Mutex::new(VecDeque::from(responses)));

        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);

                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    break;
                }

                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                reader.read_exact(&mut body).unwrap();
                let _ = tx.send(String::from_utf8_lossy(&body).into_owned());

                let (status, resp_body) = {
                    let mut guard = responses.lock().unwrap();
                    if guard.len() > 1 {
                        guard.pop_front().unwrap()
                    } else {
                        guard.front().cloned().unwrap_or((200, "{}".to_string()))
                    }
                };
                let status_text = match status {
                    200 => "200 OK",
                    401 => "401 Unauthorized",
                    429 => "429 Too Many Requests",
                    500 => "500 Internal Server Error",
                    other => panic!("unhandled test status {other}"),
                };
                let response = format!(
                    "HTTP/1.1 {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                writer.write_all(response.as_bytes()).unwrap();
                writer.flush().unwrap();
            }
        });

        (format!("http://{addr}/v1/systemone"), rx)
    }

    #[test]
    fn classify_parses_successful_response() {
        let body = r#"{"model":"jev-1.0.0","answers":{"spam":{"type":"noul","noul":0.92}}}"#;
        let (endpoint, requests) = spawn_fake_server(vec![(200, body.to_string())]);

        let classifier = JevClassifier::new("test-key").with_endpoint(endpoint);
        let answers = classifier
            .classify(&sample_state(), &sample_questions())
            .unwrap();

        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].category_name, "spam");
        assert!((answers[0].probability - 0.92).abs() < f64::EPSILON);

        // リクエストに Bearer トークンで渡した情報がボディに正しく含まれているか確認。
        let sent = requests.recv().unwrap();
        assert!(sent.contains("\"model\":\"jev-latest\""));
        assert!(sent.contains("\"spam\""));
        assert!(sent.contains("Is this spam?"));
    }

    #[test]
    fn classify_maps_401_to_auth_error_without_retry() {
        let (endpoint, requests) = spawn_fake_server(vec![(401, "{}".to_string())]);
        let classifier = JevClassifier::new("bad-key")
            .with_endpoint(endpoint)
            .with_max_attempts(3)
            .with_backoff_base(Duration::from_millis(1));

        let err = classifier
            .classify(&sample_state(), &sample_questions())
            .unwrap_err();
        assert!(matches!(err, CoreError::JevAuth));

        // 認証エラーはリトライされず、リクエストは1回だけ送られる。
        assert!(requests.recv().is_ok());
        assert!(requests.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn classify_retries_on_rate_limit_then_succeeds() {
        let body = r#"{"answers":{"spam":{"type":"noul","noul":0.4}}}"#;
        let (endpoint, requests) =
            spawn_fake_server(vec![(429, "{}".to_string()), (200, body.to_string())]);

        let classifier = JevClassifier::new("test-key")
            .with_endpoint(endpoint)
            .with_max_attempts(3)
            .with_backoff_base(Duration::from_millis(1));

        let answers = classifier
            .classify(&sample_state(), &sample_questions())
            .unwrap();
        assert_eq!(answers[0].probability, 0.4);

        // 2回リクエストが送られている (1回目 429, 2回目 200)。
        assert!(requests.recv().is_ok());
        assert!(requests.recv().is_ok());
    }

    #[test]
    fn classify_gives_up_after_max_attempts() {
        let (endpoint, _requests) = spawn_fake_server(vec![(500, "{}".to_string())]);
        let classifier = JevClassifier::new("test-key")
            .with_endpoint(endpoint)
            .with_max_attempts(2)
            .with_backoff_base(Duration::from_millis(1));

        let err = classifier
            .classify(&sample_state(), &sample_questions())
            .unwrap_err();
        assert!(matches!(err, CoreError::Jev(_)));
    }

    #[test]
    fn classify_error_includes_response_body_snippet_on_parse_failure() {
        // 2026-09-23 に実 API で実際に踏んだ不具合 (レスポンス形状の想定違い) の
        // 再発防止と、エラーメッセージにデバッグ用の本文が出ることを確認する。
        let (endpoint, _requests) = spawn_fake_server(vec![(200, "not json".to_string())]);
        let classifier = JevClassifier::new("test-key")
            .with_endpoint(endpoint)
            .with_max_attempts(1);

        let err = classifier
            .classify(&sample_state(), &sample_questions())
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("レスポンスの解析に失敗しました"));
        assert!(message.contains("not json"));
    }

    #[test]
    fn classify_with_no_questions_returns_empty_without_network_call() {
        let classifier = JevClassifier::new("test-key").with_endpoint("http://127.0.0.1:1");
        let answers = classifier.classify(&sample_state(), &[]).unwrap();
        assert!(answers.is_empty());
    }

    #[test]
    fn mock_classifier_returns_configured_answers() {
        let mock = MockClassifier::new(vec![ClassificationAnswer {
            category_name: "spam".to_string(),
            probability: 0.99,
        }]);
        let answers = mock.classify(&sample_state(), &sample_questions()).unwrap();
        assert_eq!(answers[0].category_name, "spam");
        assert_eq!(answers[0].probability, 0.99);
    }
}
