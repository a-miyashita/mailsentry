# ADR-0002: Rust プロジェクトの crate 分割

## ステータス

承認 (Accepted)

## コンテキスト

要件 7 により、振り分けプログラム・設定プログラム・共通プログラムに分割して
良いとされている。単一バイナリに全機能を詰め込むと、CUI/GUI 両対応や
将来の機能追加時の見通しが悪くなる。

## 決定

Cargo ワークスペースを用い、以下の crate に分割する。

- `mailsentry-core` (lib): 設定管理・DB・IMAP クライアント・Jev クライアント・
  振り分けロジックなど、sorter/cli/gui すべてから共有されるロジックを持つ。
- `mailsentry-sorter` (bin): スケジューラから起動される振り分けバッチ。
- `mailsentry-cli` (bin): CUI 設定プログラム (Phase 1 で実装)。
- `mailsentry-gui` (bin, Phase 2): GUI 設定プログラム。今フェーズでは
  crate の雛形のみ用意するか、着手を見送るかは実装プラン側で判断する。

## 理由

- ビジネスロジックを `mailsentry-core` に集約することで、CUI/GUI 間の
  重複実装を避けられる。
- `mailsentry-sorter` は依存クレートを最小限 (GUI ツールキット等を含まない)
  にでき、スケジューラから起動する常駐性の低いバイナリとして軽量に保てる。
- テスト容易性: `mailsentry-core` の trait (IMAP/Jev) をモックに差し替えて
  ユニットテストできる。

## 影響

- ワークスペース管理 (`Cargo.toml` の `[workspace]`) が必要になる。
- crate 間の API 境界を意識した設計が必要 (公開する構造体/関数を最小限にする)。

## Amendments

(なし)
