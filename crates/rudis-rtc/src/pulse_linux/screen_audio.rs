//! Linux PulseAudio/PipeWire screen-share audio capture:
//! - per-application sink-input enumeration (`list_sink_inputs`),
//! - isolated sink-input monitoring (`start_sink_input_monitor`) via
//!   `pa_stream_set_monitor_stream` + `PA_STREAM_DONT_MOVE` + `PA_SUBSCRIPTION_EVENT_SINK_INPUT`
//!   (never falls back to `.monitor` on failure),
//! - explicit system default sink `.monitor` capture (`start_default_sink_monitor`).

use std::ffi::{CString, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use rudis_core::traits::AudioAppSourceInfo;

use crate::audio::TARGET_SAMPLE_RATE;

use super::ffi::{
    PA_SAMPLE_S16LE, PA_STREAM_ADJUST_LATENCY, PA_STREAM_DONT_MOVE, PA_STREAM_FAILED,
    PA_STREAM_READY, PA_STREAM_TERMINATED, PA_SUBSCRIPTION_EVENT_FACILITY_MASK,
    PA_SUBSCRIPTION_EVENT_REMOVE, PA_SUBSCRIPTION_EVENT_SINK_INPUT,
    PA_SUBSCRIPTION_EVENT_TYPE_MASK, PA_SUBSCRIPTION_MASK_SINK_INPUT, PaBufferAttr, PaContext,
    PaProplist, PaSampleSpec, PaSinkInputInfo, PaStream, PulseApi, cstr_to_string,
    pulse_error_text_locked,
};
use super::{
    OP_TIMEOUT, PulseConnection, PulseError, RECORD_FRAGSIZE_BYTES, StateSignal, wait_stream_ready,
};

/// Stable source ID prefix for PulseAudio sink-input application audio streams.
pub const PULSE_SINK_INPUT_PREFIX: &str = "pulse:sink-input:";

/// 10 ms stereo S16LE at 48 kHz = 480 frames * 2 channels * 2 bytes = 1920 bytes.
const STEREO_RECORD_FRAGSIZE_BYTES: u32 = RECORD_FRAGSIZE_BYTES * 2;

const PROP_APP_NAME: &[u8] = b"application.name\0";
const PROP_APP_PID: &[u8] = b"application.process.id\0";
const PROP_APP_BINARY: &[u8] = b"application.process.binary\0";

type MonoSampleCallback = Box<dyn FnMut(&[i16]) + Send + 'static>;
type UnavailableCallback = Box<dyn FnOnce(String) + Send + 'static>;

/// Parse a PulseAudio sink-input index from `"42"` or `"pulse:sink-input:42"`.
#[must_use]
pub fn parse_sink_input_index(stream_id: Option<&str>) -> Option<u32> {
    let raw = stream_id?.trim();
    if raw.is_empty() {
        return None;
    }
    let digits = raw.strip_prefix(PULSE_SINK_INPUT_PREFIX).unwrap_or(raw);
    digits.parse::<u32>().ok()
}

/// Format a human-readable label for a PulseAudio sink-input entry.
#[must_use]
fn format_sink_input_label(
    index: u32,
    app_name: Option<&str>,
    binary_name: Option<&str>,
    stream_name: &str,
) -> String {
    let app = app_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| binary_name.map(str::trim).filter(|s| !s.is_empty()));
    let stream = stream_name.trim();
    match (app, stream.is_empty()) {
        (Some(a), false) if a != stream => format!("{a} — {stream}"),
        (Some(a), _) => a.to_string(),
        (None, false) => stream.to_string(),
        (None, true) => format!("Audio Stream #{index}"),
    }
}

#[derive(Debug, Clone)]
struct RawSinkInput {
    index: u32,
    pid: Option<u32>,
    label: String,
}

fn build_audio_app_sources(raw: &[RawSinkInput], self_pid: u32) -> Vec<AudioAppSourceInfo> {
    raw.iter()
        .filter(|entry| entry.pid != Some(self_pid))
        .map(|entry| AudioAppSourceInfo {
            id: format!("{PULSE_SINK_INPUT_PREFIX}{}", entry.index),
            pid: entry.pid,
            stream_id: Some(entry.index.to_string()),
            label: entry.label.clone(),
        })
        .collect()
}

struct SinkInputListResult {
    done: bool,
    error: Option<String>,
    items: Vec<RawSinkInput>,
}

struct SinkInputListState {
    api: &'static PulseApi,
    inner: Mutex<SinkInputListResult>,
    cond: Condvar,
}

unsafe fn read_proplist_str(
    api: &PulseApi,
    proplist: *const PaProplist,
    key_nul: &'static [u8],
) -> Option<String> {
    let gets = api.screen_audio.proplist_gets?;
    if proplist.is_null() {
        return None;
    }
    // SAFETY: `key_nul` is NUL-terminated and `proplist` is owned by PulseAudio for the callback.
    let val = unsafe { gets(proplist, key_nul.as_ptr().cast()) };
    if val.is_null() {
        return None;
    }
    let text = cstr_to_string(val);
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

unsafe extern "C" fn sink_input_info_cb(
    ctx: *mut PaContext,
    info: *const PaSinkInputInfo,
    eol: c_int,
    userdata: *mut c_void,
) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` points to an `Arc<SinkInputListState>` kept alive by caller.
    let state = unsafe { &*(userdata as *const SinkInputListState) };
    if let Ok(mut guard) = state.inner.lock() {
        if eol < 0 {
            // SAFETY: Executing inside libpulse mainloop callback with valid `ctx`.
            guard.error = Some(unsafe { pulse_error_text_locked(state.api, ctx) });
            guard.done = true;
            state.cond.notify_all();
            return;
        }
        if eol > 0 {
            guard.done = true;
            state.cond.notify_all();
            return;
        }
        if !info.is_null() {
            // SAFETY: `info` is valid for the duration of the callback when `eol == 0`.
            let item = unsafe { &*info };
            let stream_name = cstr_to_string(item.name);
            // SAFETY: `item.proplist` is owned by PulseAudio during callback execution.
            let (app_name, binary_name, pid) = unsafe {
                let app = read_proplist_str(state.api, item.proplist, PROP_APP_NAME);
                let bin = read_proplist_str(state.api, item.proplist, PROP_APP_BINARY);
                let pid_str = read_proplist_str(state.api, item.proplist, PROP_APP_PID);
                let pid = pid_str.and_then(|s| s.trim().parse::<u32>().ok());
                (app, bin, pid)
            };
            let label = format_sink_input_label(
                item.index,
                app_name.as_deref(),
                binary_name.as_deref(),
                &stream_name,
            );
            guard.items.push(RawSinkInput {
                index: item.index,
                pid,
                label,
            });
        }
    }
}

fn ensure_sink_input_exists(raw: &[RawSinkInput], sink_input_index: u32) -> Result<(), PulseError> {
    if raw.iter().any(|entry| entry.index == sink_input_index) {
        Ok(())
    } else {
        Err(PulseError::DeviceNotFound(format!(
            "PulseAudio sink-input {sink_input_index} not found"
        )))
    }
}

fn list_sink_inputs_on(conn: &PulseConnection) -> Result<Vec<RawSinkInput>, PulseError> {
    let list_fn = conn.api.screen_audio.require_list_fn()?;

    let state = Arc::new(SinkInputListState {
        api: conn.api,
        inner: Mutex::new(SinkInputListResult {
            done: false,
            error: None,
            items: Vec::new(),
        }),
        cond: Condvar::new(),
    });

    // SAFETY: Running `pa_context_get_sink_input_info_list` under mainloop lock.
    let op = unsafe {
        (conn.api.threaded_mainloop_lock)(conn.mainloop);
        let op = list_fn(
            conn.ctx,
            Some(sink_input_info_cb),
            Arc::as_ptr(&state) as *mut c_void,
        );
        (conn.api.threaded_mainloop_unlock)(conn.mainloop);
        op
    };
    if op.is_null() {
        return Err(PulseError::OperationFailed(conn.last_error_text()));
    }

    let deadline = Instant::now() + OP_TIMEOUT;
    let wait_res = (|| -> Result<Vec<RawSinkInput>, PulseError> {
        let Ok(mut guard) = state.inner.lock() else {
            return Err(PulseError::OperationFailed(
                "sink-input list mutex poisoned".to_string(),
            ));
        };
        while !guard.done {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(PulseError::OperationFailed(
                    "timed out listing PulseAudio sink inputs".to_string(),
                ));
            };
            let Ok((next, timeout)) = state.cond.wait_timeout(guard, rem) else {
                return Err(PulseError::OperationFailed(
                    "sink-input list condvar wait failed".to_string(),
                ));
            };
            guard = next;
            if timeout.timed_out() && !guard.done {
                return Err(PulseError::OperationFailed(
                    "timed out listing PulseAudio sink inputs".to_string(),
                ));
            }
        }
        if let Some(err) = guard.error.take() {
            return Err(PulseError::OperationFailed(err));
        }
        Ok(std::mem::take(&mut guard.items))
    })();

    // SAFETY: Cancelling and releasing operation under mainloop lock before `state` drops.
    unsafe {
        (conn.api.threaded_mainloop_lock)(conn.mainloop);
        (conn.api.operation_cancel)(op);
        (conn.api.operation_unref)(op);
        (conn.api.threaded_mainloop_unlock)(conn.mainloop);
    }

    wait_res
}

/// Enumerate active PulseAudio/PipeWire application playback streams (`sink-input`s),
/// excluding Rudis's own process to prevent call audio echo.
pub fn list_sink_inputs() -> Result<Vec<AudioAppSourceInfo>, PulseError> {
    let conn = PulseConnection::connect()?;
    let raw = list_sink_inputs_on(&conn)?;
    Ok(build_audio_app_sources(&raw, std::process::id()))
}

struct ScreenAudioReadState {
    api: &'static PulseApi,
    on_samples: Mutex<MonoSampleCallback>,
    mono_scratch: Mutex<Vec<i16>>,
}

struct ScreenAudioWatchState {
    api: &'static PulseApi,
    target_sink_input: Option<u32>,
    ready: AtomicBool,
    on_unavailable: Mutex<Option<UnavailableCallback>>,
    state_signal: Arc<StateSignal>,
}

impl ScreenAudioWatchState {
    fn notify_unavailable(&self, reason: String) {
        let cb = self
            .on_unavailable
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(cb) = cb {
            cb(reason);
        }
    }
}

unsafe extern "C" fn screen_audio_stream_state_cb(stream: *mut PaStream, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` points to `Arc<ScreenAudioWatchState>` kept alive until after mainloop stop.
    let watch = unsafe { &*(userdata as *const ScreenAudioWatchState) };
    // SAFETY: `stream` is passed by libpulse callback.
    let st = unsafe { (watch.api.stream_get_state)(stream) };
    if let Ok(mut guard) = watch.state_signal.state.lock() {
        *guard = st;
        watch.state_signal.cond.notify_all();
    }
    if st == PA_STREAM_READY {
        watch.ready.store(true, Ordering::Release);
    } else if (st == PA_STREAM_FAILED || st == PA_STREAM_TERMINATED)
        && watch.ready.load(Ordering::Acquire)
    {
        watch.notify_unavailable("Поток захвата звука экрана остановлен".to_string());
    }
}

unsafe extern "C" fn screen_audio_subscribe_cb(
    _ctx: *mut PaContext,
    event_type: u32,
    index: u32,
    userdata: *mut c_void,
) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` points to `Arc<ScreenAudioWatchState>` kept alive until after mainloop stop.
    let watch = unsafe { &*(userdata as *const ScreenAudioWatchState) };
    let facility = event_type & PA_SUBSCRIPTION_EVENT_FACILITY_MASK;
    let kind = event_type & PA_SUBSCRIPTION_EVENT_TYPE_MASK;
    if facility == PA_SUBSCRIPTION_EVENT_SINK_INPUT
        && kind == PA_SUBSCRIPTION_EVENT_REMOVE
        && watch.target_sink_input == Some(index)
    {
        watch.notify_unavailable("Приложение завершило воспроизведение звука".to_string());
    }
}

unsafe extern "C" fn stereo_downmix_read_cb(
    stream: *mut PaStream,
    _nbytes: usize,
    userdata: *mut c_void,
) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` points to `Arc<ScreenAudioReadState>` kept alive until after mainloop stop.
    let state = unsafe { &*(userdata as *const ScreenAudioReadState) };
    loop {
        let mut data_ptr: *const c_void = ptr::null();
        let mut nbytes: usize = 0;
        // SAFETY: `stream` is owned and active inside its mainloop callback.
        let rc = unsafe { (state.api.stream_peek)(stream, &mut data_ptr, &mut nbytes) };
        if rc < 0 || nbytes == 0 {
            break;
        }
        if !data_ptr.is_null() {
            // Stereo S16LE: 4 bytes per frame (L i16 LE + R i16 LE) -> downmixed 0.5 * (L + R).
            let frame_count = nbytes / 4;
            if frame_count > 0
                && let Ok(mut scratch) = state.mono_scratch.lock()
            {
                scratch.clear();
                scratch.reserve(frame_count);
                // SAFETY: `data_ptr` is valid for `nbytes` bytes until `pa_stream_drop`.
                let bytes =
                    unsafe { std::slice::from_raw_parts(data_ptr as *const u8, frame_count * 4) };
                for frame in bytes.as_chunks::<4>().0 {
                    let left = i32::from(i16::from_le_bytes([frame[0], frame[1]]));
                    let right = i32::from(i16::from_le_bytes([frame[2], frame[3]]));
                    scratch.push(((left + right) / 2) as i16);
                }
                if let Ok(mut cb) = state.on_samples.lock() {
                    cb(&scratch);
                }
            }
        }
        // SAFETY: `nbytes > 0`, so `pa_stream_drop` is required for both data and holes.
        let _ = unsafe { (state.api.stream_drop)(stream) };
    }
}

/// Active 48 kHz screen-share audio monitor stream (downmixed stereo -> mono `i16`).
pub struct PulseScreenAudioStream {
    conn: Option<PulseConnection>,
    stream: *mut PaStream,
    has_subscription: bool,
    _watch_state: Arc<ScreenAudioWatchState>,
    _read_state: Arc<ScreenAudioReadState>,
}

// SAFETY: Stream resources are exclusively owned and torn down under mainloop lock on drop.
unsafe impl Send for PulseScreenAudioStream {}

impl Drop for PulseScreenAudioStream {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            // SAFETY: Clearing callbacks and disconnecting stream under lock before stopping mainloop.
            unsafe {
                (conn.api.threaded_mainloop_lock)(conn.mainloop);
                if self.has_subscription
                    && let Some(set_sub_cb) = conn.api.screen_audio.context_set_subscribe_callback
                {
                    set_sub_cb(conn.ctx, None, ptr::null_mut());
                }
                if !self.stream.is_null() {
                    (conn.api.stream_set_read_callback)(self.stream, None, ptr::null_mut());
                    (conn.api.stream_set_state_callback)(self.stream, None, ptr::null_mut());
                    let _ = (conn.api.stream_disconnect)(self.stream);
                    (conn.api.stream_unref)(self.stream);
                    self.stream = ptr::null_mut();
                }
                (conn.api.threaded_mainloop_unlock)(conn.mainloop);
            }
            drop(conn);
        }
    }
}

/// Start an isolated record stream capturing ONLY `sink_input_index`.
///
/// Calls `pa_stream_set_monitor_stream(stream, sink_input_index)` strictly before
/// `pa_stream_connect_record` with `PA_STREAM_DONT_MOVE`, and subscribes to
/// `PA_SUBSCRIPTION_EVENT_SINK_INPUT` so removal notifies `on_unavailable`.
///
/// **Privacy invariant:** if isolation fails or optional symbols are absent, this returns
/// `Err(...)` and NEVER falls back to capturing the default sink `.monitor`.
pub fn start_sink_input_monitor<F, G>(
    sink_input_index: u32,
    on_samples: F,
    on_unavailable: G,
) -> Result<PulseScreenAudioStream, PulseError>
where
    F: FnMut(&[i16]) + Send + 'static,
    G: FnOnce(String) + Send + 'static,
{
    let conn = PulseConnection::connect()?;
    let syms = conn.api.screen_audio.require_monitor_syms()?;
    let raw_inputs = list_sink_inputs_on(&conn)?;
    ensure_sink_input_exists(&raw_inputs, sink_input_index)?;
    let api = conn.api;

    let spec = PaSampleSpec {
        format: PA_SAMPLE_S16LE,
        rate: TARGET_SAMPLE_RATE,
        channels: 2,
    };
    let stream_name = CString::new("rudis-screen-app-audio")
        .map_err(|err| PulseError::OperationFailed(format!("invalid stream name: {err}")))?;

    let state_signal = Arc::new(StateSignal {
        api,
        state: Mutex::new(0),
        cond: Condvar::new(),
    });
    let watch_state = Arc::new(ScreenAudioWatchState {
        api,
        target_sink_input: Some(sink_input_index),
        ready: AtomicBool::new(false),
        on_unavailable: Mutex::new(Some(Box::new(on_unavailable))),
        state_signal: Arc::clone(&state_signal),
    });
    let read_state = Arc::new(ScreenAudioReadState {
        api,
        on_samples: Mutex::new(Box::new(on_samples)),
        mono_scratch: Mutex::new(Vec::with_capacity(480)),
    });

    let attr = PaBufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: STEREO_RECORD_FRAGSIZE_BYTES,
    };

    // SAFETY: Subscribing, creating stream, binding monitor sink-input, and connecting under lock.
    let stream = unsafe {
        (api.threaded_mainloop_lock)(conn.mainloop);

        (syms.context_set_subscribe_callback)(
            conn.ctx,
            Some(screen_audio_subscribe_cb),
            Arc::as_ptr(&watch_state) as *mut c_void,
        );
        let sub_op = (syms.context_subscribe)(
            conn.ctx,
            PA_SUBSCRIPTION_MASK_SINK_INPUT,
            None,
            ptr::null_mut(),
        );
        if sub_op.is_null() {
            let msg = pulse_error_text_locked(api, conn.ctx);
            tracing::warn!(
                sink_input_index,
                "pa_context_subscribe(SINK_INPUT) returned NULL: {msg}"
            );
        } else {
            (api.operation_unref)(sub_op);
        }

        let s = (api.stream_new)(conn.ctx, stream_name.as_ptr(), &spec, ptr::null());
        if s.is_null() {
            let msg = pulse_error_text_locked(api, conn.ctx);
            (syms.context_set_subscribe_callback)(conn.ctx, None, ptr::null_mut());
            (api.threaded_mainloop_unlock)(conn.mainloop);
            return Err(PulseError::OperationFailed(format!(
                "pa_stream_new failed: {msg}"
            )));
        }

        (api.stream_set_state_callback)(
            s,
            Some(screen_audio_stream_state_cb),
            Arc::as_ptr(&watch_state) as *mut c_void,
        );
        (api.stream_set_read_callback)(
            s,
            Some(stereo_downmix_read_cb),
            Arc::as_ptr(&read_state) as *mut c_void,
        );

        // CRITICAL: Must be called strictly BEFORE `pa_stream_connect_record` and return 0.
        let monitor_rc = (syms.stream_set_monitor_stream)(s, sink_input_index);
        if monitor_rc != 0 {
            let msg = pulse_error_text_locked(api, conn.ctx);
            (api.stream_set_read_callback)(s, None, ptr::null_mut());
            (api.stream_set_state_callback)(s, None, ptr::null_mut());
            (api.stream_unref)(s);
            (syms.context_set_subscribe_callback)(conn.ctx, None, ptr::null_mut());
            (api.threaded_mainloop_unlock)(conn.mainloop);
            return Err(PulseError::OperationFailed(format!(
                "pa_stream_set_monitor_stream({sink_input_index}) failed: {msg}"
            )));
        }

        let rc = (api.stream_connect_record)(
            s,
            ptr::null(),
            &attr,
            PA_STREAM_ADJUST_LATENCY | PA_STREAM_DONT_MOVE,
        );
        if rc < 0 {
            let msg = pulse_error_text_locked(api, conn.ctx);
            (api.stream_set_read_callback)(s, None, ptr::null_mut());
            (api.stream_set_state_callback)(s, None, ptr::null_mut());
            (api.stream_unref)(s);
            (syms.context_set_subscribe_callback)(conn.ctx, None, ptr::null_mut());
            (api.threaded_mainloop_unlock)(conn.mainloop);
            return Err(PulseError::OperationFailed(format!(
                "pa_stream_connect_record(sink-input {sink_input_index}) failed: {msg}"
            )));
        }

        (api.threaded_mainloop_unlock)(conn.mainloop);
        s
    };

    let active = PulseScreenAudioStream {
        conn: Some(conn),
        stream,
        has_subscription: true,
        _watch_state: watch_state,
        _read_state: read_state,
    };
    wait_stream_ready(&active._watch_state.state_signal, active.conn.as_ref())?;
    Ok(active)
}

/// Start a record stream capturing the default PulseAudio sink's `.monitor` source.
///
/// Only called when the user explicitly selects `ScreenAudioMode::System`; microphone
/// enumeration and `PulseRecordStream::start` remain strictly filtered against `.monitor`.
pub fn start_default_sink_monitor<F>(on_samples: F) -> Result<PulseScreenAudioStream, PulseError>
where
    F: FnMut(&[i16]) + Send + 'static,
{
    let conn = PulseConnection::connect()?;
    let (_, default_sink) = conn.fetch_server_defaults()?;
    let Some(sink_name) = default_sink.filter(|s| !s.trim().is_empty()) else {
        return Err(PulseError::DeviceNotFound(
            "no default PulseAudio sink available for system audio".to_string(),
        ));
    };
    let monitor_source = format!("{sink_name}.monitor");
    let dev_cstr = CString::new(monitor_source).map_err(|err| {
        PulseError::OperationFailed(format!("invalid monitor source name: {err}"))
    })?;

    let api = conn.api;
    let spec = PaSampleSpec {
        format: PA_SAMPLE_S16LE,
        rate: TARGET_SAMPLE_RATE,
        channels: 2,
    };
    let stream_name = CString::new("rudis-screen-system-audio")
        .map_err(|err| PulseError::OperationFailed(format!("invalid stream name: {err}")))?;

    let state_signal = Arc::new(StateSignal {
        api,
        state: Mutex::new(0),
        cond: Condvar::new(),
    });
    let watch_state = Arc::new(ScreenAudioWatchState {
        api,
        target_sink_input: None,
        ready: AtomicBool::new(false),
        on_unavailable: Mutex::new(None),
        state_signal: Arc::clone(&state_signal),
    });
    let read_state = Arc::new(ScreenAudioReadState {
        api,
        on_samples: Mutex::new(Box::new(on_samples)),
        mono_scratch: Mutex::new(Vec::with_capacity(480)),
    });

    let attr = PaBufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: STEREO_RECORD_FRAGSIZE_BYTES,
    };

    // SAFETY: Creating and connecting `.monitor` record stream under mainloop lock.
    let stream = unsafe {
        (api.threaded_mainloop_lock)(conn.mainloop);
        let s = (api.stream_new)(conn.ctx, stream_name.as_ptr(), &spec, ptr::null());
        if s.is_null() {
            let msg = pulse_error_text_locked(api, conn.ctx);
            (api.threaded_mainloop_unlock)(conn.mainloop);
            return Err(PulseError::OperationFailed(format!(
                "pa_stream_new failed: {msg}"
            )));
        }
        (api.stream_set_state_callback)(
            s,
            Some(screen_audio_stream_state_cb),
            Arc::as_ptr(&watch_state) as *mut c_void,
        );
        (api.stream_set_read_callback)(
            s,
            Some(stereo_downmix_read_cb),
            Arc::as_ptr(&read_state) as *mut c_void,
        );
        let rc = (api.stream_connect_record)(s, dev_cstr.as_ptr(), &attr, PA_STREAM_ADJUST_LATENCY);
        if rc < 0 {
            let msg = pulse_error_text_locked(api, conn.ctx);
            (api.stream_set_read_callback)(s, None, ptr::null_mut());
            (api.stream_set_state_callback)(s, None, ptr::null_mut());
            (api.stream_unref)(s);
            (api.threaded_mainloop_unlock)(conn.mainloop);
            return Err(PulseError::OperationFailed(format!(
                "pa_stream_connect_record(default .monitor) failed: {msg}"
            )));
        }
        (api.threaded_mainloop_unlock)(conn.mainloop);
        s
    };

    let active = PulseScreenAudioStream {
        conn: Some(conn),
        stream,
        has_subscription: false,
        _watch_state: watch_state,
        _read_state: read_state,
    };
    wait_stream_ready(&active._watch_state.state_signal, active.conn.as_ref())?;
    Ok(active)
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, offset_of, size_of};

    use super::*;
    use crate::pulse_linux::ffi::{
        OptionalScreenAudioSyms, PaCVolume, PaChannelMap, PaSampleSpec, PaSinkInputInfo,
    };

    #[test]
    fn pulse_linux_pa_sink_input_info_abi_layout() {
        // Verify C ABI layout of `pa_sink_input_info` against `/usr/include/pulse/introspect.h`.
        assert_eq!(size_of::<PaSampleSpec>(), 12);
        assert_eq!(size_of::<PaChannelMap>(), 132);
        assert_eq!(size_of::<PaCVolume>(), 132);

        assert_eq!(offset_of!(PaSinkInputInfo, index), 0);
        assert!(offset_of!(PaSinkInputInfo, name) >= size_of::<u32>());
        assert!(offset_of!(PaSinkInputInfo, owner_module) > offset_of!(PaSinkInputInfo, name));
        assert!(offset_of!(PaSinkInputInfo, client) > offset_of!(PaSinkInputInfo, owner_module));
        assert!(offset_of!(PaSinkInputInfo, sink) > offset_of!(PaSinkInputInfo, client));
        assert!(offset_of!(PaSinkInputInfo, sample_spec) > offset_of!(PaSinkInputInfo, sink));
        assert!(
            offset_of!(PaSinkInputInfo, channel_map) > offset_of!(PaSinkInputInfo, sample_spec)
        );
        assert!(offset_of!(PaSinkInputInfo, volume) > offset_of!(PaSinkInputInfo, channel_map));
        assert!(offset_of!(PaSinkInputInfo, buffer_usec) > offset_of!(PaSinkInputInfo, volume));
        assert!(offset_of!(PaSinkInputInfo, sink_usec) > offset_of!(PaSinkInputInfo, buffer_usec));
        assert!(
            offset_of!(PaSinkInputInfo, resample_method) > offset_of!(PaSinkInputInfo, sink_usec)
        );
        assert!(offset_of!(PaSinkInputInfo, driver) > offset_of!(PaSinkInputInfo, resample_method));
        assert!(offset_of!(PaSinkInputInfo, mute) > offset_of!(PaSinkInputInfo, driver));
        assert!(offset_of!(PaSinkInputInfo, proplist) > offset_of!(PaSinkInputInfo, mute));
        assert!(offset_of!(PaSinkInputInfo, corked) > offset_of!(PaSinkInputInfo, proplist));
        assert!(offset_of!(PaSinkInputInfo, has_volume) > offset_of!(PaSinkInputInfo, corked));
        assert!(
            offset_of!(PaSinkInputInfo, volume_writable) > offset_of!(PaSinkInputInfo, has_volume)
        );
        assert!(offset_of!(PaSinkInputInfo, format) > offset_of!(PaSinkInputInfo, volume_writable));

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(align_of::<PaSinkInputInfo>(), 8);
            assert_eq!(offset_of!(PaSinkInputInfo, name), 8);
            assert_eq!(offset_of!(PaSinkInputInfo, owner_module), 16);
            assert_eq!(offset_of!(PaSinkInputInfo, client), 20);
            assert_eq!(offset_of!(PaSinkInputInfo, sink), 24);
            assert_eq!(offset_of!(PaSinkInputInfo, sample_spec), 28);
            assert_eq!(offset_of!(PaSinkInputInfo, channel_map), 40);
            assert_eq!(offset_of!(PaSinkInputInfo, volume), 172);
            assert_eq!(offset_of!(PaSinkInputInfo, buffer_usec), 304);
            assert_eq!(offset_of!(PaSinkInputInfo, sink_usec), 312);
            assert_eq!(offset_of!(PaSinkInputInfo, resample_method), 320);
            assert_eq!(offset_of!(PaSinkInputInfo, driver), 328);
            assert_eq!(offset_of!(PaSinkInputInfo, mute), 336);
            assert_eq!(offset_of!(PaSinkInputInfo, proplist), 344);
            assert_eq!(offset_of!(PaSinkInputInfo, corked), 352);
            assert_eq!(offset_of!(PaSinkInputInfo, has_volume), 356);
            assert_eq!(offset_of!(PaSinkInputInfo, volume_writable), 360);
            assert_eq!(offset_of!(PaSinkInputInfo, format), 368);
            assert_eq!(size_of::<PaSinkInputInfo>(), 376);
        }
    }

    #[test]
    fn pulse_linux_missing_optional_symbols_do_not_break_voice_calls() {
        // Simulate an older `libpulse.so.0` where none of the 5 optional screen-audio symbols exist.
        let empty = OptionalScreenAudioSyms::default();
        assert!(empty.context_get_sink_input_info_list.is_none());
        assert!(empty.proplist_gets.is_none());
        assert!(empty.stream_set_monitor_stream.is_none());
        assert!(empty.context_subscribe.is_none());
        assert!(empty.context_set_subscribe_callback.is_none());

        // Missing optional symbols must cleanly report Unavailable (never panic or fall back).
        assert!(matches!(
            empty.require_list_fn(),
            Err(PulseError::Unavailable(_))
        ));
        assert!(matches!(
            empty.require_monitor_syms(),
            Err(PulseError::Unavailable(_))
        ));

        // Voice-call microphone filtering and target resolution remain completely intact.
        let raw = vec![
            crate::pulse_linux::RawPulseDevice {
                name: "alsa_input.usb".to_string(),
                description: "USB Mic".to_string(),
                monitor_of_sink: crate::pulse_linux::PA_INVALID_INDEX,
            },
            crate::pulse_linux::RawPulseDevice {
                name: "alsa_output.pci.monitor".to_string(),
                description: "Monitor of Speaker".to_string(),
                monitor_of_sink: 0,
            },
        ];
        let inputs = crate::pulse_linux::build_source_devices(&raw, Some("alsa_input.usb"));
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].id, "pulse:source:alsa_input.usb");
        assert!(inputs[0].is_default);
    }

    #[test]
    fn sink_input_index_parsing_and_self_pid_filtering() {
        assert_eq!(parse_sink_input_index(Some("42")), Some(42));
        assert_eq!(
            parse_sink_input_index(Some("pulse:sink-input:107")),
            Some(107)
        );
        assert_eq!(parse_sink_input_index(Some("  9  ")), Some(9));
        assert_eq!(parse_sink_input_index(None), None);
        assert_eq!(parse_sink_input_index(Some("")), None);
        assert_eq!(parse_sink_input_index(Some("pulse:sink-input:")), None);
        assert_eq!(parse_sink_input_index(Some("not-a-number")), None);

        let sources = build_audio_app_sources(
            &[
                RawSinkInput {
                    index: 10,
                    pid: Some(1234),
                    label: "Rudis".to_string(),
                },
                RawSinkInput {
                    index: 11,
                    pid: Some(5678),
                    label: "Firefox — Music".to_string(),
                },
            ],
            1234,
        );
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, "pulse:sink-input:11");
        assert_eq!(sources[0].pid, Some(5678));
        assert_eq!(sources[0].stream_id.as_deref(), Some("11"));
        assert_eq!(sources[0].label, "Firefox — Music");
    }

    #[test]
    fn ensure_sink_input_exists_rejects_missing_index() {
        let raw = vec![
            RawSinkInput {
                index: 10,
                pid: Some(1234),
                label: "App A".to_string(),
            },
            RawSinkInput {
                index: 42,
                pid: Some(5678),
                label: "App B".to_string(),
            },
        ];

        assert!(ensure_sink_input_exists(&raw, 42).is_ok());
        assert!(matches!(
            ensure_sink_input_exists(&raw, u32::MAX - 1),
            Err(PulseError::DeviceNotFound(_))
        ));
        assert!(matches!(
            ensure_sink_input_exists(&[], 42),
            Err(PulseError::DeviceNotFound(_))
        ));

        // When a live PulseAudio/PipeWire daemon is reachable, start_sink_input_monitor
        // must reject a nonexistent index instead of returning PA_STREAM_READY.
        if list_sink_inputs().is_ok() {
            let res = start_sink_input_monitor(u32::MAX - 1, |_| {}, |_| {});
            assert!(
                matches!(res, Err(PulseError::DeviceNotFound(_))),
                "expected DeviceNotFound for nonexistent sink_input_index"
            );
        }
    }
}
