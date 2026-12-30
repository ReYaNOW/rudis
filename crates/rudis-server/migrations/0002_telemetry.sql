CREATE TABLE client_telemetry_events (
    id BIGSERIAL PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    occurred_at TIMESTAMPTZ NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    rtt_ms INTEGER,
    jitter_ms INTEGER,
    packet_loss_pct REAL,
    message_e2e_ms INTEGER,
    error_code TEXT,
    client_version TEXT,
    platform TEXT
);

CREATE INDEX idx_client_telemetry_received_at
    ON client_telemetry_events (received_at DESC);

CREATE INDEX idx_client_telemetry_kind_received_at
    ON client_telemetry_events (kind, received_at DESC);
