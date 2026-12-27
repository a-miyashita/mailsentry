-- 分類/移動に失敗し、次回以降の実行で再試行するメール
-- (docs/specs/03-classification-jev.md #4)。
CREATE TABLE message_retries (
    account_id       INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    message_uid      INTEGER NOT NULL,
    attempts         INTEGER NOT NULL,
    first_failed_at  INTEGER NOT NULL, -- UNIX 時刻 (秒)
    last_error       TEXT NOT NULL,
    PRIMARY KEY (account_id, message_uid)
);
