//! Screen-sharing and Push-to-Talk failsafe methods for [`CallFsm`].

use rudis_proto::CallParticipantDto;
use uuid::Uuid;

use crate::store::AppState;
use crate::traits::{
    LocalScreenShareState, MediaEngine, MediaEvent, RemoteScreenState, ScreenAudioMode,
    ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenShareConfig, VoiceMode,
};
use crate::ui_contract::{CallParticipantView, ConnectionQuality, CoreCommand};

use super::{CallFsm, DEFAULT_PEER_VOLUME, clamp_peer_volume, resolve_user_display_name};

impl CallFsm {
    /// Starts a local screen share in the currently active call.
    pub fn start_screen_share(
        &mut self,
        config: ScreenShareConfig,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) {
        if state.active_call.as_ref().is_none_or(|active| {
            active
                .local_screen_share
                .as_ref()
                .is_some_and(|local| local.starting)
        }) {
            return;
        }
        if let Err(err) = media.start_screen_share(config.clone()) {
            state.set_status_banner(Some(format!("Failed to start screen share: {err}")));
            return;
        }
        if let Some(active) = state.active_call.as_mut() {
            active.local_screen_share = Some(LocalScreenShareState {
                config,
                width: 0,
                height: 0,
                fps: 0,
                audio_active: false,
                audio_warning: None,
                starting: true,
            });
        }
        state.bump_revision();
    }

    /// Updates quality or audio mode of the active local screen share on the fly.
    pub fn update_screen_share(
        &mut self,
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
        audio_mode: ScreenAudioMode,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) {
        if state.active_call.as_ref().is_none_or(|active| {
            active
                .local_screen_share
                .as_ref()
                .is_none_or(|local| local.starting)
        }) {
            return;
        }
        if let Err(err) =
            media.update_screen_share(resolution, fps, content_type, audio_mode.clone())
        {
            state.set_status_banner(Some(format!("Failed to update screen share: {err}")));
            return;
        }
        if let Some(active) = state.active_call.as_mut()
            && let Some(local) = active.local_screen_share.as_mut()
        {
            local.config.resolution = resolution;
            local.config.fps = fps;
            local.config.content_type = content_type;
            local.config.audio_mode = audio_mode;
            local.audio_warning = None;
        }
        state.bump_revision();
    }

    /// Stops the active local screen share and clears screen-specific telemetry stats.
    pub fn stop_screen_share(&mut self, media: &dyn MediaEngine, state: &mut AppState) {
        if let Err(err) = media.stop_screen_share() {
            state.set_status_banner(Some(format!("Failed to stop screen share: {err}")));
        }
        if let Some(active) = state.active_call.as_mut() {
            active.local_screen_share = None;
        }
        clear_connection_quality_screen_stats(&mut state.connection_quality);
        state.bump_revision();
    }

    /// Dismisses the non-blocking screen audio warning banner without stopping the share.
    pub fn dismiss_screen_audio_warning(&mut self, state: &mut AppState) {
        if let Some(active) = state.active_call.as_mut()
            && let Some(local) = active.local_screen_share.as_mut()
            && local.audio_warning.take().is_some()
        {
            state.bump_revision();
        }
    }

    /// Sets per-peer screen-share audio playback volume, strictly clamped to `0.0..=2.0`.
    pub fn set_screen_share_volume(
        &mut self,
        user_id: Uuid,
        gain: f32,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) -> f32 {
        let clamped = clamp_peer_volume(gain);
        state.settings.screen_volumes.insert(user_id, clamped);
        if let Some(active) = state.active_call.as_mut() {
            for participant in &mut active.participants {
                if participant.user_id == user_id {
                    participant.screen_local_volume = clamped;
                }
            }
        }
        if let Err(err) = media.set_screen_share_volume(user_id, clamped) {
            state.set_status_banner(Some(format!("Failed to set screen share volume: {err}")));
        }
        state.bump_revision();
        clamped
    }

    /// Immediately releases Push-To-Talk (bypassing the media voice gate hold timer).
    ///
    /// Strictly a no-op when the user is in [`VoiceMode::Vad`].
    pub fn force_ptt_release(&mut self, media: &dyn MediaEngine, state: &mut AppState) {
        if !matches!(state.settings.voice_mode, VoiceMode::PushToTalk { .. }) {
            return;
        }
        let mode = VoiceMode::PushToTalk { active: false };
        state.settings.voice_mode = mode;
        if let Err(err) = media.force_ptt_release() {
            state.set_status_banner(Some(format!("Failed to force-release PTT: {err}")));
        }
        if let Err(err) = media.set_voice_mode(mode) {
            state.set_status_banner(Some(format!("Failed to update PTT state: {err}")));
        }
        self.clear_local_speaking(state);
        state.bump_revision();
    }

    pub(super) fn dispatch_screen_command(
        &mut self,
        command: CoreCommand,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) -> bool {
        match command {
            CoreCommand::StartScreenShare(config) => {
                self.start_screen_share(config, media, state);
                false
            }
            CoreCommand::UpdateScreenShare {
                resolution,
                fps,
                content_type,
                audio_mode,
            } => {
                self.update_screen_share(resolution, fps, content_type, audio_mode, media, state);
                false
            }
            CoreCommand::StopScreenShare => {
                self.stop_screen_share(media, state);
                false
            }
            CoreCommand::DismissScreenAudioWarning => {
                self.dismiss_screen_audio_warning(state);
                false
            }
            CoreCommand::SetScreenShareVolume { user_id, gain } => {
                self.set_screen_share_volume(user_id, gain, media, state);
                true
            }
            CoreCommand::ForcePttRelease => {
                self.force_ptt_release(media, state);
                false
            }
            _ => false,
        }
    }

    pub(super) fn build_participant_views(
        &self,
        dtos: &[CallParticipantDto],
        previous: &[CallParticipantView],
        state: &AppState,
        chat_id: Uuid,
    ) -> Vec<CallParticipantView> {
        dtos.iter()
            .map(|p| {
                let speaking = previous
                    .iter()
                    .find(|prev| prev.user_id == p.user_id)
                    .is_some_and(|prev| prev.speaking);
                let local_volume = state
                    .settings
                    .peer_volumes
                    .get(&p.user_id)
                    .copied()
                    .map_or(DEFAULT_PEER_VOLUME, clamp_peer_volume);
                let screen_local_volume = state
                    .settings
                    .screen_volumes
                    .get(&p.user_id)
                    .copied()
                    .map_or(DEFAULT_PEER_VOLUME, clamp_peer_volume);
                let remote_screen = self.remote_screens.get(&p.user_id);
                let screen_sharing = remote_screen.is_some();
                let screen_width = remote_screen.map_or(0, |r| r.width);
                let screen_height = remote_screen.map_or(0, |r| r.height);
                let screen_fps = remote_screen.map_or(0, |r| r.fps);
                let screen_audio_active = remote_screen.is_some_and(|r| r.audio_active)
                    || self.remote_screen_audio.contains(&p.user_id);
                CallParticipantView {
                    user_id: p.user_id,
                    display_name: resolve_user_display_name(p.user_id, chat_id, state),
                    state: p.state,
                    muted: p.muted,
                    deafened: p.deafened,
                    camera_on: p.camera_on,
                    speaking,
                    local_volume,
                    screen_sharing,
                    screen_width,
                    screen_height,
                    screen_fps,
                    screen_audio_active,
                    screen_local_volume,
                    rtt_ms: None,
                    vad_threshold_db: None,
                    mic_gain: None,
                }
            })
            .collect()
    }

    /// Handles screen-sharing [`MediaEvent`] variants.
    pub(super) fn on_screen_media_event(
        &mut self,
        event: MediaEvent,
        media: &dyn MediaEngine,
        state: &mut AppState,
    ) {
        if state.active_call.is_none() {
            if matches!(
                event,
                MediaEvent::ScreenShareStarted { .. } | MediaEvent::ScreenShareUpdated { .. }
            ) {
                let _ = media.stop_screen_share();
            }
            return;
        }
        match event {
            MediaEvent::ScreenShareStarted {
                width,
                height,
                fps,
                audio_active,
            } => {
                if let Some(active) = state.active_call.as_mut()
                    && let Some(local) = active.local_screen_share.as_mut()
                {
                    local.width = width;
                    local.height = height;
                    local.fps = fps;
                    local.audio_active = audio_active;
                    local.starting = false;
                    state.bump_revision();
                } else {
                    // Fail-closed: never allow an unexpected screen-share broadcast
                    // without a visible local UI indicator and stop button.
                    let _ = media.stop_screen_share();
                }
            }
            MediaEvent::ScreenShareUpdated {
                width,
                height,
                fps,
                audio_active,
            } => {
                if let Some(active) = state.active_call.as_mut()
                    && let Some(local) = active.local_screen_share.as_mut()
                {
                    local.width = width;
                    local.height = height;
                    local.fps = fps;
                    local.audio_active = audio_active;
                    local.starting = false;
                    state.bump_revision();
                } else {
                    let _ = media.stop_screen_share();
                }
            }
            MediaEvent::ScreenShareStopped { reason } => {
                if let Some(active) = state.active_call.as_mut() {
                    active.local_screen_share = None;
                }
                clear_connection_quality_screen_stats(&mut state.connection_quality);
                if let Some(msg) = reason
                    && !msg.is_empty()
                {
                    state.set_status_banner(Some(msg));
                }
                state.bump_revision();
            }
            MediaEvent::ScreenAudioUnavailable { reason } => {
                if let Some(active) = state.active_call.as_mut()
                    && let Some(local) = active.local_screen_share.as_mut()
                {
                    local.audio_active = false;
                    local.audio_warning = Some(reason);
                    state.bump_revision();
                }
            }
            MediaEvent::RemoteScreenShareChanged {
                user_id,
                active,
                width,
                height,
                fps,
            } => {
                if active {
                    let audio_active = self.remote_screen_audio.contains(&user_id);
                    self.remote_screens.insert(
                        user_id,
                        RemoteScreenState {
                            width,
                            height,
                            fps,
                            audio_active,
                        },
                    );
                } else {
                    if self.published_remote_screens.contains(&user_id) {
                        return;
                    }
                    self.remote_screens.remove(&user_id);
                }
                if let Some(active_call) = state.active_call.as_mut() {
                    for participant in &mut active_call.participants {
                        if participant.user_id == user_id {
                            self.apply_remote_screen_to_participant(participant);
                        }
                    }
                }
                state.bump_revision();
            }
            MediaEvent::RemoteScreenAudioChanged { user_id, active } => {
                if active {
                    self.remote_screen_audio.insert(user_id);
                } else {
                    if self.published_remote_screen_audio.contains(&user_id) {
                        return;
                    }
                    self.remote_screen_audio.remove(&user_id);
                }
                if let Some(remote) = self.remote_screens.get_mut(&user_id) {
                    remote.audio_active = active;
                }
                if let Some(active_call) = state.active_call.as_mut() {
                    for participant in &mut active_call.participants {
                        if participant.user_id == user_id {
                            self.apply_remote_screen_to_participant(participant);
                        }
                    }
                }
                state.bump_revision();
            }
            MediaEvent::RemoteTrackPublished {
                user_id,
                source,
                width,
                height,
                fps,
                ..
            } => match source {
                crate::traits::RemoteTrackKind::ScreenShare => {
                    self.published_remote_screens.insert(user_id);
                    let audio_active = self.remote_screen_audio.contains(&user_id);
                    self.remote_screens.insert(
                        user_id,
                        RemoteScreenState {
                            width,
                            height,
                            fps,
                            audio_active,
                        },
                    );
                    if let Some(active_call) = state.active_call.as_mut() {
                        for participant in &mut active_call.participants {
                            if participant.user_id == user_id {
                                self.apply_remote_screen_to_participant(participant);
                            }
                        }
                    }
                    state.bump_revision();
                }
                crate::traits::RemoteTrackKind::ScreenShareAudio => {
                    self.published_remote_screen_audio.insert(user_id);
                    self.remote_screen_audio.insert(user_id);
                    if let Some(remote) = self.remote_screens.get_mut(&user_id) {
                        remote.audio_active = true;
                    }
                    if let Some(active_call) = state.active_call.as_mut() {
                        for participant in &mut active_call.participants {
                            if participant.user_id == user_id {
                                self.apply_remote_screen_to_participant(participant);
                            }
                        }
                    }
                    state.bump_revision();
                }
                crate::traits::RemoteTrackKind::Microphone
                | crate::traits::RemoteTrackKind::Camera => {}
            },
            MediaEvent::RemoteTrackUnpublished {
                user_id, source, ..
            } => match source {
                crate::traits::RemoteTrackKind::ScreenShare => {
                    self.published_remote_screens.remove(&user_id);
                    self.remote_screens.remove(&user_id);
                    if let Some(active_call) = state.active_call.as_mut() {
                        for participant in &mut active_call.participants {
                            if participant.user_id == user_id {
                                self.apply_remote_screen_to_participant(participant);
                            }
                        }
                    }
                    state.bump_revision();
                }
                crate::traits::RemoteTrackKind::ScreenShareAudio => {
                    self.published_remote_screen_audio.remove(&user_id);
                    self.remote_screen_audio.remove(&user_id);
                    if let Some(remote) = self.remote_screens.get_mut(&user_id) {
                        remote.audio_active = false;
                    }
                    if let Some(active_call) = state.active_call.as_mut() {
                        for participant in &mut active_call.participants {
                            if participant.user_id == user_id {
                                self.apply_remote_screen_to_participant(participant);
                            }
                        }
                    }
                    state.bump_revision();
                }
                crate::traits::RemoteTrackKind::Microphone
                | crate::traits::RemoteTrackKind::Camera => {}
            },
            MediaEvent::ParticipantDisconnected { user_id } => {
                self.published_remote_screens.remove(&user_id);
                self.published_remote_screen_audio.remove(&user_id);
                self.remote_screens.remove(&user_id);
                self.remote_screen_audio.remove(&user_id);
                self.vad_by_user.remove(&user_id);
                if let Some(active_call) = state.active_call.as_mut() {
                    for participant in &mut active_call.participants {
                        if participant.user_id == user_id {
                            participant.speaking = false;
                            self.apply_remote_screen_to_participant(participant);
                        }
                    }
                }
                state.bump_revision();
            }
            _ => {}
        }
    }

    /// Resets all local and remote screen-share state (used on disconnect/leave/reset).
    pub(super) fn clear_screen_share_state(&mut self, state: &mut AppState) {
        self.published_remote_screens.clear();
        self.published_remote_screen_audio.clear();
        self.remote_screens.clear();
        self.remote_screen_audio.clear();
        if let Some(active) = state.active_call.as_mut() {
            active.local_screen_share = None;
            for participant in &mut active.participants {
                participant.screen_sharing = false;
                participant.screen_width = 0;
                participant.screen_height = 0;
                participant.screen_fps = 0;
                participant.screen_audio_active = false;
            }
        }
        clear_connection_quality_screen_stats(&mut state.connection_quality);
    }

    pub(super) fn apply_remote_screen_to_participant(&self, participant: &mut CallParticipantView) {
        if let Some(remote) = self.remote_screens.get(&participant.user_id) {
            participant.screen_sharing = true;
            participant.screen_width = remote.width;
            participant.screen_height = remote.height;
            participant.screen_fps = remote.fps;
            participant.screen_audio_active =
                remote.audio_active || self.remote_screen_audio.contains(&participant.user_id);
        } else {
            participant.screen_sharing = false;
            participant.screen_width = 0;
            participant.screen_height = 0;
            participant.screen_fps = 0;
            participant.screen_audio_active =
                self.remote_screen_audio.contains(&participant.user_id);
        }
    }
}

pub(super) fn clear_connection_quality_screen_stats(quality: &mut ConnectionQuality) {
    quality.screen_codec = None;
    quality.screen_hw_encoder = None;
    quality.screen_bitrate_kbps = None;
}
