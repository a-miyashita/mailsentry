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
  IMAP で取得した生バイト列を `email_text::build_email_state` (`mail-parser`)
  で MIME 解釈してから渡す。ヘッダーは From / Reply-To / To / Subject / Date を
  RFC 2047 デコードして、Return-Path / Authentication-Results / Received-SPF を
  そのまま、添付ファイル名を `Attachments:` として含める (表示名と送信元
  ドメインの食い違いなど、なりすまし判定の材料にする)。本文は文字コード・
  転送エンコーディングをデコードしたプレーンテキスト (HTML のみの場合は
  テキスト化)。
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

- Jev API 呼び出し失敗 (ネットワークエラー/レート制限/認証エラー) はメール単位で
  リトライ (指数バックオフ、既定 3 回) し、それでも失敗する場合は当該メールを
  `status = "error"` として記録し、次のメールの処理を継続する。
- Jev 側のレート制限に達した場合は、当該アカウントの残り処理を打ち切り、
  次回スケジュール実行に持ち越す。

## 5. コスト・パフォーマンスに関する留意点

- 公開情報では 1 メールあたりのコストは極めて低い (数百通で数セント程度) と
  されているが、実運用前に実測しレート制限・料金上限をユーザーに提示できる
  ようにする (将来的な設定項目として `settings` に上限を持たせることを検討)。
