//! `TrackSid`-indexed remote track routing, remote screen-share metadata tracking,
//! and RGBA downscaling for SHM output in `rudis-media-worker`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use livekit::id::TrackSid;
use livekit::prelude::TrackSource;
use uuid::Uuid;

use rudis_rtc::ipc::WorkerEvent;
use rudis_rtc::screen_capture::{i420_to_abgr, scale_rgba_fit};
use rudis_rtc::video::I420Planes;

use super::SharedAudioState;

const REMOTE_SHM_MAX_WIDTH: u32 = 1920;
const REMOTE_SHM_MAX_HEIGHT: u32 = 1080;
const REMOTE_FPS_EMIT_INTERVAL: Duration = Duration::from_secs(2);

#[must_use]
pub(super) fn parse_peer_uuid(identity: &str) -> Option<Uuid> {
    match Uuid::parse_str(identity) {
        Ok(id) => Some(id),
        Err(err) => {
            tracing::warn!("ignoring participant with invalid UUID identity '{identity}': {err}");
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteTrackKind {
    CameraVideo,
    ScreenVideo,
    VoiceAudio,
    ScreenAudio,
}

struct RemoteTrackEntry {
    peer_id: Uuid,
    kind: RemoteTrackKind,
    cancelled: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteTrackEntry {
    fn cancel(self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(handle) = self.task {
            handle.abort();
        }
    }
}

#[derive(Default)]
pub(super) struct RemoteTrackRegistry {
    entries: HashMap<TrackSid, RemoteTrackEntry>,
}

impl RemoteTrackRegistry {
    #[must_use]
    pub(super) fn has_active_kind(&self, peer_id: Uuid, kind: RemoteTrackKind) -> bool {
        self.entries
            .values()
            .any(|e| e.peer_id == peer_id && e.kind == kind)
    }

    #[must_use]
    pub(super) fn classify(
        &self,
        peer_id: Uuid,
        source: TrackSource,
        is_video: bool,
    ) -> Option<RemoteTrackKind> {
        match (is_video, source) {
            (true, TrackSource::Camera) => Some(RemoteTrackKind::CameraVideo),
            (true, TrackSource::Screenshare) => Some(RemoteTrackKind::ScreenVideo),
            (true, TrackSource::Unknown) => (!self
                .has_active_kind(peer_id, RemoteTrackKind::CameraVideo))
            .then_some(RemoteTrackKind::CameraVideo),
            (false, TrackSource::Microphone | TrackSource::Unknown) => {
                Some(RemoteTrackKind::VoiceAudio)
            }
            (false, TrackSource::ScreenshareAudio) => Some(RemoteTrackKind::ScreenAudio),
            _ => None,
        }
    }

    pub(super) fn register(
        &mut self,
        sid: TrackSid,
        peer_id: Uuid,
        kind: RemoteTrackKind,
        cancelled: Arc<AtomicBool>,
        task: Option<tokio::task::JoinHandle<()>>,
    ) {
        if let Some(prev) = self.entries.insert(
            sid,
            RemoteTrackEntry {
                peer_id,
                kind,
                cancelled,
                task,
            },
        ) {
            prev.cancel();
        }
    }

    pub(super) fn remove_track(
        &mut self,
        sid: &TrackSid,
        audio_state: &Arc<Mutex<SharedAudioState>>,
    ) -> Vec<WorkerEvent> {
        let Some(entry) = self.entries.remove(sid) else {
            return Vec::new();
        };
        let (peer_id, kind) = (entry.peer_id, entry.kind);
        entry.cancel();
        let mut events = Vec::new();
        match kind {
            RemoteTrackKind::VoiceAudio => {
                if let Ok(mut st) = audio_state.lock() {
                    st.voice_queues.remove(&(peer_id, sid.clone()));
                }
            }
            RemoteTrackKind::ScreenAudio => {
                if let Ok(mut st) = audio_state.lock() {
                    st.screen_audio_queues.remove(&(peer_id, sid.clone()));
                }
                if !self.has_active_kind(peer_id, RemoteTrackKind::ScreenAudio) {
                    events.push(WorkerEvent::RemoteScreenAudioChanged {
                        user_id: peer_id,
                        active: false,
                    });
                }
            }
            RemoteTrackKind::ScreenVideo
                if !self.has_active_kind(peer_id, RemoteTrackKind::ScreenVideo) =>
            {
                events.push(WorkerEvent::RemoteScreenShareChanged {
                    user_id: peer_id,
                    active: false,
                    width: 0,
                    height: 0,
                    fps: 0,
                });
            }
            RemoteTrackKind::ScreenVideo | RemoteTrackKind::CameraVideo => {}
        }
        events
    }

    pub(super) fn remove_participant(
        &mut self,
        peer_id: Uuid,
        audio_state: &Arc<Mutex<SharedAudioState>>,
    ) -> Vec<WorkerEvent> {
        let sids: Vec<TrackSid> = self
            .entries
            .iter()
            .filter(|(_, e)| e.peer_id == peer_id)
            .map(|(sid, _)| sid.clone())
            .collect();
        let (mut had_screen_video, mut had_screen_audio) = (false, false);
        for sid in sids {
            if let Some(entry) = self.entries.remove(&sid) {
                had_screen_video |= entry.kind == RemoteTrackKind::ScreenVideo;
                had_screen_audio |= entry.kind == RemoteTrackKind::ScreenAudio;
                entry.cancel();
            }
        }
        if let Ok(mut st) = audio_state.lock() {
            st.voice_queues.retain(|(uid, _), _| *uid != peer_id);
            st.screen_audio_queues.retain(|(uid, _), _| *uid != peer_id);
        }
        let mut events = Vec::new();
        if had_screen_video {
            events.push(WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_id,
                active: false,
                width: 0,
                height: 0,
                fps: 0,
            });
        }
        if had_screen_audio {
            events.push(WorkerEvent::RemoteScreenAudioChanged {
                user_id: peer_id,
                active: false,
            });
        }
        events
    }

    pub(super) fn clear_all(&mut self, audio_state: &Arc<Mutex<SharedAudioState>>) {
        for (_, entry) in self.entries.drain() {
            entry.cancel();
        }
        if let Ok(mut st) = audio_state.lock() {
            st.voice_queues.clear();
            st.screen_audio_queues.clear();
        }
    }
}

#[must_use]
pub(super) fn bucket_remote_fps(measured_fps: f64) -> u32 {
    if !measured_fps.is_finite() || measured_fps < 22.5 {
        15
    } else if measured_fps < 45.0 {
        30
    } else {
        60
    }
}

pub(super) struct RemoteScreenMetaTracker {
    last_dims: (u32, u32),
    last_fps: u32,
    window_start: Instant,
    window_frames: u32,
    last_fps_emit: Option<Instant>,
}

impl RemoteScreenMetaTracker {
    pub(super) fn new(nominal_fps: Option<u32>, now: Instant) -> Self {
        Self {
            last_dims: (0, 0),
            last_fps: nominal_fps.unwrap_or(0),
            window_start: now,
            window_frames: 0,
            last_fps_emit: None,
        }
    }

    pub(super) fn on_frame(
        &mut self,
        width: u32,
        height: u32,
        now: Instant,
    ) -> Option<(u32, u32, u32)> {
        self.window_frames = self.window_frames.saturating_add(1);
        let dims_changed = (width, height) != self.last_dims;
        if dims_changed {
            self.last_dims = (width, height);
        }

        let elapsed = now.saturating_duration_since(self.window_start);
        let mut fps_changed = false;
        if elapsed >= REMOTE_FPS_EMIT_INTERVAL {
            let bucket = bucket_remote_fps(f64::from(self.window_frames) / elapsed.as_secs_f64());
            self.window_start = now;
            self.window_frames = 0;
            let throttle_ok = self
                .last_fps_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= REMOTE_FPS_EMIT_INTERVAL);
            if bucket != self.last_fps && throttle_ok {
                self.last_fps = bucket;
                self.last_fps_emit = Some(now);
                fps_changed = true;
            }
        }
        (dims_changed || fps_changed).then_some((width, height, self.last_fps))
    }
}

pub(super) fn prepare_remote_rgba_for_shm(
    planes: &I420Planes<'_>,
    decode_buf: &mut Vec<u8>,
    scaled_buf: &mut Vec<u8>,
) -> Option<(u32, u32, bool)> {
    if !i420_to_abgr(planes, decode_buf) {
        return None;
    }
    if planes.width > REMOTE_SHM_MAX_WIDTH || planes.height > REMOTE_SHM_MAX_HEIGHT {
        let (dw, dh) = scale_rgba_fit(
            decode_buf,
            planes.width,
            planes.height,
            REMOTE_SHM_MAX_WIDTH,
            REMOTE_SHM_MAX_HEIGHT,
            scaled_buf,
        )?;
        Some((dw, dh, true))
    } else {
        Some((planes.width, planes.height, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_core::traits::VoiceMode;
    use std::collections::VecDeque;

    fn sid(s: &str) -> TrackSid {
        TrackSid::try_from(s.to_string()).expect("valid TrackSid")
    }

    #[test]
    fn track_sid_routing_isolates_camera_screen_voice_and_screen_audio() {
        let peer_id = Uuid::new_v4();
        let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
        )));
        let mut reg = RemoteTrackRegistry::default();
        assert_eq!(parse_peer_uuid("not-a-uuid"), None);
        assert_eq!(parse_peer_uuid(&peer_id.to_string()), Some(peer_id));

        assert_eq!(
            reg.classify(peer_id, TrackSource::Unknown, true),
            Some(RemoteTrackKind::CameraVideo)
        );
        let (cam, vox, saud, sv1, sv2) = (
            sid("TR_CAM1"),
            sid("TR_VOX1"),
            sid("TR_SAUD1"),
            sid("TR_SVID1"),
            sid("TR_SVID2"),
        );
        let new_flag = || Arc::new(AtomicBool::new(false));
        reg.register(
            cam.clone(),
            peer_id,
            RemoteTrackKind::CameraVideo,
            new_flag(),
            None,
        );
        assert_eq!(reg.classify(peer_id, TrackSource::Unknown, true), None);
        reg.register(
            vox.clone(),
            peer_id,
            RemoteTrackKind::VoiceAudio,
            new_flag(),
            None,
        );
        reg.register(
            saud.clone(),
            peer_id,
            RemoteTrackKind::ScreenAudio,
            new_flag(),
            None,
        );
        reg.register(
            sv1.clone(),
            peer_id,
            RemoteTrackKind::ScreenVideo,
            new_flag(),
            None,
        );
        reg.register(
            sv2.clone(),
            peer_id,
            RemoteTrackKind::ScreenVideo,
            new_flag(),
            None,
        );
        {
            let mut st = audio_state.lock().unwrap();
            st.voice_queues
                .insert((peer_id, vox.clone()), VecDeque::from(vec![100_i16; 8]));
            st.screen_audio_queues
                .insert((peer_id, saud.clone()), VecDeque::from(vec![200_i16; 8]));
        }

        assert!(reg.remove_track(&cam, &audio_state).is_empty());
        assert!(reg.remove_track(&sv1, &audio_state).is_empty());
        assert_eq!(
            reg.remove_track(&sv2, &audio_state),
            vec![WorkerEvent::RemoteScreenShareChanged {
                user_id: peer_id,
                active: false,
                width: 0,
                height: 0,
                fps: 0,
            }]
        );
        assert!(
            audio_state
                .lock()
                .unwrap()
                .voice_queues
                .contains_key(&(peer_id, vox))
        );
        assert_eq!(
            reg.remove_participant(peer_id, &audio_state),
            vec![WorkerEvent::RemoteScreenAudioChanged {
                user_id: peer_id,
                active: false,
            }]
        );
        assert!(audio_state.lock().unwrap().voice_queues.is_empty());
        assert!(audio_state.lock().unwrap().screen_audio_queues.is_empty());

        let t0 = Instant::now();
        let mut tracker = RemoteScreenMetaTracker::new(Some(60), t0);
        assert_eq!(tracker.on_frame(1280, 720, t0), Some((1280, 720, 60)));
        assert_eq!(
            tracker.on_frame(1280, 720, t0 + Duration::from_secs(1)),
            None
        );
        for i in 0_u32..57 {
            let _ = tracker.on_frame(
                1280,
                720,
                t0 + Duration::from_millis(1_000 + u64::from(i) * 15),
            );
        }
        assert_eq!(
            tracker.on_frame(1280, 720, t0 + Duration::from_secs(2)),
            Some((1280, 720, 30))
        );

        let (src_w, src_h) = (2560_u32, 1440_u32);
        let y = vec![128_u8; (src_w * src_h) as usize];
        let u = vec![128_u8; ((src_w / 2) * (src_h / 2)) as usize];
        let v = vec![128_u8; ((src_w / 2) * (src_h / 2)) as usize];
        let planes = I420Planes {
            width: src_w,
            height: src_h,
            y: &y,
            stride_y: src_w as usize,
            u: &u,
            stride_u: (src_w / 2) as usize,
            v: &v,
            stride_v: (src_w / 2) as usize,
        };
        let (mut dec, mut scaled) = (Vec::new(), Vec::new());
        let (ow, oh, used_scaled) = prepare_remote_rgba_for_shm(&planes, &mut dec, &mut scaled)
            .expect("2560x1440 downscale");
        assert_eq!((ow, oh, used_scaled), (1920, 1080, true));
        assert_eq!(scaled.len(), 1920 * 1080 * 4);
    }

    #[test]
    fn remote_track_registry_sets_cancelled_on_replace_remove_participant_and_clear() {
        let peer_a = Uuid::new_v4();
        let peer_b = Uuid::new_v4();
        let audio_state = Arc::new(Mutex::new(SharedAudioState::new(
            VoiceMode::default(),
            false,
            false,
        )));
        let mut reg = RemoteTrackRegistry::default();

        // 1. Replacement in register() cancels previous entry, leaves new active.
        let c_replaced = Arc::new(AtomicBool::new(false));
        let c_replacement = Arc::new(AtomicBool::new(false));
        reg.register(
            sid("TR_DUP"),
            peer_a,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_replaced),
            None,
        );
        reg.register(
            sid("TR_DUP"),
            peer_a,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_replacement),
            None,
        );
        assert!(c_replaced.load(Ordering::Acquire));
        assert!(!c_replacement.load(Ordering::Acquire));

        // 2. remove_track() cancels the removed entry.
        let _ = reg.remove_track(&sid("TR_DUP"), &audio_state);
        assert!(c_replacement.load(Ordering::Acquire));

        // 3. remove_participant() cancels all entries for that peer, leaves others active.
        let c_peer_a_vid = Arc::new(AtomicBool::new(false));
        let c_peer_a_aud = Arc::new(AtomicBool::new(false));
        let c_peer_b_vid = Arc::new(AtomicBool::new(false));
        reg.register(
            sid("TR_A_VID"),
            peer_a,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_peer_a_vid),
            None,
        );
        reg.register(
            sid("TR_A_AUD"),
            peer_a,
            RemoteTrackKind::ScreenAudio,
            Arc::clone(&c_peer_a_aud),
            None,
        );
        reg.register(
            sid("TR_B_VID"),
            peer_b,
            RemoteTrackKind::ScreenVideo,
            Arc::clone(&c_peer_b_vid),
            None,
        );
        let _ = reg.remove_participant(peer_a, &audio_state);
        assert!(c_peer_a_vid.load(Ordering::Acquire));
        assert!(c_peer_a_aud.load(Ordering::Acquire));
        assert!(!c_peer_b_vid.load(Ordering::Acquire));

        // 4. clear_all() cancels remaining entries.
        reg.clear_all(&audio_state);
        assert!(c_peer_b_vid.load(Ordering::Acquire));
    }
}
