//! Deterministic synthetic screen-share video and 440 Hz audio capture backend for
//! headless/CI testing (`rudis:synthetic:screen` and `rudis:synthetic:screen-audio-fail`).

use std::f64::consts::TAU;
use std::time::Duration;

use rudis_core::traits::{
    AudioAppSourceInfo, MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
    ScreenResolution, ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
};

use crate::audio::{FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE};
use crate::ipc::{SYNTHETIC_SCREEN_AUDIO_ID, SYNTHETIC_SCREEN_ID};

use super::{
    CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
    target_bounding_box,
};

/// Synthetic screen source that emits video normally but always fails application audio
/// isolation (verifying no silent fallback to system audio).
pub const SYNTHETIC_SCREEN_AUDIO_FAIL_ID: &str = "rudis:synthetic:screen-audio-fail";

const SYNTHETIC_TONE_HZ: f64 = 440.0;
const SYNTHETIC_TONE_AMPLITUDE: f64 = 12_000.0;

/// Enumerate synthetic screen-share video sources.
#[must_use]
pub fn list_synthetic_video_sources() -> Vec<ScreenSourceInfo> {
    vec![ScreenSourceInfo {
        id: SYNTHETIC_SCREEN_ID.to_string(),
        kind: ScreenSourceKind::Monitor,
        title: "Synthetic Screen".to_string(),
        app_name: None,
        pid: None,
        width: 1280,
        height: 720,
        is_primary: true,
    }]
}

/// Enumerate synthetic application audio sources.
#[must_use]
pub fn list_synthetic_audio_app_sources() -> Vec<AudioAppSourceInfo> {
    vec![AudioAppSourceInfo {
        id: SYNTHETIC_SCREEN_AUDIO_ID.to_string(),
        pid: None,
        stream_id: Some(SYNTHETIC_SCREEN_AUDIO_ID.to_string()),
        label: "Synthetic Screen Audio (440 Hz)".to_string(),
    }]
}

/// Deterministic synthetic implementation of [`ScreenCaptureSession`].
pub struct SyntheticScreenCapture {
    source_id: String,
    resolution: ScreenResolution,
    fps: ScreenFrameRate,
    content_type: ScreenContentType,
    audio_mode: ScreenAudioMode,
    audio_active: bool,
    audio_unavailable_reason: Option<String>,
    frame_index: u64,
    next_timestamp_us: i64,
    audio_sample_index: u64,
    stopped: bool,
}

impl SyntheticScreenCapture {
    /// Open a synthetic screen-capture session for `rudis:synthetic:screen` or
    /// `rudis:synthetic:screen-audio-fail`.
    pub fn open(config: &ScreenShareConfig) -> Result<Self, MediaEngineError> {
        let mut session = Self {
            source_id: config.source_id.clone(),
            resolution: config.resolution,
            fps: config.fps,
            content_type: config.content_type,
            audio_mode: ScreenAudioMode::None,
            audio_active: false,
            audio_unavailable_reason: None,
            frame_index: 0,
            next_timestamp_us: 0,
            audio_sample_index: 0,
            stopped: false,
        };
        let _ = session.apply_audio_mode(config.audio_mode.clone());
        Ok(session)
    }

    fn apply_audio_mode(&mut self, mode: ScreenAudioMode) -> bool {
        self.audio_mode = mode;
        match &self.audio_mode {
            ScreenAudioMode::None => {
                self.audio_active = false;
                self.audio_unavailable_reason = None;
            }
            ScreenAudioMode::Application { .. } | ScreenAudioMode::System => {
                if self.source_id == SYNTHETIC_SCREEN_AUDIO_FAIL_ID {
                    self.audio_active = false;
                    self.audio_unavailable_reason = Some(
                        "Synthetic application audio isolation failed (no system fallback)"
                            .to_string(),
                    );
                } else {
                    self.audio_active = true;
                    self.audio_unavailable_reason = None;
                }
            }
        }
        self.audio_active
    }

    fn target_fps(&self) -> u64 {
        match self.fps {
            ScreenFrameRate::Fps30 => 30,
            ScreenFrameRate::Fps60 => 60,
        }
    }
}

impl ScreenCaptureSession for SyntheticScreenCapture {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn next_video_frame(
        &mut self,
        _timeout: Duration,
    ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
        if self.stopped {
            return Err(ScreenCaptureError::SourceClosed(
                "synthetic screen capture stopped".to_string(),
            ));
        }
        let (width, height) = target_bounding_box(self.resolution);
        let w = width as usize;
        let h = height as usize;
        let mut rgba = vec![0_u8; w.saturating_mul(h).saturating_mul(4)];

        let strip_start = h.saturating_sub(16);
        let marker_w = 24_usize.min(w);
        let marker_x = ((self.frame_index.saturating_mul(8)) as usize) % w.max(1);

        for row in 0..h {
            let in_strip = row >= strip_start;
            let row_offset = row * w;
            for col in 0..w {
                let in_marker = in_strip
                    && if marker_x + marker_w <= w {
                        col >= marker_x && col < marker_x + marker_w
                    } else {
                        col >= marker_x || col < (marker_x + marker_w) - w
                    };
                let (r, g, b) = if in_marker {
                    (240_u8, 240_u8, 240_u8)
                } else {
                    match (col.saturating_mul(4)) / w.max(1) {
                        0 => (220, 30, 30),
                        1 => (30, 220, 30),
                        2 => (30, 30, 220),
                        _ => (220, 220, 30),
                    }
                };
                let p = (row_offset + col) * 4;
                rgba[p] = r;
                rgba[p + 1] = g;
                rgba[p + 2] = b;
                rgba[p + 3] = 255;
            }
        }

        let fps = self.target_fps().max(1);
        let timestamp_us = self.next_timestamp_us;
        let step_us = i64::try_from(1_000_000 / fps).unwrap_or(i64::MAX);
        self.next_timestamp_us = self.next_timestamp_us.saturating_add(step_us);
        self.frame_index = self.frame_index.saturating_add(1);

        Ok(Some(CapturedVideoFrame {
            width,
            height,
            rgba,
            timestamp_us,
        }))
    }

    fn next_audio_packet(
        &mut self,
        _timeout: Duration,
    ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
        if self.stopped {
            return Err(ScreenCaptureError::SourceClosed(
                "synthetic screen capture stopped".to_string(),
            ));
        }
        if matches!(self.audio_mode, ScreenAudioMode::None) {
            return Ok(None);
        }
        if !self.audio_active {
            let reason = self
                .audio_unavailable_reason
                .clone()
                .unwrap_or_else(|| "Synthetic screen audio unavailable".to_string());
            return Err(ScreenCaptureError::AudioUnavailable(reason));
        }

        let mut samples = Vec::with_capacity(FRAME_SAMPLES_10MS);
        let sample_rate = f64::from(TARGET_SAMPLE_RATE);
        for i in 0..FRAME_SAMPLES_10MS {
            let t = (self.audio_sample_index.saturating_add(i as u64) as f64) / sample_rate;
            let val = (TAU * SYNTHETIC_TONE_HZ * t).sin() * SYNTHETIC_TONE_AMPLITUDE;
            samples.push(val.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16);
        }
        self.audio_sample_index = self
            .audio_sample_index
            .saturating_add(FRAME_SAMPLES_10MS as u64);

        Ok(Some(ScreenAudioPacket {
            samples,
            sample_rate: TARGET_SAMPLE_RATE,
        }))
    }

    fn is_audio_active(&self) -> bool {
        self.audio_active
    }

    fn take_audio_unavailable_reason(&mut self) -> Option<String> {
        self.audio_unavailable_reason.take()
    }

    fn update_video_params(
        &mut self,
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
    ) -> Result<(), MediaEngineError> {
        self.resolution = resolution;
        self.fps = fps;
        self.content_type = content_type;
        Ok(())
    }

    fn update_audio_mode(&mut self, audio_mode: ScreenAudioMode) -> Result<bool, MediaEngineError> {
        Ok(self.apply_audio_mode(audio_mode))
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.audio_active = false;
    }
}
