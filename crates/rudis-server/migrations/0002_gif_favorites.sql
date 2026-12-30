CREATE TABLE IF NOT EXISTS user_favorite_gifs (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    gif_key TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    attachment_id UUID REFERENCES attachments(id) ON DELETE SET NULL,
    gif_url TEXT NOT NULL DEFAULT '',
    preview_url TEXT NOT NULL DEFAULT '',
    width INT NOT NULL DEFAULT 0,
    height INT NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, gif_key)
);

CREATE INDEX IF NOT EXISTS idx_user_favorite_gifs_user_created
    ON user_favorite_gifs (user_id, created_at DESC);
