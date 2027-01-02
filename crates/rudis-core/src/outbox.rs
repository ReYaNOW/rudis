//! Persistent per-account disk-backed outbox (`outbox.json`) with strict per-chat FIFO
//! ordering, exponential retry backoff, and crash-safe `Sending -> Queued` normalization.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rudis_proto::{ApiError, ErrorCode};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::diagnostics::normalize_diagnostic_server_url;
use crate::http_client::HttpError;
use crate::store::OutboxEntry;
use crate::traits::{StateStorage, StorageError};
use crate::ui_contract::OutboxStatus;

/// Relative path inside [`StateStorage`] for the persisted outbox queue.
pub const OUTBOX_STORAGE_PATH: &str = "outbox.json";

/// User-facing status message when an offline message's attachment expired on the server
/// (`400 AttachmentInvalid`).
pub const OUTBOX_ATTACHMENT_EXPIRED_MESSAGE: &str =
    "Вложение истекло за время оффлайна — повторите отправку";

/// Exponential retry backoff schedule (seconds) for transient outbox errors.
pub const OUTBOX_BACKOFF_SECS: [u64; 6] = [1, 2, 4, 8, 15, 30];

const OUTBOX_FILE_VERSION: u32 = 1;

/// Returns the backoff delay for a 1-indexed retry `attempt` (`1s -> 2s -> 4s -> 8s -> 15s -> 30s`).
#[must_use]
pub fn outbox_backoff_delay(attempt: u32) -> Duration {
    let idx = usize::try_from(attempt.saturating_sub(1))
        .unwrap_or(OUTBOX_BACKOFF_SECS.len() - 1)
        .min(OUTBOX_BACKOFF_SECS.len() - 1);
    Duration::from_secs(OUTBOX_BACKOFF_SECS[idx])
}

/// Classifies an [`HttpError`] from `POST /messages` into `(display_error, retryable)`.
///
/// Transient network errors, `408`, `429`, and `5xx` are retryable; permanent `4xx` errors
/// transition directly to `Failed`, with `400 AttachmentInvalid` mapped to
/// [`OUTBOX_ATTACHMENT_EXPIRED_MESSAGE`].
#[must_use]
pub fn classify_outbox_error(err: &HttpError) -> (String, bool) {
    match err {
        HttpError::Api {
            status: 400,
            error:
                ApiError {
                    code: ErrorCode::AttachmentInvalid,
                    ..
                },
        } => (OUTBOX_ATTACHMENT_EXPIRED_MESSAGE.to_string(), false),
        HttpError::Transport(_) => (err.to_string(), true),
        HttpError::Api { status, .. } | HttpError::HttpStatus { status, .. }
            if *status >= 500 || *status == 408 || *status == 429 =>
        {
            (err.to_string(), true)
        }
        _ => (err.to_string(), false),
    }
}

/// Outcome of an explicit user retry (`CoreCommand::RetryOutbox`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboxRetryOutcome {
    /// Entry was not found or is already `Sending`.
    Noop,
    /// Entry was reset to `Queued` behind an active `Sending` or earlier `Queued` entry in the
    /// same chat; state and persistence must be refreshed without dispatching immediately.
    RequeuedBehindHead,
    /// Entry was transitioned to `Sending` and must be dispatched immediately.
    DispatchNow(DiskOutboxEntry),
}

/// Internal delivery state persisted inside [`DiskOutbox`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DiskOutboxStatus {
    Queued {
        attempts: u32,
        next_retry_at: Option<DateTime<Utc>>,
    },
    Sending,
    Failed {
        error: String,
        retryable: bool,
    },
}

/// Single persisted outbox message record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskOutboxEntry {
    pub client_msg_id: Uuid,
    pub chat_id: Uuid,
    pub body: String,
    pub reply_to_id: Option<Uuid>,
    pub attachment_ids: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
    pub status: DiskOutboxStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl DiskOutboxEntry {
    /// Creates a freshly queued outbox entry ready for immediate dispatch.
    #[must_use]
    pub fn new_queued(
        client_msg_id: Uuid,
        chat_id: Uuid,
        body: String,
        reply_to_id: Option<Uuid>,
        attachment_ids: Vec<Uuid>,
    ) -> Self {
        Self {
            client_msg_id,
            chat_id,
            body,
            reply_to_id,
            attachment_ids,
            created_at: Utc::now(),
            status: DiskOutboxStatus::Queued {
                attempts: 0,
                next_retry_at: None,
            },
            attempts: 0,
            last_error: None,
        }
    }

    /// Maps the internal [`DiskOutboxStatus`] into the frozen [`OutboxStatus`] UI contract.
    #[must_use]
    pub fn to_ui_status(&self) -> OutboxStatus {
        match &self.status {
            DiskOutboxStatus::Sending => OutboxStatus::Sending,
            DiskOutboxStatus::Queued { attempts: 0, .. } => OutboxStatus::Sending,
            DiskOutboxStatus::Queued { .. } => OutboxStatus::Failed {
                error: self.last_error.clone().unwrap_or_default(),
                retryable: true,
            },
            DiskOutboxStatus::Failed { error, retryable } => OutboxStatus::Failed {
                error: error.clone(),
                retryable: *retryable,
            },
        }
    }

    /// Converts this record into a store [`OutboxEntry`] for UI snapshot projection.
    #[must_use]
    pub fn to_store_entry(&self) -> OutboxEntry {
        OutboxEntry {
            client_msg_id: self.client_msg_id,
            chat_id: self.chat_id,
            body: self.body.clone(),
            reply_to_id: self.reply_to_id,
            attachment_ids: self.attachment_ids.clone(),
            created_at: self.created_at,
            status: self.to_ui_status(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DiskOutboxFile {
    version: u32,
    server_url: String,
    user_id: Uuid,
    entries: Vec<DiskOutboxEntry>,
}

/// Persistent per-account outbox with strict per-chat FIFO dispatch and backoff scheduling.
#[derive(Clone, Debug)]
pub struct DiskOutbox {
    server_url: String,
    user_id: Uuid,
    entries: Vec<DiskOutboxEntry>,
}

impl DiskOutbox {
    /// Creates an empty outbox bound to `(server_url, user_id)`.
    #[must_use]
    pub fn new(server_url: &str, user_id: Uuid) -> Self {
        Self {
            server_url: normalize_diagnostic_server_url(server_url),
            user_id,
            entries: Vec::new(),
        }
    }

    /// Loads `outbox.json` from `storage` for `(server_url, user_id)`.
    ///
    /// - Missing, corrupted, or foreign-account files are discarded (never leaked across accounts).
    /// - Any `Sending` entries left behind by a crash/restart are normalized back to `Queued`
    ///   so they are never permanently stuck and never double-dispatched.
    #[must_use]
    pub fn load(storage: &dyn StateStorage, server_url: &str, user_id: Uuid) -> Self {
        let normalized_url = normalize_diagnostic_server_url(server_url);
        let raw = match storage.read_file(OUTBOX_STORAGE_PATH) {
            Ok(Some(bytes)) => bytes,
            Ok(None) | Err(_) => return Self::new(&normalized_url, user_id),
        };

        let Ok(mut parsed) = serde_json::from_slice::<DiskOutboxFile>(&raw) else {
            let _ = storage.delete_file(OUTBOX_STORAGE_PATH);
            return Self::new(&normalized_url, user_id);
        };

        let parsed_url = normalize_diagnostic_server_url(&parsed.server_url);
        if parsed.version != OUTBOX_FILE_VERSION
            || parsed_url != normalized_url
            || parsed.user_id != user_id
        {
            let _ = storage.delete_file(OUTBOX_STORAGE_PATH);
            return Self::new(&normalized_url, user_id);
        }

        let mut normalized_any = false;
        let mut seen = HashSet::with_capacity(parsed.entries.len());
        parsed
            .entries
            .retain(|entry| seen.insert(entry.client_msg_id));

        for entry in &mut parsed.entries {
            if matches!(entry.status, DiskOutboxStatus::Sending) {
                entry.status = DiskOutboxStatus::Queued {
                    attempts: entry.attempts,
                    next_retry_at: None,
                };
                normalized_any = true;
            } else if let DiskOutboxStatus::Queued { attempts, .. } = entry.status
                && entry.attempts < attempts
            {
                entry.attempts = attempts;
            }
        }

        let outbox = Self {
            server_url: normalized_url,
            user_id,
            entries: parsed.entries,
        };
        if normalized_any {
            let _ = outbox.save(storage);
        }
        outbox
    }

    /// Atomically persists the outbox to `outbox.json` via [`StateStorage`].
    ///
    /// In-flight `Sending` states are normalized to `Queued` on disk so a sudden crash never
    /// freezes an entry as `Sending`.
    pub fn save(&self, storage: &dyn StateStorage) -> Result<(), StorageError> {
        if self.entries.is_empty() {
            return storage.delete_file(OUTBOX_STORAGE_PATH);
        }
        let disk_entries = self
            .entries
            .iter()
            .map(|entry| {
                let mut cloned = entry.clone();
                if matches!(cloned.status, DiskOutboxStatus::Sending) {
                    cloned.status = DiskOutboxStatus::Queued {
                        attempts: cloned.attempts,
                        next_retry_at: None,
                    };
                }
                cloned
            })
            .collect();
        let file = DiskOutboxFile {
            version: OUTBOX_FILE_VERSION,
            server_url: self.server_url.clone(),
            user_id: self.user_id,
            entries: disk_entries,
        };
        let bytes = serde_json::to_vec(&file)
            .map_err(|err| StorageError::Io(format!("failed to serialize outbox: {err}")))?;
        storage.write_file(OUTBOX_STORAGE_PATH, &bytes)
    }

    /// Removes `outbox.json` from `storage`.
    pub fn clear_storage(storage: &dyn StateStorage) {
        let _ = storage.delete_file(OUTBOX_STORAGE_PATH);
    }

    /// Returns the account scope `(server_url, user_id)` this outbox belongs to.
    #[must_use]
    pub fn scope(&self) -> (&str, Uuid) {
        (&self.server_url, self.user_id)
    }

    /// Returns all entries in FIFO insertion order.
    #[must_use]
    pub fn entries(&self) -> &[DiskOutboxEntry] {
        &self.entries
    }

    /// Returns `true` if there are no entries in the outbox.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Enqueues a new entry if `client_msg_id` is not already present.
    pub fn enqueue(&mut self, entry: DiskOutboxEntry) -> bool {
        if self
            .entries
            .iter()
            .any(|existing| existing.client_msg_id == entry.client_msg_id)
        {
            return false;
        }
        self.entries.push(entry);
        true
    }

    /// Removes a confirmed entry by `client_msg_id`.
    pub fn on_ack(&mut self, client_msg_id: Uuid) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.client_msg_id != client_msg_id);
        self.entries.len() != before
    }

    /// Removes all entries belonging to `chat_id` (e.g. after leaving or being kicked).
    pub fn remove_chat(&mut self, chat_id: Uuid) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.chat_id != chat_id);
        self.entries.len() != before
    }

    /// Removes entries in `chat_id` whose `client_msg_id` has already been delivered in a resync.
    pub fn retain_not_delivered(
        &mut self,
        chat_id: Uuid,
        delivered_client_ids: &HashSet<Uuid>,
    ) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| {
            !(entry.chat_id == chat_id && delivered_client_ids.contains(&entry.client_msg_id))
        });
        self.entries.len() != before
    }

    /// Returns `true` if `client_msg_id` is currently in flight (`Sending`).
    #[must_use]
    pub fn is_sending(&self, client_msg_id: Uuid) -> bool {
        self.entries.iter().any(|e| {
            e.client_msg_id == client_msg_id && matches!(e.status, DiskOutboxStatus::Sending)
        })
    }

    /// Returns `true` if any entry for `chat_id` is currently `Sending`.
    #[must_use]
    pub fn has_sending_in_chat(&self, chat_id: Uuid) -> bool {
        self.entries
            .iter()
            .any(|e| e.chat_id == chat_id && matches!(e.status, DiskOutboxStatus::Sending))
    }

    /// Selects and marks as `Sending` the next ready entry for each idle chat in strict per-chat
    /// FIFO order (at most one `Sending` entry per `chat_id` at any time).
    ///
    /// A head-of-line `Queued` entry that is still in retry backoff blocks subsequent entries in
    /// the same chat; permanently `Failed` entries do not block subsequent entries.
    pub fn take_next_ready(&mut self, now: DateTime<Utc>) -> Vec<DiskOutboxEntry> {
        let mut busy_chats: HashSet<Uuid> = self
            .entries
            .iter()
            .filter(|e| matches!(e.status, DiskOutboxStatus::Sending))
            .map(|e| e.chat_id)
            .collect();

        let mut dispatched = Vec::new();
        for entry in &mut self.entries {
            if busy_chats.contains(&entry.chat_id) {
                continue;
            }
            if let DiskOutboxStatus::Queued { next_retry_at, .. } = entry.status {
                busy_chats.insert(entry.chat_id);
                if next_retry_at.is_none_or(|due| due <= now) {
                    entry.status = DiskOutboxStatus::Sending;
                    dispatched.push(entry.clone());
                }
            }
        }
        dispatched
    }

    /// Handles an explicit user retry (`CoreCommand::RetryOutbox`), skipping entries that are
    /// already `Sending` and respecting per-chat FIFO if another entry in the same chat is in
    /// flight or an earlier `Queued` entry is ahead of it.
    pub fn retry_explicit(&mut self, client_msg_id: Uuid) -> OutboxRetryOutcome {
        let Some(idx) = self
            .entries
            .iter()
            .position(|e| e.client_msg_id == client_msg_id)
        else {
            return OutboxRetryOutcome::Noop;
        };
        if matches!(self.entries[idx].status, DiskOutboxStatus::Sending) {
            return OutboxRetryOutcome::Noop;
        }
        let chat_id = self.entries[idx].chat_id;
        let has_earlier_queued = self.entries[..idx]
            .iter()
            .any(|e| e.chat_id == chat_id && matches!(e.status, DiskOutboxStatus::Queued { .. }));
        if self.has_sending_in_chat(chat_id) || has_earlier_queued {
            self.entries[idx].status = DiskOutboxStatus::Queued {
                attempts: 0,
                next_retry_at: None,
            };
            self.entries[idx].attempts = 0;
            self.entries[idx].last_error = None;
            return OutboxRetryOutcome::RequeuedBehindHead;
        }
        self.entries[idx].status = DiskOutboxStatus::Sending;
        OutboxRetryOutcome::DispatchNow(self.entries[idx].clone())
    }

    /// Records a send failure for `client_msg_id`.
    ///
    /// - Transient (`retryable == true`): increments `attempts` and schedules exponential backoff
    ///   (`1s -> 2s -> 4s -> 8s -> 15s -> 30s`) in [`DiskOutboxStatus::Queued`].
    /// - Permanent (`retryable == false`): transitions to [`DiskOutboxStatus::Failed`].
    pub fn on_failure(
        &mut self,
        client_msg_id: Uuid,
        error: String,
        retryable: bool,
        now: DateTime<Utc>,
    ) -> bool {
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.client_msg_id == client_msg_id)
        else {
            return false;
        };
        if retryable {
            entry.attempts = entry.attempts.saturating_add(1);
            let delay = outbox_backoff_delay(entry.attempts);
            let chrono_delay =
                chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(30));
            entry.last_error = Some(error);
            entry.status = DiskOutboxStatus::Queued {
                attempts: entry.attempts,
                next_retry_at: Some(now + chrono_delay),
            };
        } else {
            entry.last_error = Some(error.clone());
            entry.status = DiskOutboxStatus::Failed {
                error,
                retryable: false,
            };
        }
        true
    }

    /// Clears `next_retry_at` for all `Queued` entries so they drain immediately after `HelloAck`
    /// or foreground resume, strictly skipping entries that are already `Sending` or permanently
    /// `Failed`.
    pub fn reset_retry_timers_for_reconnect(&mut self) -> bool {
        let mut any_ready = false;
        for entry in &mut self.entries {
            if let DiskOutboxStatus::Queued {
                ref mut next_retry_at,
                ..
            } = entry.status
            {
                *next_retry_at = None;
                any_ready = true;
            }
        }
        any_ready
    }

    /// Returns the earliest scheduled retry timestamp among head-of-line `Queued` entries whose
    /// chat is idle (ignoring permanently `Failed` entries and any `Queued` entries blocked behind
    /// an earlier `Queued` entry in the same chat).
    #[must_use]
    pub fn next_retry_at(&self) -> Option<DateTime<Utc>> {
        let mut seen_chats: HashSet<Uuid> = self
            .entries
            .iter()
            .filter(|e| matches!(e.status, DiskOutboxStatus::Sending))
            .map(|e| e.chat_id)
            .collect();

        let mut earliest: Option<DateTime<Utc>> = None;
        for entry in &self.entries {
            if seen_chats.contains(&entry.chat_id) {
                continue;
            }
            if let DiskOutboxStatus::Queued { next_retry_at, .. } = entry.status {
                seen_chats.insert(entry.chat_id);
                if let Some(due) = next_retry_at {
                    earliest = Some(earliest.map_or(due, |cur| cur.min(due)));
                }
            }
        }
        earliest
    }

    /// Projects all entries to [`OutboxEntry`] records for `AppState::outbox`.
    #[must_use]
    pub fn to_store_entries(&self) -> Vec<OutboxEntry> {
        self.entries
            .iter()
            .map(DiskOutboxEntry::to_store_entry)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_explicit_returns_three_state_outcome_for_noop_requeued_and_dispatch() {
        let now = Utc::now();
        let mut outbox = DiskOutbox::new("https://example.test", Uuid::new_v4());
        let chat_sending = Uuid::new_v4();
        let chat_queued = Uuid::new_v4();
        let chat_free = Uuid::new_v4();

        // Unknown entry -> Noop.
        assert_eq!(
            outbox.retry_explicit(Uuid::new_v4()),
            OutboxRetryOutcome::Noop
        );

        // Chat 1: head is Sending, second is Failed.
        let m1 = Uuid::new_v4();
        let m2 = Uuid::new_v4();
        outbox.enqueue(DiskOutboxEntry::new_queued(
            m1,
            chat_sending,
            "head-sending".into(),
            None,
            vec![],
        ));
        let mut m2_entry = DiskOutboxEntry::new_queued(
            m2,
            chat_sending,
            "failed-behind-sending".into(),
            None,
            vec![],
        );
        m2_entry.status = DiskOutboxStatus::Failed {
            error: "400".into(),
            retryable: false,
        };
        m2_entry.attempts = 2;
        m2_entry.last_error = Some("400".into());
        outbox.enqueue(m2_entry);

        let dispatched = outbox.take_next_ready(now);
        assert_eq!(dispatched.len(), 1);
        assert_eq!(dispatched[0].client_msg_id, m1);

        // Retrying an already-Sending entry -> Noop.
        assert_eq!(outbox.retry_explicit(m1), OutboxRetryOutcome::Noop);

        // Retrying Failed behind Sending -> RequeuedBehindHead, reset to Queued without error.
        assert_eq!(
            outbox.retry_explicit(m2),
            OutboxRetryOutcome::RequeuedBehindHead
        );
        let m2_after = outbox
            .entries()
            .iter()
            .find(|e| e.client_msg_id == m2)
            .expect("m2 present");
        assert_eq!(
            m2_after.status,
            DiskOutboxStatus::Queued {
                attempts: 0,
                next_retry_at: None,
            }
        );
        assert_eq!(m2_after.attempts, 0);
        assert_eq!(m2_after.last_error, None);

        // Chat 2: earlier Queued (in backoff), second is Failed -> RequeuedBehindHead.
        let q1 = Uuid::new_v4();
        let f2 = Uuid::new_v4();
        let mut q1_entry =
            DiskOutboxEntry::new_queued(q1, chat_queued, "head-backoff".into(), None, vec![]);
        q1_entry.status = DiskOutboxStatus::Queued {
            attempts: 1,
            next_retry_at: Some(now + chrono::Duration::seconds(30)),
        };
        outbox.enqueue(q1_entry);
        let mut f2_entry = DiskOutboxEntry::new_queued(
            f2,
            chat_queued,
            "failed-behind-queued".into(),
            None,
            vec![],
        );
        f2_entry.status = DiskOutboxStatus::Failed {
            error: "400".into(),
            retryable: false,
        };
        outbox.enqueue(f2_entry);

        assert_eq!(
            outbox.retry_explicit(f2),
            OutboxRetryOutcome::RequeuedBehindHead
        );

        // Chat 3: standalone Failed -> DispatchNow.
        let f3 = Uuid::new_v4();
        let mut f3_entry =
            DiskOutboxEntry::new_queued(f3, chat_free, "failed-standalone".into(), None, vec![]);
        f3_entry.status = DiskOutboxStatus::Failed {
            error: "400".into(),
            retryable: false,
        };
        outbox.enqueue(f3_entry);

        match outbox.retry_explicit(f3) {
            OutboxRetryOutcome::DispatchNow(entry) => {
                assert_eq!(entry.client_msg_id, f3);
                assert_eq!(entry.status, DiskOutboxStatus::Sending);
            }
            other => panic!("expected DispatchNow, got {other:?}"),
        }
    }
}
