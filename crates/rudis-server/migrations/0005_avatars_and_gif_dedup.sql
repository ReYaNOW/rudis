-- Rudis Stage 2: user avatars, attachment GIF source metadata, and favorite GIF deduplication.

ALTER TABLE users ADD COLUMN IF NOT EXISTS avatar_rel_path TEXT NULL;
ALTER TABLE users ADD COLUMN IF NOT EXISTS avatar_hash TEXT NULL;

ALTER TABLE attachments ADD COLUMN IF NOT EXISTS source_gif_key TEXT NULL;
ALTER TABLE attachments ADD COLUMN IF NOT EXISTS source_gif_url TEXT NULL;

ALTER TABLE user_favorite_gifs ADD COLUMN IF NOT EXISTS content_sha256 TEXT NULL;

-- Backfill content_sha256 for existing attachment-backed favorites.
UPDATE user_favorite_gifs ufg
SET content_sha256 = encode(a.sha256, 'hex')
FROM attachments a
WHERE ufg.attachment_id = a.id
  AND ufg.content_sha256 IS NULL;

-- Remove duplicates strictly by (user_id, content_sha256), preferring rows with non-empty gif_url.
DELETE FROM user_favorite_gifs target
USING (
    SELECT user_id, gif_key
    FROM (
        SELECT
            user_id,
            gif_key,
            ROW_NUMBER() OVER (
                PARTITION BY user_id, content_sha256
                ORDER BY (gif_url <> '') DESC, created_at DESC, gif_key ASC
            ) AS rn
        FROM user_favorite_gifs
        WHERE content_sha256 IS NOT NULL
    ) ranked
    WHERE rn > 1
) dup
WHERE target.user_id = dup.user_id
  AND target.gif_key = dup.gif_key;

-- Remove duplicates by (user_id, gif_url) where gif_url is non-empty.
DELETE FROM user_favorite_gifs target
USING (
    SELECT user_id, gif_key
    FROM (
        SELECT
            user_id,
            gif_key,
            ROW_NUMBER() OVER (
                PARTITION BY user_id, gif_url
                ORDER BY created_at DESC, gif_key ASC
            ) AS rn
        FROM user_favorite_gifs
        WHERE gif_url <> ''
    ) ranked
    WHERE rn > 1
) dup
WHERE target.user_id = dup.user_id
  AND target.gif_key = dup.gif_key;

CREATE INDEX IF NOT EXISTS idx_user_favorite_gifs_user_sha256
    ON user_favorite_gifs (user_id, content_sha256)
    WHERE content_sha256 IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_user_favorite_gifs_user_url
    ON user_favorite_gifs (user_id, gif_url)
    WHERE gif_url <> '';

CREATE INDEX IF NOT EXISTS idx_attachments_source_gif_url
    ON attachments (source_gif_url)
    WHERE source_gif_url IS NOT NULL;
