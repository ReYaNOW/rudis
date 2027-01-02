-- Stage 4A: resumable chunked attachment uploads (strictly additive for zero-downtime rollback).

CREATE TABLE resumable_uploads (
    id UUID PRIMARY KEY,
    owner_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    client_upload_id UUID NOT NULL,
    mode TEXT NOT NULL CHECK (mode IN ('image', 'file')),
    filename TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    total_bytes BIGINT NOT NULL CHECK (total_bytes > 0),
    received_bytes BIGINT NOT NULL DEFAULT 0 CHECK (received_bytes >= 0 AND received_bytes <= total_bytes),
    sha256_expected TEXT,
    status TEXT NOT NULL CHECK (status IN ('uploading', 'completed', 'aborted')),
    attachment_id UUID REFERENCES attachments(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    UNIQUE (owner_id, chat_id, client_upload_id)
);

CREATE INDEX idx_resumable_uploads_owner_active
    ON resumable_uploads (owner_id, status, expires_at);
