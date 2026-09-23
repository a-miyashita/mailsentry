-- 処理済み UID を「区間の集合」で管理する方式へ移行する。
--
-- 従来の last_uid (昇順走査の単一水位線) と、--limit 用の scan_ceiling_uid /
-- scan_window_top_uid では、「新しい方から N 件ずつ処理しつつ、途中で届いた
-- 新着も新しい方から処理する」ときに、処理済みの範囲を過不足なく表現できない
-- (新着が古いバックログの走査完了まで後回しになる、昇順実行と混ぜると重複判定
-- になる、等)。処理済み UID の区間を直接持てば、どの順序で処理しても
-- 「もれなく・だぶりなく」を保てる。
CREATE TABLE processed_ranges (
    account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    lo          INTEGER NOT NULL,
    hi          INTEGER NOT NULL,
    PRIMARY KEY (account_id, lo)
);

-- 既存データの引き継ぎ: last_uid までは処理済み。
INSERT INTO processed_ranges (account_id, lo, hi)
SELECT id, 1, last_uid FROM accounts WHERE last_uid > 0;

-- 進行中だったバックワード走査 (--limit) が処理済みの範囲は (ceiling, window_top]。
INSERT OR IGNORE INTO processed_ranges (account_id, lo, hi)
SELECT id, scan_ceiling_uid + 1, scan_window_top_uid
FROM accounts
WHERE scan_window_top_uid > 0 AND scan_ceiling_uid >= last_uid
  AND scan_window_top_uid > scan_ceiling_uid;

ALTER TABLE accounts DROP COLUMN last_uid;
ALTER TABLE accounts DROP COLUMN scan_ceiling_uid;
ALTER TABLE accounts DROP COLUMN scan_window_top_uid;
