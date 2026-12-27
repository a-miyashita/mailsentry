//! AWS Systems Manager (SSM) Parameter Store からのシークレットの取得。

use aws_sdk_ssm::error::DisplayErrorContext;
use aws_sdk_ssm::Client;

use crate::dynamodb_store::new_runtime;
use crate::error::{CoreError, Result};
use crate::secret::SecretResolver;

/// 参照をパラメータ名とみなし、その値を返す。値の登録は行わない。
///
/// 非同期の処理から使う場合の注意は、[`crate::DynamoDbStore`] と同じ。
pub struct SsmSecrets {
    client: Client,
    runtime: tokio::runtime::Runtime,
}

impl SsmSecrets {
    /// 標準の方法 (環境変数・共有設定ファイル・実行ロール等) で認証情報と
    /// リージョンを読み込む。
    pub fn connect() -> Result<Self> {
        let runtime = new_runtime()?;
        let config = runtime.block_on(aws_config::load_defaults(
            aws_config::BehaviorVersion::latest(),
        ));
        Ok(Self {
            client: Client::new(&config),
            runtime,
        })
    }
}

impl SecretResolver for SsmSecrets {
    fn resolve(&self, secret_ref: &str) -> Result<String> {
        let error = |reason: String| CoreError::SsmParameter {
            name: secret_ref.to_string(),
            reason,
        };
        let output = self
            .runtime
            .block_on(
                self.client
                    .get_parameter()
                    .name(secret_ref)
                    .with_decryption(true)
                    .send(),
            )
            .map_err(|e| error(DisplayErrorContext(e).to_string()))?;
        output
            .parameter
            .and_then(|p| p.value)
            .ok_or_else(|| error("値がありません".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_ssm::config::retry::RetryConfig;
    use aws_sdk_ssm::config::{Credentials, Region};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// 固定の応答を1回だけ返すサーバーに接続する。受け取った要求も返す。
    fn fake(status: &'static str, body: &'static str) -> (SsmSecrets, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            let mut buf = [0; 4096];
            // 要求の本文は1行の JSON で、`}` で終わる。
            while !request.ends_with('}') {
                let read = stream.read(&mut buf).unwrap();
                request.push_str(&String::from_utf8_lossy(&buf[..read]));
            }
            sender.send(request).unwrap();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/x-amz-json-1.1\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let config = aws_sdk_ssm::Config::builder()
            .behavior_version_latest()
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .endpoint_url(format!("http://{addr}"))
            .retry_config(RetryConfig::disabled())
            .build();
        let secrets = SsmSecrets {
            client: Client::from_conf(config),
            runtime: new_runtime().unwrap(),
        };
        (secrets, receiver)
    }

    #[test]
    fn resolves_decrypted_value() {
        let (secrets, request) = fake(
            "200 OK",
            r#"{"Parameter":{"Name":"/mail/password","Type":"SecureString","Value":"hunter2"}}"#,
        );
        assert_eq!(secrets.resolve("/mail/password").unwrap(), "hunter2");
        let request = request.recv().unwrap();
        assert!(request.contains(r#""Name":"/mail/password""#), "{request}");
        assert!(request.contains(r#""WithDecryption":true"#), "{request}");
    }

    #[test]
    fn missing_parameter_error_names_the_parameter() {
        let (secrets, _request) = fake("400 Bad Request", r#"{"__type":"ParameterNotFound"}"#);
        let error = secrets.resolve("/mail/none").unwrap_err().to_string();
        assert!(error.contains("/mail/none"), "{error}");
        assert!(error.contains("ParameterNotFound"), "{error}");
    }
}
