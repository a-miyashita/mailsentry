-- プリセット由来のカテゴリを識別し、プリセット側の指示文が更新されたときに
-- ユーザーが手を入れていないカテゴリだけを安全に追従できるようにする。
--
-- preset_id:            由来のプリセット ID (ユーザーが自作したカテゴリは NULL)
-- preset_instructions:  プリセットから最後に適用した指示文。現在の
--                       jev_instructions と一致していれば「未編集」とみなす。
ALTER TABLE categories ADD COLUMN preset_id TEXT;
ALTER TABLE categories ADD COLUMN preset_instructions TEXT;
