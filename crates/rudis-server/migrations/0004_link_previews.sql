CREATE TABLE IF NOT EXISTS link_previews (
    url_hash TEXT PRIMARY KEY,
    url TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('ok', 'failed')),
    site_name TEXT,
    title TEXT,
    description TEXT,
    fetched_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_link_previews_expires_at
    ON link_previews (expires_at);
