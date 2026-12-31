//! Client telemetry ingestion (`POST /api/v1/telemetry`), admin summary
//! (`GET /api/v1/admin/telemetry`), admin event log (`GET /api/v1/admin/telemetry/events`),
//! and 30-day retention pruning.

use axum::Json;
use axum::extract::{Query, State};
use chrono::{DateTime, Duration, Utc};
use rudis_proto::{
    AdminTelemetryErrorItemDto, AdminTelemetryEventDto, AdminTelemetryEventsResponse,
    AdminTelemetrySummaryDto, ErrorCode, MAX_TELEMETRY_DETAIL_LEN, MAX_TELEMETRY_ERROR_CODE_LEN,
    MAX_TELEMETRY_META_LEN, MAX_TELEMETRY_OS_VERSION_LEN, MAX_TELEMETRY_SESSION_ID_LEN,
    TelemetryBatchRequest, TelemetryBatchResponse, TelemetryEventKind, validate_telemetry_batch,
};
use serde::Deserialize;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AdminUser, ApiJson, AppError, AuthUser, UserRateScope};
use crate::routes_diagnostics::{sanitize_diagnostic_bounded, sanitize_diagnostic_json};

const DEFAULT_TELEMETRY_WINDOW_HOURS: u32 = 24;
const MIN_TELEMETRY_WINDOW_HOURS: u32 = 1;
const MAX_TELEMETRY_WINDOW_HOURS: u32 = 720;
const DEFAULT_TELEMETRY_EVENTS_HOURS: i64 = 24;
const MIN_TELEMETRY_EVENTS_HOURS: i64 = 1;
const MAX_TELEMETRY_EVENTS_HOURS: i64 = 720;
const DEFAULT_TELEMETRY_EVENTS_LIMIT: i64 = 100;
const MIN_TELEMETRY_EVENTS_LIMIT: i64 = 1;
const MAX_TELEMETRY_EVENTS_LIMIT: i64 = 500;
const RECENT_ERRORS_LIMIT: i64 = 15;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct TelemetrySummaryQuery {
    #[serde(default)]
    pub hours: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AdminTelemetryEventsQuery {
    #[serde(default)]
    pub hours: Option<i64>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub user_id: Option<Uuid>,
    #[serde(default)]
    pub call_id: Option<Uuid>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub error_only: Option<bool>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub cursor: Option<i64>,
}

fn clean_opt_str(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// `POST /api/v1/telemetry` — ingests a validated batch of client telemetry events.
pub async fn ingest_telemetry(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiJson(req): ApiJson<TelemetryBatchRequest>,
) -> Result<Json<TelemetryBatchResponse>, AppError> {
    state
        .rate_limiter
        .check_user(auth.user_id, UserRateScope::Telemetry)?;

    validate_telemetry_batch(&req).map_err(|msg| AppError::new(ErrorCode::ValidationError, msg))?;

    let now = Utc::now();
    let min_occurred = now - Duration::hours(24);
    let max_occurred = now + Duration::minutes(5);
    let accepted = req.events.len();

    let mut kinds = Vec::with_capacity(accepted);
    let mut occurred_ats = Vec::with_capacity(accepted);
    let mut rtt_mss = Vec::with_capacity(accepted);
    let mut jitter_mss = Vec::with_capacity(accepted);
    let mut packet_loss_pcts = Vec::with_capacity(accepted);
    let mut message_e2e_mss = Vec::with_capacity(accepted);
    let mut error_codes = Vec::with_capacity(accepted);
    let mut client_versions = Vec::with_capacity(accepted);
    let mut platforms = Vec::with_capacity(accepted);
    let mut call_ids = Vec::with_capacity(accepted);
    let mut session_ids = Vec::with_capacity(accepted);
    let mut os_versions = Vec::with_capacity(accepted);
    let mut details = Vec::with_capacity(accepted);
    let mut metrics_jsons = Vec::with_capacity(accepted);

    for ev in req.events {
        kinds.push(ev.kind.as_str().to_owned());
        occurred_ats.push(ev.occurred_at.clamp(min_occurred, max_occurred));
        rtt_mss.push(ev.rtt_ms.and_then(|v| i32::try_from(v).ok()));
        jitter_mss.push(ev.jitter_ms.and_then(|v| i32::try_from(v).ok()));
        packet_loss_pcts.push(ev.packet_loss_pct);
        message_e2e_mss.push(ev.message_e2e_ms.and_then(|v| i32::try_from(v).ok()));
        error_codes.push(
            ev.error_code
                .as_deref()
                .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_ERROR_CODE_LEN)),
        );
        client_versions.push(
            ev.client_version
                .as_deref()
                .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_META_LEN)),
        );
        platforms.push(
            ev.platform
                .as_deref()
                .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_META_LEN)),
        );
        call_ids.push(ev.call_id);
        session_ids.push(
            ev.session_id
                .as_deref()
                .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_SESSION_ID_LEN)),
        );
        os_versions.push(
            ev.os_version
                .as_deref()
                .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_OS_VERSION_LEN)),
        );
        details.push(
            ev.detail
                .as_deref()
                .map(|s| sanitize_diagnostic_bounded(s, MAX_TELEMETRY_DETAIL_LEN)),
        );
        metrics_jsons.push(ev.metrics_json.map(sanitize_diagnostic_json));
    }

    sqlx::query(
        "INSERT INTO client_telemetry_events \
         (user_id, kind, occurred_at, rtt_ms, jitter_ms, packet_loss_pct, \
          message_e2e_ms, error_code, client_version, platform, \
          call_id, session_id, os_version, detail, metrics_json) \
         SELECT $1, * FROM UNNEST(\
             $2::text[], $3::timestamptz[], $4::int4[], $5::int4[], $6::real[], \
             $7::int4[], $8::text[], $9::text[], $10::text[], \
             $11::uuid[], $12::text[], $13::text[], $14::text[], $15::jsonb[]\
         )",
    )
    .bind(auth.user_id)
    .bind(kinds)
    .bind(occurred_ats)
    .bind(rtt_mss)
    .bind(jitter_mss)
    .bind(packet_loss_pcts)
    .bind(message_e2e_mss)
    .bind(error_codes)
    .bind(client_versions)
    .bind(platforms)
    .bind(call_ids)
    .bind(session_ids)
    .bind(os_versions)
    .bind(details)
    .bind(metrics_jsons)
    .execute(&state.pool)
    .await?;

    Ok(Json(TelemetryBatchResponse { accepted }))
}

/// `GET /api/v1/admin/telemetry` — aggregates client telemetry over the requested window.
pub async fn admin_telemetry_summary(
    State(state): State<AppState>,
    _admin: AdminUser,
    Query(query): Query<TelemetrySummaryQuery>,
) -> Result<Json<AdminTelemetrySummaryDto>, AppError> {
    let window_hours = query
        .hours
        .unwrap_or(DEFAULT_TELEMETRY_WINDOW_HOURS)
        .clamp(MIN_TELEMETRY_WINDOW_HOURS, MAX_TELEMETRY_WINDOW_HOURS);
    let since = Utc::now() - Duration::hours(i64::from(window_hours));

    let agg_row = sqlx::query(
        "SELECT \
             COUNT(*)::BIGINT AS total_events, \
             COUNT(DISTINCT user_id)::BIGINT AS active_reporters, \
             COUNT(*) FILTER (WHERE kind = 'call_sample')::BIGINT AS call_samples, \
             (AVG(rtt_ms) FILTER (WHERE kind = 'call_sample' AND rtt_ms IS NOT NULL))::DOUBLE PRECISION AS avg_rtt_ms, \
             (percentile_cont(0.95) WITHIN GROUP (ORDER BY rtt_ms) FILTER (WHERE kind = 'call_sample' AND rtt_ms IS NOT NULL))::DOUBLE PRECISION AS p95_rtt_ms, \
             (AVG(jitter_ms) FILTER (WHERE kind = 'call_sample' AND jitter_ms IS NOT NULL))::DOUBLE PRECISION AS avg_jitter_ms, \
             (percentile_cont(0.95) WITHIN GROUP (ORDER BY jitter_ms) FILTER (WHERE kind = 'call_sample' AND jitter_ms IS NOT NULL))::DOUBLE PRECISION AS p95_jitter_ms, \
             (AVG(packet_loss_pct) FILTER (WHERE kind = 'call_sample' AND packet_loss_pct IS NOT NULL))::DOUBLE PRECISION AS avg_packet_loss_pct, \
             (percentile_cont(0.95) WITHIN GROUP (ORDER BY packet_loss_pct) FILTER (WHERE kind = 'call_sample' AND packet_loss_pct IS NOT NULL))::DOUBLE PRECISION AS p95_packet_loss_pct, \
             COUNT(*) FILTER (WHERE kind = 'message_e2e')::BIGINT AS message_samples, \
             (AVG(message_e2e_ms) FILTER (WHERE kind = 'message_e2e' AND message_e2e_ms IS NOT NULL))::DOUBLE PRECISION AS avg_message_e2e_ms, \
             (percentile_cont(0.95) WITHIN GROUP (ORDER BY message_e2e_ms) FILTER (WHERE kind = 'message_e2e' AND message_e2e_ms IS NOT NULL))::DOUBLE PRECISION AS p95_message_e2e_ms, \
             COUNT(*) FILTER (WHERE kind = 'ws_error')::BIGINT AS ws_errors, \
             COUNT(*) FILTER (WHERE kind = 'rtc_error')::BIGINT AS rtc_errors, \
             COUNT(*) FILTER (WHERE kind = 'upload_error')::BIGINT AS upload_errors \
         FROM client_telemetry_events \
         WHERE received_at >= $1",
    )
    .bind(since)
    .fetch_one(&state.pool)
    .await?;

    let err_rows = sqlx::query(
        "SELECT e.occurred_at, e.kind, e.error_code, e.platform, e.client_version, \
                COALESCE(u.username, u.display_name) AS username \
         FROM client_telemetry_events e \
         JOIN users u ON u.id = e.user_id \
         WHERE e.received_at >= $1 \
           AND e.kind IN ('ws_error', 'rtc_error', 'upload_error') \
         ORDER BY e.received_at DESC, e.id DESC \
         LIMIT $2",
    )
    .bind(since)
    .bind(RECENT_ERRORS_LIMIT)
    .fetch_all(&state.pool)
    .await?;

    let mut recent_errors = Vec::with_capacity(err_rows.len());
    for row in &err_rows {
        let kind_str: String = row.try_get("kind")?;
        if let Some(kind) = TelemetryEventKind::from_str_opt(&kind_str) {
            let occurred_at: DateTime<Utc> = row.try_get("occurred_at")?;
            recent_errors.push(AdminTelemetryErrorItemDto {
                occurred_at,
                kind,
                error_code: row.try_get("error_code")?,
                platform: row.try_get("platform")?,
                client_version: row.try_get("client_version")?,
                username: row.try_get("username")?,
            });
        }
    }

    Ok(Json(AdminTelemetrySummaryDto {
        window_hours,
        total_events: agg_row.try_get("total_events")?,
        active_reporters: agg_row.try_get("active_reporters")?,
        call_samples: agg_row.try_get("call_samples")?,
        avg_rtt_ms: agg_row.try_get("avg_rtt_ms")?,
        p95_rtt_ms: agg_row.try_get("p95_rtt_ms")?,
        avg_jitter_ms: agg_row.try_get("avg_jitter_ms")?,
        p95_jitter_ms: agg_row.try_get("p95_jitter_ms")?,
        avg_packet_loss_pct: agg_row.try_get("avg_packet_loss_pct")?,
        p95_packet_loss_pct: agg_row.try_get("p95_packet_loss_pct")?,
        message_samples: agg_row.try_get("message_samples")?,
        avg_message_e2e_ms: agg_row.try_get("avg_message_e2e_ms")?,
        p95_message_e2e_ms: agg_row.try_get("p95_message_e2e_ms")?,
        ws_errors: agg_row.try_get("ws_errors")?,
        rtc_errors: agg_row.try_get("rtc_errors")?,
        upload_errors: agg_row.try_get("upload_errors")?,
        recent_errors,
    }))
}

/// `GET /api/v1/admin/telemetry/events` — filtered, keyset-paginated client telemetry events.
pub async fn admin_telemetry_events(
    State(state): State<AppState>,
    _admin: AdminUser,
    Query(query): Query<AdminTelemetryEventsQuery>,
) -> Result<Json<AdminTelemetryEventsResponse>, AppError> {
    let window_hours = query
        .hours
        .unwrap_or(DEFAULT_TELEMETRY_EVENTS_HOURS)
        .clamp(MIN_TELEMETRY_EVENTS_HOURS, MAX_TELEMETRY_EVENTS_HOURS);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_TELEMETRY_EVENTS_LIMIT)
        .clamp(MIN_TELEMETRY_EVENTS_LIMIT, MAX_TELEMETRY_EVENTS_LIMIT);
    let since = Utc::now() - Duration::hours(window_hours);

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(
        "SELECT e.id, e.user_id, COALESCE(u.username, u.display_name) AS username, \
                e.kind, e.occurred_at, e.received_at, e.rtt_ms, e.jitter_ms, \
                e.packet_loss_pct, e.message_e2e_ms, e.error_code, e.client_version, \
                e.platform, e.call_id, e.session_id, e.os_version, e.detail, e.metrics_json \
         FROM client_telemetry_events e \
         JOIN users u ON u.id = e.user_id \
         WHERE e.received_at >= ",
    );
    qb.push_bind(since);

    if let Some(kind) = clean_opt_str(query.kind) {
        qb.push(" AND e.kind = ");
        qb.push_bind(kind);
    }
    if let Some(username) = clean_opt_str(query.username) {
        qb.push(" AND LOWER(COALESCE(u.username, u.display_name)) = LOWER(");
        qb.push_bind(username);
        qb.push(")");
    }
    if let Some(user_id) = query.user_id {
        qb.push(" AND e.user_id = ");
        qb.push_bind(user_id);
    }
    if let Some(call_id) = query.call_id {
        qb.push(" AND e.call_id = ");
        qb.push_bind(call_id);
    }
    if let Some(platform) = clean_opt_str(query.platform) {
        qb.push(" AND e.platform = ");
        qb.push_bind(platform);
    }
    if let Some(client_version) = clean_opt_str(query.client_version) {
        qb.push(" AND e.client_version = ");
        qb.push_bind(client_version);
    }
    if query.error_only == Some(true) {
        qb.push(
            " AND (e.kind IN ('ws_error', 'rtc_error', 'upload_error', 'auth_error', 'update_error', 'audio_glitch') \
                   OR e.error_code IS NOT NULL)",
        );
    }
    if let Some(cursor) = query.cursor {
        qb.push(" AND e.id < ");
        qb.push_bind(cursor);
    }

    qb.push(" ORDER BY e.id DESC LIMIT ");
    qb.push_bind(limit + 1);

    let rows = qb.build().fetch_all(&state.pool).await?;
    let limit_usize = usize::try_from(limit).unwrap_or(100);
    let has_more = rows.len() > limit_usize;
    let take_len = rows.len().min(limit_usize);

    let mut events = Vec::with_capacity(take_len);
    for row in rows.into_iter().take(take_len) {
        events.push(AdminTelemetryEventDto {
            id: row.try_get("id")?,
            user_id: row.try_get("user_id")?,
            username: row.try_get("username")?,
            kind: row.try_get("kind")?,
            occurred_at: row.try_get("occurred_at")?,
            received_at: row.try_get("received_at")?,
            rtt_ms: row.try_get("rtt_ms")?,
            jitter_ms: row.try_get("jitter_ms")?,
            packet_loss_pct: row.try_get("packet_loss_pct")?,
            message_e2e_ms: row.try_get("message_e2e_ms")?,
            error_code: row.try_get("error_code")?,
            client_version: row.try_get("client_version")?,
            platform: row.try_get("platform")?,
            call_id: row.try_get("call_id")?,
            session_id: row.try_get("session_id")?,
            os_version: row.try_get("os_version")?,
            detail: row.try_get("detail")?,
            metrics_json: row.try_get("metrics_json")?,
        });
    }

    let next_cursor = if has_more {
        events.last().map(|ev| ev.id)
    } else {
        None
    };

    Ok(Json(AdminTelemetryEventsResponse {
        events,
        next_cursor,
    }))
}

/// Prunes `client_telemetry_events` older than 30 days by `received_at`.
pub async fn prune_old_telemetry_events(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "DELETE FROM client_telemetry_events WHERE received_at < now() - interval '30 days'",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
