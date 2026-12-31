-- Stage 2.1 Block 3: observability columns on client telemetry and client diagnostic reports.

ALTER TABLE client_telemetry_events
    ADD COLUMN IF NOT EXISTS call_id UUID NULL,
    ADD COLUMN IF NOT EXISTS session_id TEXT NULL,
    ADD COLUMN IF NOT EXISTS os_version TEXT NULL,
    ADD COLUMN IF NOT EXISTS detail TEXT NULL,
    ADD COLUMN IF NOT EXISTS metrics_json JSONB NULL;

CREATE INDEX IF NOT EXISTS idx_client_telemetry_call_id_received_at
    ON client_telemetry_events (call_id, received_at DESC)
    WHERE call_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_client_telemetry_user_id_received_at
    ON client_telemetry_events (user_id, received_at DESC);

CREATE TABLE client_diagnostic_reports (
    id BIGSERIAL PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('crash', 'manual_bundle')),
    occurred_at TIMESTAMPTZ NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    client_version TEXT NULL,
    platform TEXT NULL,
    os_version TEXT NULL,
    call_id UUID NULL,
    summary TEXT NOT NULL,
    log_excerpt TEXT NOT NULL,
    metadata_json JSONB NULL
);

CREATE INDEX IF NOT EXISTS idx_client_diagnostic_reports_received_at_id
    ON client_diagnostic_reports (received_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_client_diagnostic_reports_call_id_received_at
    ON client_diagnostic_reports (call_id, received_at DESC)
    WHERE call_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_client_diagnostic_reports_user_id_received_at
    ON client_diagnostic_reports (user_id, received_at DESC);
