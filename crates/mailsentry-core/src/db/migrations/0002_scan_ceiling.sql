-- `--limit N` (新しいほうから N 件だけ処理するオプション) 対応。
--
-- last_uid は「これ以下の UID は (昇順の) 通常走査で処理済み」という
-- 単一の水位線だが、--limit 指定時は新しい方から N 件ずつ処理して
-- 徐々に古い方へ遡っていくため、以下の2つを別途記録する必要がある。
--
-- - scan_window_top_uid: 現在進行中のバックワード走査を開始した時点での
--   最上位 UID (走査完了まで不変)。走査が完了したとき、last_uid を
--   ここまで一気に引き上げる (完了直前の小さい境界だけを last_uid に
--   してしまうと、間で処理済みの新しいメールが未処理扱いに戻ってしまう)。
-- - scan_ceiling_uid: 次回処理すべき範囲の上限 (呼び出しのたびに縮んでいく)。
--
-- 両方とも 0 は「バックワード走査は行っていない、または前回で完了した」
-- ことを意味する。詳細は pipeline.rs のコメント参照。
ALTER TABLE accounts ADD COLUMN scan_ceiling_uid INTEGER NOT NULL DEFAULT 0;
ALTER TABLE accounts ADD COLUMN scan_window_top_uid INTEGER NOT NULL DEFAULT 0;
