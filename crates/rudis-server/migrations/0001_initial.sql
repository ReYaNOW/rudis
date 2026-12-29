-- Rudis Stage 1 initial PostgreSQL 17 schema.
-- Rules:
--   - All user/chat/message/media foreign keys use ON DELETE RESTRICT (no CASCADE).
--   - All 3 partial unique constraints are defined as standalone CREATE UNIQUE INDEX ... WHERE ...

CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- 1. users
CREATE TABLE users (
    id UUID PRIMARY KEY,
    username TEXT NULL,
    display_name TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 48),
    password_hash TEXT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('registered', 'guest')),
    is_admin BOOLEAN NOT NULL DEFAULT FALSE,
    disabled_at TIMESTAMPTZ NULL,
    deleted_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at TIMESTAMPTZ NULL,
    CHECK (
        (kind = 'guest' AND username IS NULL AND password_hash IS NULL AND is_admin = FALSE)
        OR (
            kind = 'registered'
            AND username IS NOT NULL
            AND username ~ '^[a-z0-9_.-]{3,32}$'
            AND password_hash IS NOT NULL
        )
    )
);

CREATE UNIQUE INDEX users_username_active_uidx
    ON users (lower(username))
    WHERE username IS NOT NULL AND deleted_at IS NULL;

-- 2. sessions
CREATE TABLE sessions (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    device_label TEXT NOT NULL CHECK (char_length(device_label) <= 64),
    refresh_token_hash BYTEA NOT NULL UNIQUE,
    prev_refresh_token_hash BYTEA NULL UNIQUE,
    rotated_at TIMESTAMPTZ NULL,
    token_gen BIGINT NOT NULL DEFAULT 1,
    new_token_used BOOLEAN NOT NULL DEFAULT FALSE,
    revoked_at TIMESTAMPTZ NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX sessions_user_revoked_idx
    ON sessions (user_id, revoked_at);

-- 3. server_settings
CREATE TABLE server_settings (
    id SMALLINT PRIMARY KEY CHECK (id = 1),
    static_invite_code_hash BYTEA NOT NULL,
    static_invite_code_encrypted BYTEA NOT NULL,
    static_invite_nonce BYTEA NOT NULL,
    require_invite_code BOOLEAN NOT NULL DEFAULT TRUE,
    allow_guest_join BOOLEAN NOT NULL DEFAULT TRUE,
    max_attachment_bytes BIGINT NOT NULL DEFAULT 104857600
        CHECK (max_attachment_bytes BETWEEN 1048576 AND 1073741824),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 4. invites
CREATE TABLE invites (
    id UUID PRIMARY KEY,
    code_hash BYTEA NOT NULL UNIQUE,
    code_preview TEXT NOT NULL,
    created_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    max_uses INT NULL CHECK (max_uses IS NULL OR max_uses > 0),
    uses_count INT NOT NULL DEFAULT 0 CHECK (uses_count >= 0),
    expires_at TIMESTAMPTZ NULL,
    revoked_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 5. chats
CREATE TABLE chats (
    id UUID PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('dm', 'group')),
    title TEXT NULL CHECK (kind = 'dm' OR (title IS NOT NULL AND char_length(title) BETWEEN 1 AND 80)),
    dm_user_low UUID NULL REFERENCES users(id) ON DELETE RESTRICT,
    dm_user_high UUID NULL REFERENCES users(id) ON DELETE RESTRICT,
    created_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    archived_at TIMESTAMPTZ NULL,
    CHECK (
        (
            kind = 'dm'
            AND dm_user_low IS NOT NULL
            AND dm_user_high IS NOT NULL
            AND dm_user_low < dm_user_high
        )
        OR (kind = 'group' AND dm_user_low IS NULL AND dm_user_high IS NULL)
    )
);

CREATE UNIQUE INDEX chats_dm_pair_uidx
    ON chats (dm_user_low, dm_user_high)
    WHERE kind = 'dm';

-- 6. chat_members
CREATE TABLE chat_members (
    chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    role TEXT NOT NULL CHECK (role IN ('owner', 'member')),
    joined_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    joined_event_seq BIGINT NOT NULL DEFAULT 0,
    left_at TIMESTAMPTZ NULL,
    last_read_seq BIGINT NOT NULL DEFAULT 0 CHECK (last_read_seq >= 0),
    muted_until TIMESTAMPTZ NULL,
    PRIMARY KEY (chat_id, user_id)
);

CREATE INDEX chat_members_user_active_idx
    ON chat_members (user_id)
    WHERE left_at IS NULL;

-- 7. chat_sequences
CREATE TABLE chat_sequences (
    chat_id UUID PRIMARY KEY REFERENCES chats(id) ON DELETE RESTRICT,
    last_msg_seq BIGINT NOT NULL DEFAULT 0,
    last_event_seq BIGINT NOT NULL DEFAULT 0
);

-- 8. messages
CREATE TABLE messages (
    id UUID PRIMARY KEY,
    chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT,
    seq BIGINT NOT NULL CHECK (seq > 0),
    sender_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    client_msg_id UUID NOT NULL,
    reply_to_id UUID NULL,
    body TEXT NOT NULL CHECK (char_length(body) <= 4000),
    search_tsv TSVECTOR GENERATED ALWAYS AS (to_tsvector('simple', body)) STORED,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    edited_at TIMESTAMPTZ NULL,
    deleted_at TIMESTAMPTZ NULL,
    UNIQUE (chat_id, seq),
    UNIQUE (chat_id, id),
    UNIQUE (chat_id, sender_id, client_msg_id),
    FOREIGN KEY (chat_id, reply_to_id) REFERENCES messages(chat_id, id) ON DELETE RESTRICT
);

CREATE INDEX messages_search_tsv_gin_idx
    ON messages USING GIN (search_tsv)
    WHERE deleted_at IS NULL;

CREATE INDEX messages_body_trgm_gin_idx
    ON messages USING GIN (body gin_trgm_ops)
    WHERE deleted_at IS NULL;

-- 9. attachments
CREATE TABLE attachments (
    id UUID PRIMARY KEY,
    chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT,
    uploader_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    message_id UUID NULL REFERENCES messages(id) ON DELETE RESTRICT,
    kind TEXT NOT NULL CHECK (kind IN ('image', 'file')),
    original_filename TEXT NOT NULL CHECK (char_length(original_filename) BETWEEN 1 AND 255),
    mime_type TEXT NOT NULL,
    size_bytes BIGINT NOT NULL CHECK (size_bytes > 0),
    storage_rel_path TEXT NOT NULL UNIQUE,
    width INT NULL CHECK (width IS NULL OR width > 0),
    height INT NULL CHECK (height IS NULL OR height > 0),
    thumbhash BYTEA NULL,
    sha256 BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    orphan_since TIMESTAMPTZ NULL
);

CREATE INDEX attachments_message_idx
    ON attachments (message_id)
    WHERE message_id IS NOT NULL;

CREATE INDEX attachments_orphan_idx
    ON attachments (orphan_since)
    WHERE orphan_since IS NOT NULL;

-- 10. message_reactions
CREATE TABLE message_reactions (
    message_id UUID NOT NULL REFERENCES messages(id) ON DELETE RESTRICT,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    emoji TEXT NOT NULL CHECK (char_length(emoji) BETWEEN 1 AND 32),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (message_id, user_id, emoji)
);

-- 11. calls
CREATE TABLE calls (
    id UUID PRIMARY KEY,
    chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT,
    kind TEXT NOT NULL CHECK (kind IN ('dm', 'group')),
    status TEXT NOT NULL CHECK (status IN ('ringing', 'active', 'ended')),
    livekit_room TEXT NOT NULL UNIQUE,
    started_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    activated_at TIMESTAMPTZ NULL,
    ended_at TIMESTAMPTZ NULL,
    end_reason TEXT NULL
);

CREATE UNIQUE INDEX calls_chat_live_uidx
    ON calls (chat_id)
    WHERE status IN ('ringing', 'active');

-- 12. call_participants
CREATE TABLE call_participants (
    call_id UUID NOT NULL REFERENCES calls(id) ON DELETE RESTRICT,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    session_id UUID NULL REFERENCES sessions(id) ON DELETE RESTRICT,
    state TEXT NOT NULL CHECK (state IN ('ringing', 'joined', 'declined', 'left')),
    muted BOOLEAN NOT NULL DEFAULT FALSE,
    deafened BOOLEAN NOT NULL DEFAULT FALSE,
    camera_on BOOLEAN NOT NULL DEFAULT FALSE,
    joined_at TIMESTAMPTZ NULL,
    left_at TIMESTAMPTZ NULL,
    PRIMARY KEY (call_id, user_id)
);

-- 13. chat_events
CREATE TABLE chat_events (
    chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT,
    event_seq BIGINT NOT NULL CHECK (event_seq > 0),
    event_type TEXT NOT NULL,
    payload JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (chat_id, event_seq)
);

CREATE INDEX chat_events_created_at_idx
    ON chat_events (created_at);
