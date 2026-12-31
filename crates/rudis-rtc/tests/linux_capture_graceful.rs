#![cfg(target_os = "linux")]

use rudis_rtc::pulse_linux::{
    PulseError, list_inputs, list_outputs,
    screen_audio::{
        PULSE_SINK_INPUT_PREFIX, list_sink_inputs, parse_sink_input_index, start_sink_input_monitor,
    },
};

#[cfg(feature = "worker")]
#[test]
fn linux_list_audio_app_sources_graceful_and_valid() {
    let self_pid = std::process::id();
    let sources = rudis_rtc::screen_capture::list_audio_app_sources()
        .expect("list_audio_app_sources must degrade gracefully without PulseAudio");

    for src in &sources {
        assert!(!src.id.is_empty(), "audio app source id must be non-empty");
        assert!(
            !src.label.is_empty(),
            "audio app source label must be non-empty"
        );
        assert_ne!(
            src.pid,
            Some(self_pid),
            "self PID must be excluded from audio app sources"
        );
    }
}

#[test]
fn linux_pulse_screen_audio_graceful_without_daemon_or_valid() {
    let self_pid = std::process::id();
    match list_sink_inputs() {
        Ok(sources) => {
            for src in &sources {
                assert!(
                    src.id.starts_with(PULSE_SINK_INPUT_PREFIX),
                    "unexpected sink-input id: {}",
                    src.id
                );
                assert!(!src.label.is_empty(), "sink-input label must be non-empty");
                assert_ne!(
                    src.pid,
                    Some(self_pid),
                    "self PID must be excluded from PulseAudio sink inputs"
                );
                assert!(
                    parse_sink_input_index(src.stream_id.as_deref()).is_some(),
                    "sink-input stream_id must parse as index: {:?}",
                    src.stream_id
                );
            }
        }
        Err(PulseError::Unavailable(_)) => {}
        Err(other) => {
            panic!("expected Ok(sources) or PulseError::Unavailable, got {other:?}");
        }
    }

    // Passing PA_INVALID_INDEX (`u32::MAX`) must fail cleanly on both PulseAudio/PipeWire
    // and headless systems without a daemon (note: PipeWire-pulse accepts arbitrary unknown
    // indices like `u32::MAX - 1` unless validated by the caller).
    let res = start_sink_input_monitor(u32::MAX, |_| {}, |_| {});
    assert!(
        res.is_err(),
        "PA_INVALID_INDEX sink-input monitor must return Err rather than succeeding"
    );
}

#[test]
fn linux_pulse_device_enumeration_graceful_without_daemon_or_valid() {
    match list_inputs() {
        Ok(devices) => {
            for dev in &devices {
                assert!(!dev.id.is_empty(), "input device id must be non-empty");
                assert!(!dev.name.is_empty(), "input device name must be non-empty");
            }
        }
        Err(PulseError::Unavailable(_)) => {}
        Err(other) => panic!("unexpected list_inputs error: {other:?}"),
    }

    match list_outputs() {
        Ok(devices) => {
            for dev in &devices {
                assert!(!dev.id.is_empty(), "output device id must be non-empty");
                assert!(!dev.name.is_empty(), "output device name must be non-empty");
            }
        }
        Err(PulseError::Unavailable(_)) => {}
        Err(other) => panic!("unexpected list_outputs error: {other:?}"),
    }
}
