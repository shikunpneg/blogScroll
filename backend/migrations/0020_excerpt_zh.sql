-- The excerpt translated into Chinese by machine, for English ones
-- (translate.rs): NULL until looked at; '' when there is nothing to show
-- (not English, or no usable translation). Cleared when the excerpt changes.
ALTER TABLE posts ADD COLUMN excerpt_zh TEXT;
CREATE INDEX posts_excerpt_zh_unchecked ON posts(sort_at) WHERE excerpt_zh IS NULL;
