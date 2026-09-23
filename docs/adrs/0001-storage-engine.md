# ADR-0001: 設定ストアのエンジン選定

## ステータス

承認 (Accepted) — 2026-09-23

## コンテキスト

要件では「各種設定は Turso (Rust 以外なら SQLite でも可) に記録する」と
指定されていた。ユーザーへのヒアリングの結果、Turso を指定した本来の意図は
「ブランドとしての Turso を使いたい」ことではなく、**動的リンクを避け、
外部ライブラリに依存しない単一バイナリで完結させたい**という点にあることが
判明した(2026-09-23 のやり取りより)。

そこで改めて Rust エコシステムにおける SQLite 互換エンジンの選択肢を比較した。

| 選択肢 | 実体 | 動的リンク | 成熟度 (2026-09時点) |
|---|---|---|---|
| `rusqlite` (`bundled` feature) | 本家 SQLite の C アマルガメーションをビルド時に静的リンク | なし | 極めて成熟。Rust で最も広く使われる定番構成 |
| `libsql` crate | libSQL (SQLite の C言語フォーク、Turso 社が当初開発) | なし(静的リンクが基本) | Production ready だが、クラウド同期など今回不要な機能が主眼 |
| `turso` crate (旧称 Limbo) | SQLite をゼロから Rust で再実装したもの。C コードを一切含まない | 概念上存在しない(純粋 Rust) | **Beta** (2026-09 時点で `v0.8.0-pre`)。開発元自身が
  ミッションクリティカルな用途への採用に慎重を期すよう案内している |

参考: https://turso.tech/blog/introducing-limbo-a-complete-rewrite-of-sqlite-in-rust ,
https://github.com/rusqlite/rusqlite

「動的リンクを避けたい」という本来の要求は、`rusqlite`(bundled) でも
`libsql` でも `turso` でも等しく満たされる。差が出るのは「C コードを
一切含めたくないか」という一段踏み込んだ基準のみであり、それを満たすのは
`turso` crate だけだが、認証情報とメール処理状態を預ける DB としては
まだベータ品質であり採用リスクが高い。

## 決定

- DB エンジンとして **`rusqlite` (`bundled` feature)** を採用する。
- クラウド同期は行わず、`~/.mailsentry/mailsentry.db` にローカルファイルとして
  保存する(Turso クラウドアカウントは不要)。
- `mailsentry-core::db` モジュールに DB アクセスを閉じ込め、将来 `turso` crate が
  安定版 (1.0) に達した際に低コストで移行できるようにする(ファイル形式は
  SQLite 互換のため、移行時のデータ変換は基本的に不要)。

## 影響

- ビルド時に C コンパイラ (Windows: MSVC or Visual Studio Build Tools /
  Linux: gcc or clang) が必要になる。これは `bundled` feature の一般的な
  前提であり、CI 環境の整備が必要。
- ランタイム上は追加の外部ライブラリ・動的リンク依存が一切発生しない。

## Amendments

- 2026-09-23: 当初「Turso (libSQL) をローカル埋め込みモードで使用」としていた
  提案を、`rusqlite` (`bundled`) 採用に変更した。ユーザーの意図が「Turso
  ブランドの利用」ではなく「動的リンク回避」であったことをヒアリングで確認した
  ため。
