# メール分類仕様 (Jev 連携)

## 1. 抽象インタフェース

Jev の API が新しくスキーマ変更の可能性が高いため、`mailsentry-core::jev_client`
に以下のような trait を定義し、実装を差し替え可能にする。

```rust
pub struct ClassificationQuestion {
    pub category_name: String,
    pub instructions: String, // categories.jev_instructions
}

pub struct ClassificationAnswer {
    pub category_name: String,
    pub probability: f64, // 0.0..=1.0
}

#[async_trait::async_trait]
pub trait EmailClassifier {
    async fn classify(
        &self,
        email_state: &EmailState,        // 正規化済みヘッダー+本文
        questions: &[ClassificationQuestion],
    ) -> Result<Vec<ClassificationAnswer>, ClassifyError>;
}
```

`JevClassifier` (本番実装) と `MockClassifier` (テスト用) の 2 実装を用意する。

## 2. Jev へのリクエスト構成 (現時点の調査結果に基づく暫定案)

- エンドポイント: `POST https://api.typesafe.ai/v1/systemone` (要再検証)
- 認証: `Authorization: Bearer <API_KEY>` (Cloudflare AI Gateway 経由の場合は
  アカウント ID ヘッダーも必要になる可能性がある)
- モデル: `"jev-latest"` 等のモデル識別子
- `state`: 対象メールのヘッダー (From/Subject/Date 等抜粋) + 本文。
  MIME (base64 / quoted-printable / multipart) と文字コード (ISO-2022-JP /
  Shift_JIS 等) は `mime` モジュールで必ずデコードしてから渡す。HTML のみの
  メールはタグを除いてテキスト化し、添付ファイルは名前だけを渡す。
  32,000 トークンのコンテキストウィンドウに収まるよう、長大な本文は切り詰め/要約する。
- `questions`: 有効な `categories` テーブルの各行を 1 つの `Noul` (二値確率) 質問に
  変換する。1 メールにつき Jev への呼び出しは 1 回 (質問はまとめて渡す想定)。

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

- レスポンス: `answers` オブジェクトの中に、質問キーごとの確率が返る想定。

> **実装時の必須確認事項:** 上記は公開されているブログ記事・Cloudflare AI
> ドキュメント・製品サイトの記述から組み立てた暫定仕様であり、TypeSafe AI 公式の
> API リファレンスとフィールド名・認証ヘッダー・エラーレスポンス形式を必ず突合
> すること。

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
