//! Background call reconciler: 45s ringing timeout and 30s active-call LiveKit reconciliation.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rudis_proto::{CallParticipantState, CallStatus, ServerWsFrame};
use sqlx::Row;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AppError;
use crate::routes_calls::{
    call_summary_from_dto, load_call_dto, load_call_participants, parse_call_kind,
    parse_call_status, should_end_call,
};

/// Ringing timeout before the reconciler ends an unanswered DM call (45 seconds).
pub const CALL_RINGING_TIMEOUT_SECS: i64 = 45;
/// Grace window from `COALESCE(activated_at, started_at)` and `joined_at` before reconciler evicts (30s).
pub const CALL_ACTIVE_GRACE_SECS: i64 = 30;
/// Background reconciler cadence (30 seconds).
pub const CALL_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

/// Summary returned by [`reconcile_calls_once`] for logging and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub timed_out_ringing: u64,
    pub ended_active: u64,
    pub updated_active: u64,
}

/// Returns `true` if a `joined` participant absent from LiveKit should be marked `left`.
///
/// Protects participants whose `joined_at` is missing, within `CALL_ACTIVE_GRACE_SECS` of
/// `polled_at`, or later than `polled_at` (concurrent join while `ListParticipants` was in flight).
#[must_use]
pub fn should_evict_missing_participant(
    joined_at: Option<DateTime<Utc>>,
    polled_at: DateTime<Utc>,
) -> bool {
    joined_at
        .is_some_and(|t| polled_at.signed_duration_since(t).num_seconds() >= CALL_ACTIVE_GRACE_SECS)
}

/// Executes one full pass of call reconciliation:
/// 1. Ends `ringing` calls older than 45 seconds (`end_reason = 'timeout'`).
/// 2. Reconciles `active` calls older than 30 seconds from `COALESCE(activated_at, started_at)`
///    against LiveKit `ListParticipants` (Twirp `404` -> 0 participants; transport/5xx -> skip),
///    skipping individual participants still within their `joined_at` 30s grace window.
pub async fn reconcile_calls_once(state: &AppState) -> Result<ReconcileReport, AppError> {
    let mut report = ReconcileReport::default();

    // 1. 45s ringing timeout.
    let stale_ringing: Vec<(Uuid, Uuid, String)> = sqlx::query(
        "SELECT id, chat_id, livekit_room \
         FROM calls \
         WHERE status = 'ringing' \
           AND started_at < now() - make_interval(secs => $1)",
    )
    .bind(CALL_RINGING_TIMEOUT_SECS as f64)
    .fetch_all(&state.pool)
    .await?
    .into_iter()
    .filter_map(|row| {
        Some((
            row.try_get("id").ok()?,
            row.try_get("chat_id").ok()?,
            row.try_get("livekit_room").ok()?,
        ))
    })
    .collect();

    for (call_id, chat_id, livekit_room) in stale_ringing {
        let mut tx = state.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE calls \
             SET status = 'ended', ended_at = now(), end_reason = 'timeout' \
             WHERE id = $1 AND status = 'ringing' \
             RETURNING id",
        )
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?;

        if updated.is_some() {
            sqlx::query(
                "UPDATE call_participants \
                 SET state = 'left', left_at = now() \
                 WHERE call_id = $1 AND state IN ('ringing', 'joined')",
            )
            .bind(call_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

            if let Err(err) = state.livekit.delete_room(&livekit_room).await {
                tracing::warn!(room = %livekit_room, error = %err, "livekit delete_room failed on ringing timeout");
            }
            state
                .events
                .publish_chat_event(
                    chat_id,
                    ServerWsFrame::CallEnded {
                        call_id,
                        chat_id,
                        end_reason: Some("timeout".to_owned()),
                    },
                )
                .await;
            report.timed_out_ringing = report.timed_out_ringing.saturating_add(1);
        }
    }

    // 2. Active calls past 30s grace from COALESCE(activated_at, started_at).
    let active_candidates: Vec<(Uuid, Uuid, String)> = sqlx::query(
        "SELECT id, chat_id, livekit_room \
         FROM calls \
         WHERE status = 'active' \
           AND COALESCE(activated_at, started_at) < now() - make_interval(secs => $1)",
    )
    .bind(CALL_ACTIVE_GRACE_SECS as f64)
    .fetch_all(&state.pool)
    .await?
    .into_iter()
    .filter_map(|row| {
        Some((
            row.try_get("id").ok()?,
            row.try_get("chat_id").ok()?,
            row.try_get("livekit_room").ok()?,
        ))
    })
    .collect();

    for (call_id, chat_id, livekit_room) in active_candidates {
        let polled_at = Utc::now();
        let live_identities = match state.livekit.list_participants(&livekit_room).await {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(
                    call_id = %call_id,
                    room = %livekit_room,
                    error = %err,
                    "reconciler skipping active call because LiveKit is unavailable"
                );
                continue;
            }
        };
        let live_set: HashSet<String> = live_identities.into_iter().collect();

        let mut tx = state.pool.begin().await?;
        let Some(row) = sqlx::query(
            "SELECT kind, status, COALESCE(activated_at, started_at) AS ref_time \
             FROM calls \
             WHERE id = $1 \
             FOR UPDATE",
        )
        .bind(call_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            continue;
        };

        let kind = parse_call_kind(&row.try_get::<String, _>("kind")?);
        let status = parse_call_status(&row.try_get::<String, _>("status")?);
        let ref_time: DateTime<Utc> = row.try_get("ref_time")?;
        if status != CallStatus::Active
            || polled_at.signed_duration_since(ref_time).num_seconds() < CALL_ACTIVE_GRACE_SECS
        {
            continue;
        }

        let participants = load_call_participants(&mut tx, call_id).await?;
        let mut evicted_user_ids = Vec::new();
        for p in &participants {
            if p.state == CallParticipantState::Joined
                && !live_set.contains(&p.user_id.to_string())
                && should_evict_missing_participant(p.joined_at, polled_at)
            {
                let res = sqlx::query(
                    "UPDATE call_participants \
                     SET state = 'left', left_at = now() \
                     WHERE call_id = $1 AND user_id = $2 AND state = 'joined'",
                )
                .bind(call_id)
                .bind(p.user_id)
                .execute(&mut *tx)
                .await?;
                if res.rows_affected() > 0 {
                    evicted_user_ids.push(p.user_id);
                }
            }
        }

        let updated_participants = load_call_participants(&mut tx, call_id).await?;
        let remaining_joined = updated_participants
            .iter()
            .filter(|p| p.state == CallParticipantState::Joined)
            .count();

        if should_end_call(kind, CallStatus::Active, remaining_joined) {
            sqlx::query(
                "UPDATE calls \
                 SET status = 'ended', ended_at = now(), end_reason = 'reconciler_empty' \
                 WHERE id = $1 AND status = 'active'",
            )
            .bind(call_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE call_participants \
                 SET state = 'left', left_at = now() \
                 WHERE call_id = $1 AND state IN ('ringing', 'joined')",
            )
            .bind(call_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

            if let Err(err) = state.livekit.delete_room(&livekit_room).await {
                tracing::warn!(room = %livekit_room, error = %err, "livekit delete_room failed on reconciler end");
            }
            state
                .events
                .publish_chat_event(
                    chat_id,
                    ServerWsFrame::CallEnded {
                        call_id,
                        chat_id,
                        end_reason: Some("reconciler_empty".to_owned()),
                    },
                )
                .await;
            report.ended_active = report.ended_active.saturating_add(1);
        } else if !evicted_user_ids.is_empty() {
            let call = load_call_dto(&mut tx, call_id).await?;
            tx.commit().await?;

            for user_id in evicted_user_ids {
                let identity = user_id.to_string();
                if let Err(err) = state
                    .livekit
                    .remove_participant(&livekit_room, &identity)
                    .await
                {
                    tracing::warn!(
                        room = %livekit_room,
                        user_id = %user_id,
                        error = %err,
                        "livekit remove_participant failed on reconciler eviction"
                    );
                }
            }

            let summary = call_summary_from_dto(&call);
            state
                .events
                .publish_chat_event(
                    chat_id,
                    ServerWsFrame::CallUpdated {
                        call: Box::new(summary),
                        accepted_session_id: None,
                    },
                )
                .await;
            report.updated_active = report.updated_active.saturating_add(1);
        }
    }

    Ok(report)
}

/// Spawns the background call reconciler (runs immediately on startup + every 30 seconds).
pub fn spawn_call_reconciler(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CALL_RECONCILE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match reconcile_calls_once(&state).await {
                Ok(rep) => {
                    if rep.timed_out_ringing > 0 || rep.ended_active > 0 || rep.updated_active > 0 {
                        tracing::info!(?rep, "call reconciler pass completed");
                    }
                }
                Err(err) => {
                    tracing::warn!(error = ?err, "call reconciler pass failed");
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use chrono::Duration as ChronoDuration;

    use super::*;

    #[test]
    fn should_evict_missing_participant_protects_grace_and_concurrent_join() {
        let polled_at = Utc::now();
        assert!(!should_evict_missing_participant(None, polled_at));
        assert!(!should_evict_missing_participant(
            Some(polled_at + ChronoDuration::seconds(2)),
            polled_at,
        ));
        assert!(!should_evict_missing_participant(
            Some(polled_at - ChronoDuration::seconds(CALL_ACTIVE_GRACE_SECS - 1)),
            polled_at,
        ));
        assert!(should_evict_missing_participant(
            Some(polled_at - ChronoDuration::seconds(CALL_ACTIVE_GRACE_SECS)),
            polled_at,
        ));
        assert!(should_evict_missing_participant(
            Some(polled_at - ChronoDuration::seconds(CALL_ACTIVE_GRACE_SECS + 15)),
            polled_at,
        ));
    }
}
