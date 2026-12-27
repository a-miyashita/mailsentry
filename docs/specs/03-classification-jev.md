# メール分類仕様 (Jev 連携)

## 1. 抽象インタフェース

`mailsentry-core::jev_client` に以下の trait を定義し、実装を差し替え可能に
している。振り分けプログラムは同期処理 (IMAP クライアントも同期) のため、
trait も同期 (非 async) にしてある。

```rust
pub struct ClassificationQuestion {
    pub category_name: String,
    pub instructions: String, // categories.jev_instructions
}

pub struct ClassificationAnswer {
    pub category_name: String,
    pub probability: f64, // 0.0..=1.0
}

pub trait EmailClassifier {
    fn classify(
        &self,
        state: &EmailState,              // ヘッダー抜粋 + 本文
        questions: &[ClassificationQuestion],
    ) -> Result<Vec<ClassificationAnswer>>;
}
```

`JevClassifier` (本番実装、`reqwest::blocking` + `rustls`) と
`MockClassifier` (固定応答を返すテスト用実装) の 2 実装を用意している。

## 2. Jev へのリクエスト/レスポンス構成

**2026-09-23 に実際の API (実 API キー) に対してリクエストを送り、
下記の形式で正しく動作することを確認済み。**

- エンドポイント: `POST https://api.typesafe.ai/v1/systemone`
- 認証: `Authorization: Bearer <API_KEY>`
- モデル: `"jev-latest"`
- `state`: 対象メールのヘッダー抜粋 + 本文 (改行区切りで連結)。
  MIME (base64 / quoted-printable / multipart) と文字コード (ISO-2022-JP /
  Shift_JIS 等) は `mime` モジュールで必ずデコードしてから渡す。
  ヘッダーは判定に役立つものだけを渡す。Return-Path / Authentication-Results /
  Received-SPF も含め、表示名と送信元ドメインの食い違いなど、なりすまし判定の
  材料にする。HTML のみのメール (または text/plain が形だけのメール) は HTML を
  テキスト化し、添付ファイルは名前だけを `Attachments:` として渡す。
  32,000 トークンのコンテキストウィンドウに収まるよう、本文は
  文字数ベースで簡易的に切り詰める (`EmailState::to_state_text`)。
- `questions`: 有効な `categories` の各行を 1 つの `noul` (二値確率) 質問に
  変換する。1 メールにつき Jev への呼び出しは 1 回 (質問はまとめて渡す)。

  ```json
  {
    "model": "jev-latest",
    "state": "From: ...\nSubject: ...\n\n<body>",
    "questions": {
      "spam": { "type": "noul", "instructions": "..." },
      "newsletter": { "type": "noul", "instructions": "..." }
    }
  }
  ```

- レスポンス (実際の形式。**注意: 各質問キーの直下に確率がオブジェクトではなく
  数値として直接入る**):

  ```json
  {
    "model": "jev-1.13.0",
    "answers": {
      "spam": { "type": "noul", "noul": 0.98 }
    },
    "usage": { "input_tokens": 296, "output_tokens": 20 }
  }
  ```

  実装時の初期バージョンでは `"noul": {"probability": 0.98}` という
  ネストしたオブジェクトを想定しており (公開ブログ記事等からの類推)、
  実際に叩いたところ `error decoding response body` で失敗した。
  `JevAnswer.noul` を `Option<f64>` (直接の数値) に修正して解決している
  (`mailsentry-core::jev_client` 参照)。

> **未確認事項:** `choice`/`score` 型の質問のレスポンス形式、401/403/429 時の
> エラーボディの形式、実際のレート制限値は未確認 (今回は `noul` 型の成功
> レスポンスのみ実機確認した)。想定外のエラーに遭遇した場合は
> `CoreError::Jev` のメッセージにレスポンス本文の抜粋が含まれるので、
> それを手がかりに `jev_client.rs` を更新すること。

## 3. しきい値判定とカテゴリ解決

1. 各カテゴリについて `probability >= categories.threshold` を満たすものを
   「マッチ」とする。
2. マッチしたカテゴリが複数ある場合、`categories.priority` の昇順で最初の
   1 件を採用し、そのカテゴリの `target_folder` へ移動する
   (単一フォルダへの排他的振り分け。2026-09-23 のヒアリングで確定)。
3. マッチするカテゴリが無い場合は移動を行わず、`classification_log.status =
   "skipped"` として記録する。

## 4. エラーハンドリング

- Jev API 呼び出し失敗 (ネットワークエラー/レート制限) はメール単位でリトライ
  (指数バックオフ、既定 3 回) する。それでも失敗した場合、またはフォルダ移動に
  失敗した場合は、`status = "error"` としてログに残し、`message_retries` に
  記録して**次のメールの処理を継続する**。1通の失敗で後続を止めない。
- `message_retries` のメールは、次回以降の実行の最初に再試行する。5 回以上失敗し、
  かつ最初の失敗から 24 時間以上経過したら諦め、元のフォルダに残す。
- Jev のレート制限・認証エラーは全メールに影響するため、当該アカウントの残り処理を
  打ち切り、次回スケジュール実行に持ち越す (失敗回数には数えない)。
- 3 件連続で失敗した場合は、Jev や IMAP の障害とみなして打ち切る。次の実行で
  再試行も 3 件連続で失敗したら、新着は 1 通だけ試し、それも失敗すれば記録せずに
  終える。障害が長引いても再試行待ちは増え続けない。

## 5. コスト・パフォーマンスに関する留意点

- 公開情報では 1 メールあたりのコストは極めて低い (数百通で数セント程度) と
  されているが、実運用前に実測しレート制限・料金上限をユーザーに提示できる
  ようにする (将来的な設定項目として `settings` に上限を持たせることを検討)。
