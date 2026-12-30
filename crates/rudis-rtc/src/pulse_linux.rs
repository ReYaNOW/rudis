//! Linux PipeWire/PulseAudio backend loaded lazily from `libpulse.so.0`.
//!
//! Uses the asynchronous `pa_threaded_mainloop` + `pa_context` + `pa_stream` API so
//! device enumeration returns human-readable descriptions (excluding `.monitor` sources)
//! and capture/playback streams can bind independently to specific PulseAudio sources/sinks
//! without compile-time `libpulse-dev` dependencies or external CLI tools.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use libloading::Library;
use rudis_core::traits::{MediaDevice, MediaEngineError};

use crate::audio::TARGET_SAMPLE_RATE;

/// Stable device ID prefix for PulseAudio/PipeWire capture sources.
pub const PULSE_SOURCE_PREFIX: &str = "pulse:source:";
/// Stable device ID prefix for PulseAudio/PipeWire playback sinks.
pub const PULSE_SINK_PREFIX: &str = "pulse:sink:";
/// PulseAudio sentinel index (`PA_INVALID_INDEX`).
pub const PA_INVALID_INDEX: u32 = u32::MAX;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(1800);
const OP_TIMEOUT: Duration = Duration::from_millis(1800);

/// 10 ms mono S16LE at 48 kHz = 480 samples = 960 bytes.
const RECORD_FRAGSIZE_BYTES: u32 = 960;
/// 20 ms mono S16LE at 48 kHz = 960 samples = 1920 bytes.
const PLAYBACK_TLENGTH_BYTES: u32 = 1920;

const PA_SAMPLE_S16LE: c_int = 3;
const PA_CHANNELS_MAX: usize = 32;

const PA_CONTEXT_READY: c_int = 4;
const PA_CONTEXT_FAILED: c_int = 5;
const PA_CONTEXT_TERMINATED: c_int = 6;
const PA_CONTEXT_NOAUTOSPAWN: c_int = 0x0001;

const PA_STREAM_READY: c_int = 2;
const PA_STREAM_FAILED: c_int = 3;
const PA_STREAM_TERMINATED: c_int = 4;
const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;

const PA_SEEK_RELATIVE: c_int = 0;

/// Errors returned by the Linux PulseAudio/PipeWire backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PulseError {
    /// `libpulse.so.0` is absent or the PulseAudio/PipeWire server is unreachable.
    /// Callers should transparently fall back to `cpal`.
    Unavailable(String),
    /// Requested `pulse:source:`/`pulse:sink:` device ID is invalid or no longer exists.
    DeviceNotFound(String),
    /// PulseAudio daemon responded, but stream creation or another operation failed.
    OperationFailed(String),
}

impl fmt::Display for PulseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "pulseaudio unavailable: {msg}"),
            Self::DeviceNotFound(msg) => write!(f, "audio device not found: {msg}"),
            Self::OperationFailed(msg) => write!(f, "pulseaudio operation failed: {msg}"),
        }
    }
}

impl std::error::Error for PulseError {}

impl From<PulseError> for MediaEngineError {
    fn from(value: PulseError) -> Self {
        match value {
            PulseError::Unavailable(msg) => Self::Unavailable(msg),
            PulseError::DeviceNotFound(msg) => Self::DeviceNotFound(msg),
            PulseError::OperationFailed(msg) => Self::OperationFailed(msg),
        }
    }
}

/// Raw device metadata returned by PulseAudio introspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPulseDevice {
    pub name: String,
    pub description: String,
    pub monitor_of_sink: u32,
}

/// Resolved target for a PulseAudio stream connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedPulseTarget {
    /// System default device (`dev = NULL`).
    Default,
    /// Explicit PulseAudio source or sink name.
    Named(String),
}

/// Resolve an optional audio input device ID into a PulseAudio source target.
///
/// Legacy ALSA/PipeWire aliases (`"default"`, `"pipewire"`, `"pulse"`) map to [`ResolvedPulseTarget::Default`].
/// Any unknown or malformed ID returns [`MediaEngineError::DeviceNotFound`] rather than silently
/// substituting another microphone.
pub fn resolve_input_target(
    device_id: Option<&str>,
) -> Result<ResolvedPulseTarget, MediaEngineError> {
    resolve_target_with_prefix(device_id, PULSE_SOURCE_PREFIX)
}

/// Resolve an optional audio output device ID into a PulseAudio sink target.
///
/// Legacy ALSA/PipeWire aliases (`"default"`, `"pipewire"`, `"pulse"`) map to [`ResolvedPulseTarget::Default`].
/// Any unknown or malformed ID returns [`MediaEngineError::DeviceNotFound`].
pub fn resolve_output_target(
    device_id: Option<&str>,
) -> Result<ResolvedPulseTarget, MediaEngineError> {
    resolve_target_with_prefix(device_id, PULSE_SINK_PREFIX)
}

fn resolve_target_with_prefix(
    device_id: Option<&str>,
    prefix: &str,
) -> Result<ResolvedPulseTarget, MediaEngineError> {
    let Some(raw) = device_id else {
        return Ok(ResolvedPulseTarget::Default);
    };
    if matches!(raw, "default" | "pipewire" | "pulse") {
        return Ok(ResolvedPulseTarget::Default);
    }
    if let Some(pa_name) = raw.strip_prefix(prefix) {
        if pa_name.trim().is_empty() {
            return Err(MediaEngineError::DeviceNotFound(raw.to_string()));
        }
        return Ok(ResolvedPulseTarget::Named(pa_name.to_string()));
    }
    Err(MediaEngineError::DeviceNotFound(raw.to_string()))
}

/// Convert raw PulseAudio source entries into user-facing [`MediaDevice`] entries.
///
/// Excludes monitor sources (`monitor_of_sink != PA_INVALID_INDEX` or `.monitor` suffix)
/// and empty names, preserves virtual sources (e.g. Easy Effects), disambiguates duplicate
/// descriptions, and marks `default_source_name` as `is_default: true`.
#[must_use]
pub fn build_source_devices(
    raw: &[RawPulseDevice],
    default_source_name: Option<&str>,
) -> Vec<MediaDevice> {
    let filtered: Vec<&RawPulseDevice> = raw
        .iter()
        .filter(|d| {
            let name = d.name.trim();
            !name.is_empty() && d.monitor_of_sink == PA_INVALID_INDEX && !name.ends_with(".monitor")
        })
        .collect();
    format_pulse_devices(&filtered, PULSE_SOURCE_PREFIX, default_source_name)
}

/// Convert raw PulseAudio sink entries into user-facing [`MediaDevice`] entries.
///
/// Excludes empty names, preserves virtual sinks (e.g. Easy Effects), disambiguates duplicate
/// descriptions, and marks `default_sink_name` as `is_default: true`.
#[must_use]
pub fn build_sink_devices(
    raw: &[RawPulseDevice],
    default_sink_name: Option<&str>,
) -> Vec<MediaDevice> {
    let filtered: Vec<&RawPulseDevice> = raw.iter().filter(|d| !d.name.trim().is_empty()).collect();
    format_pulse_devices(&filtered, PULSE_SINK_PREFIX, default_sink_name)
}

fn format_pulse_devices(
    items: &[&RawPulseDevice],
    prefix: &str,
    default_name: Option<&str>,
) -> Vec<MediaDevice> {
    let base_labels: Vec<String> = items
        .iter()
        .map(|d| {
            let desc = d.description.trim();
            if desc.is_empty() {
                d.name.trim().to_string()
            } else {
                desc.to_string()
            }
        })
        .collect();

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for label in &base_labels {
        *counts.entry(label.as_str()).or_insert(0) += 1;
    }

    let mut used_names: HashMap<String, usize> = HashMap::new();
    let mut result = Vec::with_capacity(items.len());
    for (dev, base) in items.iter().zip(base_labels.iter()) {
        let pa_name = dev.name.trim();
        let candidate = if counts.get(base.as_str()).copied().unwrap_or(0) > 1 {
            if base == pa_name {
                base.clone()
            } else {
                format!("{base} ({pa_name})")
            }
        } else {
            base.clone()
        };

        let entry_count = used_names.entry(candidate.clone()).or_insert(0);
        *entry_count += 1;
        let display_name = if *entry_count > 1 {
            format!("{candidate} #{}", *entry_count)
        } else {
            candidate
        };

        result.push(MediaDevice {
            id: format!("{prefix}{pa_name}"),
            name: display_name,
            is_default: default_name == Some(pa_name),
        });
    }
    result
}

// ============================================================================
// C ABI definitions matching /usr/include/pulse/*.h
// ============================================================================

#[repr(C)]
struct PaThreadedMainloop([u8; 0]);
#[repr(C)]
struct PaMainloopApi([u8; 0]);
#[repr(C)]
struct PaContext([u8; 0]);
#[repr(C)]
struct PaOperation([u8; 0]);
#[repr(C)]
struct PaStream([u8; 0]);

#[repr(C)]
#[derive(Clone, Copy)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PaChannelMap {
    channels: u8,
    map: [c_int; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PaCVolume {
    channels: u8,
    values: [u32; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

#[repr(C)]
struct PaServerInfo {
    user_name: *const c_char,
    host_name: *const c_char,
    server_version: *const c_char,
    server_name: *const c_char,
    sample_spec: PaSampleSpec,
    default_sink_name: *const c_char,
    default_source_name: *const c_char,
    cookie: u32,
    channel_map: PaChannelMap,
}

#[repr(C)]
struct PaSourceInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
    sample_spec: PaSampleSpec,
    channel_map: PaChannelMap,
    owner_module: u32,
    volume: PaCVolume,
    mute: c_int,
    monitor_of_sink: u32,
    monitor_of_sink_name: *const c_char,
}

#[repr(C)]
struct PaSinkInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
}

type PaContextNotifyCb = Option<unsafe extern "C" fn(*mut PaContext, *mut c_void)>;
type PaServerInfoCb =
    Option<unsafe extern "C" fn(*mut PaContext, *const PaServerInfo, *mut c_void)>;
type PaSourceInfoCb =
    Option<unsafe extern "C" fn(*mut PaContext, *const PaSourceInfo, c_int, *mut c_void)>;
type PaSinkInfoCb =
    Option<unsafe extern "C" fn(*mut PaContext, *const PaSinkInfo, c_int, *mut c_void)>;
type PaStreamNotifyCb = Option<unsafe extern "C" fn(*mut PaStream, *mut c_void)>;
type PaStreamRequestCb = Option<unsafe extern "C" fn(*mut PaStream, usize, *mut c_void)>;
type PaFreeCb = Option<unsafe extern "C" fn(*mut c_void)>;

struct PulseApi {
    _lib: Library,
    threaded_mainloop_new: unsafe extern "C" fn() -> *mut PaThreadedMainloop,
    threaded_mainloop_free: unsafe extern "C" fn(*mut PaThreadedMainloop),
    threaded_mainloop_start: unsafe extern "C" fn(*mut PaThreadedMainloop) -> c_int,
    threaded_mainloop_stop: unsafe extern "C" fn(*mut PaThreadedMainloop),
    threaded_mainloop_lock: unsafe extern "C" fn(*mut PaThreadedMainloop),
    threaded_mainloop_unlock: unsafe extern "C" fn(*mut PaThreadedMainloop),
    threaded_mainloop_get_api: unsafe extern "C" fn(*mut PaThreadedMainloop) -> *mut PaMainloopApi,
    context_new: unsafe extern "C" fn(*mut PaMainloopApi, *const c_char) -> *mut PaContext,
    context_unref: unsafe extern "C" fn(*mut PaContext),
    context_set_state_callback:
        unsafe extern "C" fn(*mut PaContext, PaContextNotifyCb, *mut c_void),
    context_connect:
        unsafe extern "C" fn(*mut PaContext, *const c_char, c_int, *const c_void) -> c_int,
    context_disconnect: unsafe extern "C" fn(*mut PaContext),
    context_get_state: unsafe extern "C" fn(*mut PaContext) -> c_int,
    context_errno: unsafe extern "C" fn(*mut PaContext) -> c_int,
    context_get_server_info:
        unsafe extern "C" fn(*mut PaContext, PaServerInfoCb, *mut c_void) -> *mut PaOperation,
    context_get_source_info_list:
        unsafe extern "C" fn(*mut PaContext, PaSourceInfoCb, *mut c_void) -> *mut PaOperation,
    context_get_sink_info_list:
        unsafe extern "C" fn(*mut PaContext, PaSinkInfoCb, *mut c_void) -> *mut PaOperation,
    operation_unref: unsafe extern "C" fn(*mut PaOperation),
    stream_new: unsafe extern "C" fn(
        *mut PaContext,
        *const c_char,
        *const PaSampleSpec,
        *const PaChannelMap,
    ) -> *mut PaStream,
    stream_unref: unsafe extern "C" fn(*mut PaStream),
    stream_set_state_callback: unsafe extern "C" fn(*mut PaStream, PaStreamNotifyCb, *mut c_void),
    stream_set_read_callback: unsafe extern "C" fn(*mut PaStream, PaStreamRequestCb, *mut c_void),
    stream_set_write_callback: unsafe extern "C" fn(*mut PaStream, PaStreamRequestCb, *mut c_void),
    stream_connect_record:
        unsafe extern "C" fn(*mut PaStream, *const c_char, *const PaBufferAttr, c_int) -> c_int,
    stream_connect_playback: unsafe extern "C" fn(
        *mut PaStream,
        *const c_char,
        *const PaBufferAttr,
        c_int,
        *const PaCVolume,
        *mut PaStream,
    ) -> c_int,
    stream_disconnect: unsafe extern "C" fn(*mut PaStream) -> c_int,
    stream_get_state: unsafe extern "C" fn(*mut PaStream) -> c_int,
    stream_peek: unsafe extern "C" fn(*mut PaStream, *mut *const c_void, *mut usize) -> c_int,
    stream_drop: unsafe extern "C" fn(*mut PaStream) -> c_int,
    stream_write:
        unsafe extern "C" fn(*mut PaStream, *const c_void, usize, PaFreeCb, i64, c_int) -> c_int,
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

// SAFETY: `PulseApi` holds only the loaded `Library` handle and immutable C function pointers.
unsafe impl Send for PulseApi {}
unsafe impl Sync for PulseApi {}

static PULSE_API: OnceLock<Result<PulseApi, String>> = OnceLock::new();

fn load_api() -> Result<&'static PulseApi, PulseError> {
    let cached = PULSE_API.get_or_init(|| {
        // SAFETY: Loading standard system shared library `libpulse.so.0` and resolving documented C ABI symbols.
        unsafe {
            let lib = Library::new("libpulse.so.0")
                .map_err(|err| format!("failed to load libpulse.so.0: {err}"))?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    *lib.get::<$ty>($name)
                        .map_err(|err| format!("missing symbol {:?}: {err}", $name))?
                }};
            }
            Ok(PulseApi {
                threaded_mainloop_new: sym!(
                    b"pa_threaded_mainloop_new\0",
                    unsafe extern "C" fn() -> *mut PaThreadedMainloop
                ),
                threaded_mainloop_free: sym!(
                    b"pa_threaded_mainloop_free\0",
                    unsafe extern "C" fn(*mut PaThreadedMainloop)
                ),
                threaded_mainloop_start: sym!(
                    b"pa_threaded_mainloop_start\0",
                    unsafe extern "C" fn(*mut PaThreadedMainloop) -> c_int
                ),
                threaded_mainloop_stop: sym!(
                    b"pa_threaded_mainloop_stop\0",
                    unsafe extern "C" fn(*mut PaThreadedMainloop)
                ),
                threaded_mainloop_lock: sym!(
                    b"pa_threaded_mainloop_lock\0",
                    unsafe extern "C" fn(*mut PaThreadedMainloop)
                ),
                threaded_mainloop_unlock: sym!(
                    b"pa_threaded_mainloop_unlock\0",
                    unsafe extern "C" fn(*mut PaThreadedMainloop)
                ),
                threaded_mainloop_get_api: sym!(
                    b"pa_threaded_mainloop_get_api\0",
                    unsafe extern "C" fn(*mut PaThreadedMainloop) -> *mut PaMainloopApi
                ),
                context_new: sym!(
                    b"pa_context_new\0",
                    unsafe extern "C" fn(*mut PaMainloopApi, *const c_char) -> *mut PaContext
                ),
                context_unref: sym!(b"pa_context_unref\0", unsafe extern "C" fn(*mut PaContext)),
                context_set_state_callback: sym!(
                    b"pa_context_set_state_callback\0",
                    unsafe extern "C" fn(*mut PaContext, PaContextNotifyCb, *mut c_void)
                ),
                context_connect: sym!(
                    b"pa_context_connect\0",
                    unsafe extern "C" fn(
                        *mut PaContext,
                        *const c_char,
                        c_int,
                        *const c_void,
                    ) -> c_int
                ),
                context_disconnect: sym!(
                    b"pa_context_disconnect\0",
                    unsafe extern "C" fn(*mut PaContext)
                ),
                context_get_state: sym!(
                    b"pa_context_get_state\0",
                    unsafe extern "C" fn(*mut PaContext) -> c_int
                ),
                context_errno: sym!(
                    b"pa_context_errno\0",
                    unsafe extern "C" fn(*mut PaContext) -> c_int
                ),
                context_get_server_info: sym!(
                    b"pa_context_get_server_info\0",
                    unsafe extern "C" fn(
                        *mut PaContext,
                        PaServerInfoCb,
                        *mut c_void,
                    ) -> *mut PaOperation
                ),
                context_get_source_info_list: sym!(
                    b"pa_context_get_source_info_list\0",
                    unsafe extern "C" fn(
                        *mut PaContext,
                        PaSourceInfoCb,
                        *mut c_void,
                    ) -> *mut PaOperation
                ),
                context_get_sink_info_list: sym!(
                    b"pa_context_get_sink_info_list\0",
                    unsafe extern "C" fn(
                        *mut PaContext,
                        PaSinkInfoCb,
                        *mut c_void,
                    ) -> *mut PaOperation
                ),
                operation_unref: sym!(
                    b"pa_operation_unref\0",
                    unsafe extern "C" fn(*mut PaOperation)
                ),
                stream_new: sym!(
                    b"pa_stream_new\0",
                    unsafe extern "C" fn(
                        *mut PaContext,
                        *const c_char,
                        *const PaSampleSpec,
                        *const PaChannelMap,
                    ) -> *mut PaStream
                ),
                stream_unref: sym!(b"pa_stream_unref\0", unsafe extern "C" fn(*mut PaStream)),
                stream_set_state_callback: sym!(
                    b"pa_stream_set_state_callback\0",
                    unsafe extern "C" fn(*mut PaStream, PaStreamNotifyCb, *mut c_void)
                ),
                stream_set_read_callback: sym!(
                    b"pa_stream_set_read_callback\0",
                    unsafe extern "C" fn(*mut PaStream, PaStreamRequestCb, *mut c_void)
                ),
                stream_set_write_callback: sym!(
                    b"pa_stream_set_write_callback\0",
                    unsafe extern "C" fn(*mut PaStream, PaStreamRequestCb, *mut c_void)
                ),
                stream_connect_record: sym!(
                    b"pa_stream_connect_record\0",
                    unsafe extern "C" fn(
                        *mut PaStream,
                        *const c_char,
                        *const PaBufferAttr,
                        c_int,
                    ) -> c_int
                ),
                stream_connect_playback: sym!(
                    b"pa_stream_connect_playback\0",
                    unsafe extern "C" fn(
                        *mut PaStream,
                        *const c_char,
                        *const PaBufferAttr,
                        c_int,
                        *const PaCVolume,
                        *mut PaStream,
                    ) -> c_int
                ),
                stream_disconnect: sym!(
                    b"pa_stream_disconnect\0",
                    unsafe extern "C" fn(*mut PaStream) -> c_int
                ),
                stream_get_state: sym!(
                    b"pa_stream_get_state\0",
                    unsafe extern "C" fn(*mut PaStream) -> c_int
                ),
                stream_peek: sym!(
                    b"pa_stream_peek\0",
                    unsafe extern "C" fn(*mut PaStream, *mut *const c_void, *mut usize) -> c_int
                ),
                stream_drop: sym!(
                    b"pa_stream_drop\0",
                    unsafe extern "C" fn(*mut PaStream) -> c_int
                ),
                stream_write: sym!(
                    b"pa_stream_write\0",
                    unsafe extern "C" fn(
                        *mut PaStream,
                        *const c_void,
                        usize,
                        PaFreeCb,
                        i64,
                        c_int,
                    ) -> c_int
                ),
                strerror: sym!(
                    b"pa_strerror\0",
                    unsafe extern "C" fn(c_int) -> *const c_char
                ),
                _lib: lib,
            })
        }
    });

    match cached {
        Ok(api) => Ok(api),
        Err(msg) => Err(PulseError::Unavailable(msg.clone())),
    }
}

fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated string from libpulse.
    unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

fn pulse_error_text(api: &PulseApi, ctx: *mut PaContext) -> String {
    // SAFETY: `ctx` is a valid `pa_context` owned by the caller.
    unsafe {
        let code = (api.context_errno)(ctx);
        let msg = (api.strerror)(code);
        if msg.is_null() {
            format!("errno {code}")
        } else {
            cstr_to_string(msg)
        }
    }
}

struct StateSignal {
    api: &'static PulseApi,
    state: Mutex<c_int>,
    cond: Condvar,
}

unsafe extern "C" fn context_state_cb(ctx: *mut PaContext, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` points to an `Arc<StateSignal>` kept alive until after mainloop stop.
    let sig = unsafe { &*(userdata as *const StateSignal) };
    // SAFETY: `ctx` is passed by libpulse callback.
    let st = unsafe { (sig.api.context_get_state)(ctx) };
    if let Ok(mut guard) = sig.state.lock() {
        *guard = st;
        sig.cond.notify_all();
    }
}

unsafe extern "C" fn stream_state_cb(stream: *mut PaStream, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` points to an `Arc<StateSignal>` kept alive until after mainloop stop.
    let sig = unsafe { &*(userdata as *const StateSignal) };
    // SAFETY: `stream` is passed by libpulse callback.
    let st = unsafe { (sig.api.stream_get_state)(stream) };
    if let Ok(mut guard) = sig.state.lock() {
        *guard = st;
        sig.cond.notify_all();
    }
}

struct PulseConnection {
    api: &'static PulseApi,
    mainloop: *mut PaThreadedMainloop,
    ctx: *mut PaContext,
    _ctx_signal: Arc<StateSignal>,
    started: bool,
}

// SAFETY: `PulseConnection` serializes all libpulse calls with `pa_threaded_mainloop_lock`
// and owns its mainloop + context exclusively.
unsafe impl Send for PulseConnection {}

impl PulseConnection {
    fn connect() -> Result<Self, PulseError> {
        let api = load_api()?;
        // SAFETY: Creating a fresh `pa_threaded_mainloop` and `pa_context`.
        let mainloop = unsafe { (api.threaded_mainloop_new)() };
        if mainloop.is_null() {
            return Err(PulseError::Unavailable(
                "pa_threaded_mainloop_new returned null".to_string(),
            ));
        }
        // SAFETY: `mainloop` is non-null.
        let ml_api = unsafe { (api.threaded_mainloop_get_api)(mainloop) };
        let app_name = CString::new("rudis")
            .map_err(|err| PulseError::OperationFailed(format!("invalid app name: {err}")))?;
        // SAFETY: `ml_api` and `app_name` are valid.
        let ctx = unsafe { (api.context_new)(ml_api, app_name.as_ptr()) };
        if ctx.is_null() {
            // SAFETY: Cleaning up mainloop on context creation failure.
            unsafe { (api.threaded_mainloop_free)(mainloop) };
            return Err(PulseError::Unavailable(
                "pa_context_new returned null".to_string(),
            ));
        }

        let ctx_signal = Arc::new(StateSignal {
            api,
            state: Mutex::new(0),
            cond: Condvar::new(),
        });

        let mut conn = Self {
            api,
            mainloop,
            ctx,
            _ctx_signal: ctx_signal,
            started: false,
        };

        // SAFETY: Setting callback and starting mainloop before connect.
        unsafe {
            (api.context_set_state_callback)(
                ctx,
                Some(context_state_cb),
                Arc::as_ptr(&conn._ctx_signal) as *mut c_void,
            );
            if (api.threaded_mainloop_start)(mainloop) < 0 {
                return Err(PulseError::Unavailable(
                    "pa_threaded_mainloop_start failed".to_string(),
                ));
            }
            conn.started = true;
            (api.threaded_mainloop_lock)(mainloop);
            let rc = (api.context_connect)(ctx, ptr::null(), PA_CONTEXT_NOAUTOSPAWN, ptr::null());
            (api.threaded_mainloop_unlock)(mainloop);
            if rc < 0 {
                return Err(PulseError::Unavailable(pulse_error_text(api, ctx)));
            }
        }

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let Ok(mut guard) = conn._ctx_signal.state.lock() else {
            return Err(PulseError::Unavailable(
                "context state mutex poisoned".to_string(),
            ));
        };
        while *guard != PA_CONTEXT_READY
            && *guard != PA_CONTEXT_FAILED
            && *guard != PA_CONTEXT_TERMINATED
        {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(PulseError::Unavailable(
                    "timed out connecting to PulseAudio/PipeWire".to_string(),
                ));
            };
            let Ok((next_guard, wait_res)) = conn._ctx_signal.cond.wait_timeout(guard, remaining)
            else {
                return Err(PulseError::Unavailable(
                    "context state condvar wait failed".to_string(),
                ));
            };
            guard = next_guard;
            if wait_res.timed_out()
                && *guard != PA_CONTEXT_READY
                && *guard != PA_CONTEXT_FAILED
                && *guard != PA_CONTEXT_TERMINATED
            {
                return Err(PulseError::Unavailable(
                    "timed out connecting to PulseAudio/PipeWire".to_string(),
                ));
            }
        }

        if *guard != PA_CONTEXT_READY {
            return Err(PulseError::Unavailable(pulse_error_text(api, ctx)));
        }
        drop(guard);
        Ok(conn)
    }

    fn fetch_server_defaults(&self) -> Result<(Option<String>, Option<String>), PulseError> {
        struct ServerResult {
            done: bool,
            default_source: Option<String>,
            default_sink: Option<String>,
        }
        struct ServerState {
            inner: Mutex<ServerResult>,
            cond: Condvar,
        }
        unsafe extern "C" fn cb(
            _ctx: *mut PaContext,
            info: *const PaServerInfo,
            userdata: *mut c_void,
        ) {
            if userdata.is_null() {
                return;
            }
            // SAFETY: `userdata` points to an `Arc<ServerState>` kept alive by caller.
            let state = unsafe { &*(userdata as *const ServerState) };
            if let Ok(mut guard) = state.inner.lock() {
                if !info.is_null() {
                    // SAFETY: `info` is valid for the duration of this callback.
                    let info_ref = unsafe { &*info };
                    let src = cstr_to_string(info_ref.default_source_name);
                    let sink = cstr_to_string(info_ref.default_sink_name);
                    guard.default_source = (!src.trim().is_empty()).then_some(src);
                    guard.default_sink = (!sink.trim().is_empty()).then_some(sink);
                }
                guard.done = true;
                state.cond.notify_all();
            }
        }

        let state = Arc::new(ServerState {
            inner: Mutex::new(ServerResult {
                done: false,
                default_source: None,
                default_sink: None,
            }),
            cond: Condvar::new(),
        });
        let raw_ud = Arc::into_raw(Arc::clone(&state)) as *mut c_void;

        // SAFETY: Holding mainloop lock while initiating async introspection call.
        let op = unsafe {
            (self.api.threaded_mainloop_lock)(self.mainloop);
            let op = (self.api.context_get_server_info)(self.ctx, Some(cb), raw_ud);
            (self.api.threaded_mainloop_unlock)(self.mainloop);
            op
        };
        if op.is_null() {
            // SAFETY: Callback will never run if op is null; reclaim the ref.
            unsafe { drop(Arc::from_raw(raw_ud as *const ServerState)) };
            return Err(PulseError::OperationFailed(
                "pa_context_get_server_info returned null".to_string(),
            ));
        }

        let deadline = Instant::now() + OP_TIMEOUT;
        let result = (|| {
            let Ok(mut guard) = state.inner.lock() else {
                return Err(PulseError::OperationFailed(
                    "server info mutex poisoned".to_string(),
                ));
            };
            while !guard.done {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(PulseError::OperationFailed(
                        "timed out waiting for server info".to_string(),
                    ));
                };
                let Ok((next, wait_res)) = state.cond.wait_timeout(guard, rem) else {
                    return Err(PulseError::OperationFailed(
                        "server info condvar wait failed".to_string(),
                    ));
                };
                guard = next;
                if wait_res.timed_out() && !guard.done {
                    return Err(PulseError::OperationFailed(
                        "timed out waiting for server info".to_string(),
                    ));
                }
            }
            Ok((guard.default_source.clone(), guard.default_sink.clone()))
        })();

        // SAFETY: Unref operation under mainloop lock.
        unsafe {
            (self.api.threaded_mainloop_lock)(self.mainloop);
            (self.api.operation_unref)(op);
            (self.api.threaded_mainloop_unlock)(self.mainloop);
        }
        // Only reclaim `raw_ud` when done; if timed out, disconnect on drop stops mainloop first.
        if result.is_ok() {
            // SAFETY: Callback already completed and will not run again.
            unsafe { drop(Arc::from_raw(raw_ud as *const ServerState)) };
        }
        result
    }

    fn fetch_raw_sources(&self) -> Result<Vec<RawPulseDevice>, PulseError> {
        struct ListResult {
            done: bool,
            items: Vec<RawPulseDevice>,
        }
        struct ListState {
            inner: Mutex<ListResult>,
            cond: Condvar,
        }
        unsafe extern "C" fn cb(
            _ctx: *mut PaContext,
            info: *const PaSourceInfo,
            eol: c_int,
            userdata: *mut c_void,
        ) {
            if userdata.is_null() {
                return;
            }
            // SAFETY: `userdata` points to an `Arc<ListState>` owned by caller.
            let state = unsafe { &*(userdata as *const ListState) };
            if let Ok(mut guard) = state.inner.lock() {
                if eol != 0 {
                    guard.done = true;
                    state.cond.notify_all();
                    return;
                }
                if !info.is_null() {
                    // SAFETY: `info` is valid for this callback invocation.
                    let info_ref = unsafe { &*info };
                    guard.items.push(RawPulseDevice {
                        name: cstr_to_string(info_ref.name),
                        description: cstr_to_string(info_ref.description),
                        monitor_of_sink: info_ref.monitor_of_sink,
                    });
                }
            }
        }

        let state = Arc::new(ListState {
            inner: Mutex::new(ListResult {
                done: false,
                items: Vec::new(),
            }),
            cond: Condvar::new(),
        });
        let raw_ud = Arc::into_raw(Arc::clone(&state)) as *mut c_void;

        // SAFETY: Holding mainloop lock while initiating source list query.
        let op = unsafe {
            (self.api.threaded_mainloop_lock)(self.mainloop);
            let op = (self.api.context_get_source_info_list)(self.ctx, Some(cb), raw_ud);
            (self.api.threaded_mainloop_unlock)(self.mainloop);
            op
        };
        if op.is_null() {
            // SAFETY: Callback will never run if op is null.
            unsafe { drop(Arc::from_raw(raw_ud as *const ListState)) };
            return Err(PulseError::OperationFailed(
                "pa_context_get_source_info_list returned null".to_string(),
            ));
        }

        let deadline = Instant::now() + OP_TIMEOUT;
        let result = (|| {
            let Ok(mut guard) = state.inner.lock() else {
                return Err(PulseError::OperationFailed(
                    "source list mutex poisoned".to_string(),
                ));
            };
            while !guard.done {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(PulseError::OperationFailed(
                        "timed out waiting for source list".to_string(),
                    ));
                };
                let Ok((next, wait_res)) = state.cond.wait_timeout(guard, rem) else {
                    return Err(PulseError::OperationFailed(
                        "source list condvar wait failed".to_string(),
                    ));
                };
                guard = next;
                if wait_res.timed_out() && !guard.done {
                    return Err(PulseError::OperationFailed(
                        "timed out waiting for source list".to_string(),
                    ));
                }
            }
            Ok(std::mem::take(&mut guard.items))
        })();

        // SAFETY: Unref operation under mainloop lock.
        unsafe {
            (self.api.threaded_mainloop_lock)(self.mainloop);
            (self.api.operation_unref)(op);
            (self.api.threaded_mainloop_unlock)(self.mainloop);
        }
        if result.is_ok() {
            // SAFETY: `eol != 0` was observed so callback will not run again.
            unsafe { drop(Arc::from_raw(raw_ud as *const ListState)) };
        }
        result
    }

    fn fetch_raw_sinks(&self) -> Result<Vec<RawPulseDevice>, PulseError> {
        struct ListResult {
            done: bool,
            items: Vec<RawPulseDevice>,
        }
        struct ListState {
            inner: Mutex<ListResult>,
            cond: Condvar,
        }
        unsafe extern "C" fn cb(
            _ctx: *mut PaContext,
            info: *const PaSinkInfo,
            eol: c_int,
            userdata: *mut c_void,
        ) {
            if userdata.is_null() {
                return;
            }
            // SAFETY: `userdata` points to an `Arc<ListState>` owned by caller.
            let state = unsafe { &*(userdata as *const ListState) };
            if let Ok(mut guard) = state.inner.lock() {
                if eol != 0 {
                    guard.done = true;
                    state.cond.notify_all();
                    return;
                }
                if !info.is_null() {
                    // SAFETY: `info` is valid for this callback invocation.
                    let info_ref = unsafe { &*info };
                    guard.items.push(RawPulseDevice {
                        name: cstr_to_string(info_ref.name),
                        description: cstr_to_string(info_ref.description),
                        monitor_of_sink: PA_INVALID_INDEX,
                    });
                }
            }
        }

        let state = Arc::new(ListState {
            inner: Mutex::new(ListResult {
                done: false,
                items: Vec::new(),
            }),
            cond: Condvar::new(),
        });
        let raw_ud = Arc::into_raw(Arc::clone(&state)) as *mut c_void;

        // SAFETY: Holding mainloop lock while initiating sink list query.
        let op = unsafe {
            (self.api.threaded_mainloop_lock)(self.mainloop);
            let op = (self.api.context_get_sink_info_list)(self.ctx, Some(cb), raw_ud);
            (self.api.threaded_mainloop_unlock)(self.mainloop);
            op
        };
        if op.is_null() {
            // SAFETY: Callback will never run if op is null.
            unsafe { drop(Arc::from_raw(raw_ud as *const ListState)) };
            return Err(PulseError::OperationFailed(
                "pa_context_get_sink_info_list returned null".to_string(),
            ));
        }

        let deadline = Instant::now() + OP_TIMEOUT;
        let result = (|| {
            let Ok(mut guard) = state.inner.lock() else {
                return Err(PulseError::OperationFailed(
                    "sink list mutex poisoned".to_string(),
                ));
            };
            while !guard.done {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(PulseError::OperationFailed(
                        "timed out waiting for sink list".to_string(),
                    ));
                };
                let Ok((next, wait_res)) = state.cond.wait_timeout(guard, rem) else {
                    return Err(PulseError::OperationFailed(
                        "sink list condvar wait failed".to_string(),
                    ));
                };
                guard = next;
                if wait_res.timed_out() && !guard.done {
                    return Err(PulseError::OperationFailed(
                        "timed out waiting for sink list".to_string(),
                    ));
                }
            }
            Ok(std::mem::take(&mut guard.items))
        })();

        // SAFETY: Unref operation under mainloop lock.
        unsafe {
            (self.api.threaded_mainloop_lock)(self.mainloop);
            (self.api.operation_unref)(op);
            (self.api.threaded_mainloop_unlock)(self.mainloop);
        }
        if result.is_ok() {
            // SAFETY: `eol != 0` was observed so callback will not run again.
            unsafe { drop(Arc::from_raw(raw_ud as *const ListState)) };
        }
        result
    }
}

impl Drop for PulseConnection {
    fn drop(&mut self) {
        // SAFETY: Disconnecting and unreffing context under lock, then stopping and freeing mainloop
        // before `_ctx_signal` drops so no callback can run after drop.
        unsafe {
            if self.started {
                (self.api.threaded_mainloop_lock)(self.mainloop);
            }
            if !self.ctx.is_null() {
                (self.api.context_set_state_callback)(self.ctx, None, ptr::null_mut());
                (self.api.context_disconnect)(self.ctx);
                (self.api.context_unref)(self.ctx);
                self.ctx = ptr::null_mut();
            }
            if self.started {
                (self.api.threaded_mainloop_unlock)(self.mainloop);
                (self.api.threaded_mainloop_stop)(self.mainloop);
                self.started = false;
            }
            if !self.mainloop.is_null() {
                (self.api.threaded_mainloop_free)(self.mainloop);
                self.mainloop = ptr::null_mut();
            }
        }
    }
}

/// Enumerate PulseAudio/PipeWire input sources (excluding monitors) and immediately close
/// the temporary PulseAudio context and mainloop thread.
pub fn list_inputs() -> Result<Vec<MediaDevice>, PulseError> {
    let conn = PulseConnection::connect()?;
    let (default_source, _) = conn.fetch_server_defaults()?;
    let raw = conn.fetch_raw_sources()?;
    Ok(build_source_devices(&raw, default_source.as_deref()))
}

/// Enumerate PulseAudio/PipeWire output sinks and immediately close the temporary PulseAudio
/// context and mainloop thread.
pub fn list_outputs() -> Result<Vec<MediaDevice>, PulseError> {
    let conn = PulseConnection::connect()?;
    let (_, default_sink) = conn.fetch_server_defaults()?;
    let raw = conn.fetch_raw_sinks()?;
    Ok(build_sink_devices(&raw, default_sink.as_deref()))
}

type RecordSampleCallback = Box<dyn FnMut(&[i16]) + Send + 'static>;

struct RecordCallbackState {
    api: &'static PulseApi,
    on_samples: Mutex<RecordSampleCallback>,
    scratch: Mutex<Vec<i16>>,
}

unsafe extern "C" fn record_read_cb(stream: *mut PaStream, _nbytes: usize, userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` points to `Arc<RecordCallbackState>` kept alive until after mainloop stop.
    let state = unsafe { &*(userdata as *const RecordCallbackState) };
    loop {
        let mut data_ptr: *const c_void = ptr::null();
        let mut nbytes: usize = 0;
        // SAFETY: `stream` is owned and active inside its mainloop callback.
        let rc = unsafe { (state.api.stream_peek)(stream, &mut data_ptr, &mut nbytes) };
        if rc < 0 || nbytes == 0 {
            break;
        }
        if !data_ptr.is_null() {
            let sample_count = nbytes / 2;
            if sample_count > 0
                && let Ok(mut scratch) = state.scratch.lock()
            {
                scratch.clear();
                scratch.reserve(sample_count);
                // SAFETY: `data_ptr` is valid for `nbytes` bytes until `pa_stream_drop`.
                let bytes =
                    unsafe { std::slice::from_raw_parts(data_ptr as *const u8, sample_count * 2) };
                for chunk in bytes.chunks_exact(2) {
                    scratch.push(i16::from_le_bytes([chunk[0], chunk[1]]));
                }
                if let Ok(mut cb) = state.on_samples.lock() {
                    cb(&scratch);
                }
            }
        }
        // SAFETY: `nbytes > 0` (either valid data or hole), so `pa_stream_drop` is required.
        let _ = unsafe { (state.api.stream_drop)(stream) };
    }
}

/// Active 48 kHz mono S16LE PulseAudio recording stream.
pub struct PulseRecordStream {
    conn: Option<PulseConnection>,
    stream: *mut PaStream,
    _stream_signal: Arc<StateSignal>,
    _cb_state: Arc<RecordCallbackState>,
}

// SAFETY: Stream resources are exclusively owned and torn down under mainloop lock on drop.
unsafe impl Send for PulseRecordStream {}

impl PulseRecordStream {
    /// Open and connect a 48 kHz mono S16LE record stream, waiting for `PA_STREAM_READY`.
    pub fn start<F>(device_id: Option<&str>, on_samples: F) -> Result<Self, PulseError>
    where
        F: FnMut(&[i16]) + Send + 'static,
    {
        let target = resolve_input_target(device_id).map_err(|err| match err {
            MediaEngineError::DeviceNotFound(id) => PulseError::DeviceNotFound(id),
            other => PulseError::OperationFailed(other.to_string()),
        })?;
        let conn = PulseConnection::connect()?;
        let dev_cstr = match target {
            ResolvedPulseTarget::Default => None,
            ResolvedPulseTarget::Named(pa_name) => {
                let raw = conn.fetch_raw_sources()?;
                let exists = raw.iter().any(|d| {
                    d.name == pa_name
                        && d.monitor_of_sink == PA_INVALID_INDEX
                        && !d.name.ends_with(".monitor")
                });
                if !exists {
                    return Err(PulseError::DeviceNotFound(format!(
                        "{PULSE_SOURCE_PREFIX}{pa_name}"
                    )));
                }
                Some(CString::new(pa_name).map_err(|err| {
                    PulseError::DeviceNotFound(format!("invalid source name: {err}"))
                })?)
            }
        };

        let api = conn.api;
        let spec = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: TARGET_SAMPLE_RATE,
            channels: 1,
        };
        let stream_name = CString::new("rudis-capture")
            .map_err(|err| PulseError::OperationFailed(format!("invalid stream name: {err}")))?;

        let stream_signal = Arc::new(StateSignal {
            api,
            state: Mutex::new(0),
            cond: Condvar::new(),
        });
        let cb_state = Arc::new(RecordCallbackState {
            api,
            on_samples: Mutex::new(Box::new(on_samples)),
            scratch: Mutex::new(Vec::with_capacity(960)),
        });

        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: RECORD_FRAGSIZE_BYTES,
        };

        // SAFETY: Creating and connecting `pa_stream` under mainloop lock.
        let stream = unsafe {
            (api.threaded_mainloop_lock)(conn.mainloop);
            let s = (api.stream_new)(conn.ctx, stream_name.as_ptr(), &spec, ptr::null());
            if s.is_null() {
                let msg = pulse_error_text(api, conn.ctx);
                (api.threaded_mainloop_unlock)(conn.mainloop);
                return Err(PulseError::OperationFailed(format!(
                    "pa_stream_new failed: {msg}"
                )));
            }
            (api.stream_set_state_callback)(
                s,
                Some(stream_state_cb),
                Arc::as_ptr(&stream_signal) as *mut c_void,
            );
            (api.stream_set_read_callback)(
                s,
                Some(record_read_cb),
                Arc::as_ptr(&cb_state) as *mut c_void,
            );
            let dev_ptr = dev_cstr.as_ref().map_or(ptr::null(), |c| c.as_ptr());
            let rc = (api.stream_connect_record)(s, dev_ptr, &attr, PA_STREAM_ADJUST_LATENCY);
            (api.threaded_mainloop_unlock)(conn.mainloop);
            if rc < 0 {
                let msg = pulse_error_text(api, conn.ctx);
                (api.threaded_mainloop_lock)(conn.mainloop);
                (api.stream_set_read_callback)(s, None, ptr::null_mut());
                (api.stream_set_state_callback)(s, None, ptr::null_mut());
                (api.stream_unref)(s);
                (api.threaded_mainloop_unlock)(conn.mainloop);
                return Err(PulseError::OperationFailed(format!(
                    "pa_stream_connect_record failed: {msg}"
                )));
            }
            s
        };

        let active = Self {
            conn: Some(conn),
            stream,
            _stream_signal: stream_signal,
            _cb_state: cb_state,
        };
        wait_stream_ready(&active._stream_signal, active.conn.as_ref())?;
        Ok(active)
    }
}

impl Drop for PulseRecordStream {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            // SAFETY: Clearing stream callbacks and disconnecting stream under lock before
            // dropping `conn` (which stops mainloop before `_stream_signal`/`_cb_state` drop).
            unsafe {
                (conn.api.threaded_mainloop_lock)(conn.mainloop);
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

type PlaybackWriteCallback = Box<dyn FnMut(&mut [i16]) + Send + 'static>;

struct PlaybackCallbackState {
    api: &'static PulseApi,
    on_write: Mutex<PlaybackWriteCallback>,
    pcm_scratch: Mutex<Vec<i16>>,
    byte_scratch: Mutex<Vec<u8>>,
}

unsafe extern "C" fn playback_write_cb(
    stream: *mut PaStream,
    nbytes: usize,
    userdata: *mut c_void,
) {
    if userdata.is_null() || nbytes < 2 {
        return;
    }
    // SAFETY: `userdata` points to `Arc<PlaybackCallbackState>` kept alive until after mainloop stop.
    let state = unsafe { &*(userdata as *const PlaybackCallbackState) };
    let sample_count = nbytes / 2;
    let (Ok(mut pcm), Ok(mut bytes)) = (state.pcm_scratch.lock(), state.byte_scratch.lock()) else {
        return;
    };
    pcm.resize(sample_count, 0);
    if let Ok(mut cb) = state.on_write.lock() {
        cb(&mut pcm);
    } else {
        pcm.fill(0);
    }
    bytes.clear();
    bytes.reserve(sample_count * 2);
    for &sample in pcm.iter() {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    // SAFETY: `pa_stream_write` with `free_cb = None` copies `bytes` synchronously.
    let _ = unsafe {
        (state.api.stream_write)(
            stream,
            bytes.as_ptr().cast::<c_void>(),
            bytes.len(),
            None,
            0,
            PA_SEEK_RELATIVE,
        )
    };
}

/// Active 48 kHz mono S16LE PulseAudio playback stream.
pub struct PulsePlaybackStream {
    conn: Option<PulseConnection>,
    stream: *mut PaStream,
    _stream_signal: Arc<StateSignal>,
    _cb_state: Arc<PlaybackCallbackState>,
}

// SAFETY: Stream resources are exclusively owned and torn down under mainloop lock on drop.
unsafe impl Send for PulsePlaybackStream {}

impl PulsePlaybackStream {
    /// Open and connect a 48 kHz mono S16LE playback stream, waiting for `PA_STREAM_READY`.
    pub fn start<F>(device_id: Option<&str>, on_write: F) -> Result<Self, PulseError>
    where
        F: FnMut(&mut [i16]) + Send + 'static,
    {
        let target = resolve_output_target(device_id).map_err(|err| match err {
            MediaEngineError::DeviceNotFound(id) => PulseError::DeviceNotFound(id),
            other => PulseError::OperationFailed(other.to_string()),
        })?;
        let conn = PulseConnection::connect()?;
        let dev_cstr = match target {
            ResolvedPulseTarget::Default => None,
            ResolvedPulseTarget::Named(pa_name) => {
                let raw = conn.fetch_raw_sinks()?;
                let exists = raw.iter().any(|d| d.name == pa_name);
                if !exists {
                    return Err(PulseError::DeviceNotFound(format!(
                        "{PULSE_SINK_PREFIX}{pa_name}"
                    )));
                }
                Some(CString::new(pa_name).map_err(|err| {
                    PulseError::DeviceNotFound(format!("invalid sink name: {err}"))
                })?)
            }
        };

        let api = conn.api;
        let spec = PaSampleSpec {
            format: PA_SAMPLE_S16LE,
            rate: TARGET_SAMPLE_RATE,
            channels: 1,
        };
        let stream_name = CString::new("rudis-playback")
            .map_err(|err| PulseError::OperationFailed(format!("invalid stream name: {err}")))?;

        let stream_signal = Arc::new(StateSignal {
            api,
            state: Mutex::new(0),
            cond: Condvar::new(),
        });
        let cb_state = Arc::new(PlaybackCallbackState {
            api,
            on_write: Mutex::new(Box::new(on_write)),
            pcm_scratch: Mutex::new(Vec::with_capacity(960)),
            byte_scratch: Mutex::new(Vec::with_capacity(1920)),
        });

        let attr = PaBufferAttr {
            maxlength: u32::MAX,
            tlength: PLAYBACK_TLENGTH_BYTES,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        };

        // SAFETY: Creating and connecting `pa_stream` under mainloop lock.
        let stream = unsafe {
            (api.threaded_mainloop_lock)(conn.mainloop);
            let s = (api.stream_new)(conn.ctx, stream_name.as_ptr(), &spec, ptr::null());
            if s.is_null() {
                let msg = pulse_error_text(api, conn.ctx);
                (api.threaded_mainloop_unlock)(conn.mainloop);
                return Err(PulseError::OperationFailed(format!(
                    "pa_stream_new failed: {msg}"
                )));
            }
            (api.stream_set_state_callback)(
                s,
                Some(stream_state_cb),
                Arc::as_ptr(&stream_signal) as *mut c_void,
            );
            (api.stream_set_write_callback)(
                s,
                Some(playback_write_cb),
                Arc::as_ptr(&cb_state) as *mut c_void,
            );
            let dev_ptr = dev_cstr.as_ref().map_or(ptr::null(), |c| c.as_ptr());
            let rc = (api.stream_connect_playback)(
                s,
                dev_ptr,
                &attr,
                PA_STREAM_ADJUST_LATENCY,
                ptr::null(),
                ptr::null_mut(),
            );
            (api.threaded_mainloop_unlock)(conn.mainloop);
            if rc < 0 {
                let msg = pulse_error_text(api, conn.ctx);
                (api.threaded_mainloop_lock)(conn.mainloop);
                (api.stream_set_write_callback)(s, None, ptr::null_mut());
                (api.stream_set_state_callback)(s, None, ptr::null_mut());
                (api.stream_unref)(s);
                (api.threaded_mainloop_unlock)(conn.mainloop);
                return Err(PulseError::OperationFailed(format!(
                    "pa_stream_connect_playback failed: {msg}"
                )));
            }
            s
        };

        let active = Self {
            conn: Some(conn),
            stream,
            _stream_signal: stream_signal,
            _cb_state: cb_state,
        };
        wait_stream_ready(&active._stream_signal, active.conn.as_ref())?;
        Ok(active)
    }
}

impl Drop for PulsePlaybackStream {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            // SAFETY: Clearing stream callbacks and disconnecting stream under lock before
            // dropping `conn` (which stops mainloop before `_stream_signal`/`_cb_state` drop).
            unsafe {
                (conn.api.threaded_mainloop_lock)(conn.mainloop);
                if !self.stream.is_null() {
                    (conn.api.stream_set_write_callback)(self.stream, None, ptr::null_mut());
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

fn wait_stream_ready(sig: &StateSignal, conn: Option<&PulseConnection>) -> Result<(), PulseError> {
    let deadline = Instant::now() + OP_TIMEOUT;
    let Ok(mut guard) = sig.state.lock() else {
        return Err(PulseError::OperationFailed(
            "stream state mutex poisoned".to_string(),
        ));
    };
    while *guard != PA_STREAM_READY && *guard != PA_STREAM_FAILED && *guard != PA_STREAM_TERMINATED
    {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err(PulseError::OperationFailed(
                "timed out waiting for PulseAudio stream READY".to_string(),
            ));
        };
        let Ok((next, wait_res)) = sig.cond.wait_timeout(guard, rem) else {
            return Err(PulseError::OperationFailed(
                "stream state condvar wait failed".to_string(),
            ));
        };
        guard = next;
        if wait_res.timed_out()
            && *guard != PA_STREAM_READY
            && *guard != PA_STREAM_FAILED
            && *guard != PA_STREAM_TERMINATED
        {
            return Err(PulseError::OperationFailed(
                "timed out waiting for PulseAudio stream READY".to_string(),
            ));
        }
    }
    if *guard != PA_STREAM_READY {
        let detail = conn
            .map(|c| pulse_error_text(c.api, c.ctx))
            .unwrap_or_else(|| "stream failed".to_string());
        return Err(PulseError::OperationFailed(detail));
    }
    Ok(())
}
