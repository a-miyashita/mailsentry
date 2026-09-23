# MailSentry 概要仕様

## 1. 目的

IMAP 接続でメールボックスを走査し、TypeSafe AI の Jev (System One モデル) を用いて
メールを分類 (迷惑メール / その他カテゴリ) し、カテゴリごとに設定されたフォルダへ
自動的に振り分けるツール群を提供する。

## 2. 全体構成 (プログラムの種類)

| プログラム | 役割 | 起動方法 |
|---|---|---|
| 振り分けプログラム (sorter) | IMAP でメールを取得し、Jev で分類してフォルダ移動を実行するバッチ処理 | Windows: タスクスケジューラ / Linux: cron から定期起動 |
| 設定プログラム (config tool) | アカウント・カテゴリ・API キー等を設定する | ユーザーが手動起動 (CUI, 将来 GUI) |

両者は共通ライブラリ (core crate) を介して同じ設定ストアを参照する。詳細は
[01-architecture.md](01-architecture.md) を参照。

## 3. 対応プラットフォーム

- Windows (10/11 以降を想定)
- Linux (systemd 系ディストリビューションを主対象、cron が利用できること)

## 4. 設定ストア

- 保存先: `~/.mailsentry/`(Windows は `%USERPROFILE%\.mailsentry`、Linux は `$HOME/.mailsentry`)
- DB ファイル: `~/.mailsentry/mailsentry.db`
- エンジン: `rusqlite`(`bundled` feature、SQLite を静的リンク)をローカル
  埋め込みで使用。クラウド同期は行わない。判断根拠は
  [ADR-0001](../adrs/0001-storage-engine.md) を参照。

## 5. メール分類エンジン (Jev)

TypeSafe AI の Jev は 2026年9月にリリースされたばかりの新しいサービスであり、
「System One」モデルと呼ばれる、テキストを生成しない判定特化型モデルである。
LLM のように文章を生成するのではなく、状態 (state) と型付き質問 (questions) を
渡すと、確率・選択肢・順序スコアなどの型付き結果を返す。

- 質問タイプ: `Noul`(二値確率)/ `Choice`(選択肢+確信度)/ `Score`(順序尺度+確信度)
- 想定エンドポイント例: `POST https://api.typesafe.ai/v1/systemone`
  (Cloudflare AI Gateway 経由の場合は Bearer トークン + アカウント ID ヘッダー認証)
- コンテキストウィンドウ: 32,000 トークン程度
- 参考情報源:
  - https://www.jevtypesafeai.com/use-cases/email-triage
  - https://developers.cloudflare.com/ai/models/typesafe/jev/
  - https://pydantic.dev/docs/ai/models/typesafe/

> **注意:** Jev はサービス開始直後であり、API スキーマ・認証方式・料金体系は
> 変更される可能性がある。`noul` 型質問でのリクエスト/レスポンス形式は
> 実 API に対して確認済みだが (2026-09-23、[03-classification-jev.md](03-classification-jev.md) #2)、
> `choice`/`score` 型やエラーレスポンスの形式は未確認。本設計では
> [03-classification-jev.md](03-classification-jev.md) に記載の抽象インタフェース
> (trait) を介して呼び出すことで、API 変更の影響を core crate 内に閉じ込める。

## 6. スコープ外 (現フェーズ)

- GUI 設定プログラム (Phase 2 以降。今フェーズは CUI のみ実装)
- POP3 対応 (対応しない。POP3 プロトコルにはサーバー側フォルダの概念が
  無く `DELE` による削除しかできないため、本ツールの目的である「カテゴリ
  ごとにフォルダへ振り分ける」動作がそもそも実現不可能。2026-09-23 の
  ヒアリングで IMAP 専用継続を確認済み)
- クラウド上でのマルチユーザー運用 (単一ユーザーのローカル PC 常駐を想定)
- IMAP の OAuth2 認証 (現フェーズは ID/パスワードのみ。Gmail 等は対象外)
- 送信者/件名などの伝統的ルールベースフィルタとの併用 (Jev 分類のみの MVP。
  将来検討事項として [ADR-0004](../adrs/0004-category-rule-extensibility.md) で
  拡張余地を確保)

## 7. ドキュメント構成

- `docs/specs/` — 仕様書 (本ファイルを含む)
- `docs/plans/` — 実装プラン
- `docs/adrs/` — アーキテクチャ決定記録 (Architecture Decision Record)

## 8. 設計上の主要な決定事項

当初の未確定事項は 2026-09-23 のヒアリングにより全て解消済み。回答内容と
決定の経緯は [docs/specs/99-open-questions.md](99-open-questions.md) に記録している。
