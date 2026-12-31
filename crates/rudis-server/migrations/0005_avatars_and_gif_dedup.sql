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

-- Step (a): merge legacy "chat attachment + catalog" duplicates into the catalog row.
UPDATE user_favorite_gifs cat_row
SET content_sha256 = m.att_sha256
FROM (
    SELECT DISTINCT ON (cat_sub.user_id, cat_sub.gif_key)
        cat_sub.user_id,
        cat_sub.gif_key AS cat_gif_key,
        att_sub.content_sha256 AS att_sha256
    FROM user_favorite_gifs cat_sub
    JOIN user_favorite_gifs att_sub
      ON att_sub.user_id = cat_sub.user_id
     AND att_sub.attachment_id IS NOT NULL
     AND att_sub.gif_url = ''
     AND att_sub.content_sha256 IS NOT NULL
     AND att_sub.width > 0
     AND att_sub.height > 0
     AND att_sub.width = cat_sub.width
     AND att_sub.height = cat_sub.height
     AND lower(regexp_replace(btrim(att_sub.title), '\.gif$', '', 'i')) <> ''
     AND lower(regexp_replace(btrim(att_sub.title), '\.gif$', '', 'i'))
       = lower(regexp_replace(btrim(cat_sub.title), '\.gif$', '', 'i'))
    WHERE cat_sub.gif_url <> ''
      AND cat_sub.content_sha256 IS NULL
      AND cat_sub.width > 0
      AND cat_sub.height > 0
    ORDER BY cat_sub.user_id, cat_sub.gif_key, att_sub.created_at DESC, att_sub.gif_key ASC
) m
WHERE cat_row.user_id = m.user_id
  AND cat_row.gif_key = m.cat_gif_key
  AND cat_row.content_sha256 IS NULL;

DELETE FROM user_favorite_gifs att_row
WHERE att_row.attachment_id IS NOT NULL
  AND att_row.gif_url = ''
  AND att_row.width > 0
  AND att_row.height > 0
  AND lower(regexp_replace(btrim(att_row.title), '\.gif$', '', 'i')) <> ''
  AND EXISTS (
      SELECT 1
      FROM user_favorite_gifs cat_row
      WHERE cat_row.user_id = att_row.user_id
        AND cat_row.gif_url <> ''
        AND cat_row.width = att_row.width
        AND cat_row.height = att_row.height
        AND lower(regexp_replace(btrim(cat_row.title), '\.gif$', '', 'i'))
          = lower(regexp_replace(btrim(att_row.title), '\.gif$', '', 'i'))
        AND (
            cat_row.content_sha256 IS NULL
            OR att_row.content_sha256 IS NULL
            OR cat_row.content_sha256 = att_row.content_sha256
        )
  );

-- Step (b): remove duplicates by (user_id, content_sha256), preferring rows with non-empty gif_url.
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

-- Step (c): remove duplicates by (user_id, gif_url) where gif_url is non-empty.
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
