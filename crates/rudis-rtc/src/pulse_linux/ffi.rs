//! C ABI definitions and lazy dynamic loader for `libpulse.so.0`.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use libloading::Library;

use super::PulseError;

pub(super) const PA_SAMPLE_S16LE: c_int = 3;
pub(super) const PA_CHANNELS_MAX: usize = 32;

pub(super) const PA_CONTEXT_READY: c_int = 4;
pub(super) const PA_CONTEXT_FAILED: c_int = 5;
pub(super) const PA_CONTEXT_TERMINATED: c_int = 6;
pub(super) const PA_CONTEXT_NOAUTOSPAWN: c_int = 0x0001;

pub(super) const PA_STREAM_READY: c_int = 2;
pub(super) const PA_STREAM_FAILED: c_int = 3;
pub(super) const PA_STREAM_TERMINATED: c_int = 4;
pub(super) const PA_STREAM_DONT_MOVE: c_int = 0x0200;
pub(super) const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;

pub(super) const PA_SUBSCRIPTION_MASK_SINK_INPUT: u32 = 0x0004;
pub(super) const PA_SUBSCRIPTION_EVENT_SINK_INPUT: u32 = 0x0002;
pub(super) const PA_SUBSCRIPTION_EVENT_FACILITY_MASK: u32 = 0x000F;
pub(super) const PA_SUBSCRIPTION_EVENT_REMOVE: u32 = 0x0020;
pub(super) const PA_SUBSCRIPTION_EVENT_TYPE_MASK: u32 = 0x0030;

pub(super) const PA_SEEK_RELATIVE: c_int = 0;

#[repr(C)]
pub(super) struct PaThreadedMainloop([u8; 0]);
#[repr(C)]
pub(super) struct PaMainloopApi([u8; 0]);
#[repr(C)]
pub(super) struct PaContext([u8; 0]);
#[repr(C)]
pub(super) struct PaOperation([u8; 0]);
#[repr(C)]
pub(super) struct PaStream([u8; 0]);
#[repr(C)]
pub(super) struct PaProplist([u8; 0]);

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PaSampleSpec {
    pub format: c_int,
    pub rate: u32,
    pub channels: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PaChannelMap {
    pub channels: u8,
    pub map: [c_int; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PaCVolume {
    pub channels: u8,
    pub values: [u32; PA_CHANNELS_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PaBufferAttr {
    pub maxlength: u32,
    pub tlength: u32,
    pub prebuf: u32,
    pub minreq: u32,
    pub fragsize: u32,
}

#[repr(C)]
pub(super) struct PaServerInfo {
    pub user_name: *const c_char,
    pub host_name: *const c_char,
    pub server_version: *const c_char,
    pub server_name: *const c_char,
    pub sample_spec: PaSampleSpec,
    pub default_sink_name: *const c_char,
    pub default_source_name: *const c_char,
    pub cookie: u32,
    pub channel_map: PaChannelMap,
}

#[repr(C)]
pub(super) struct PaSourceInfo {
    pub name: *const c_char,
    pub index: u32,
    pub description: *const c_char,
    pub sample_spec: PaSampleSpec,
    pub channel_map: PaChannelMap,
    pub owner_module: u32,
    pub volume: PaCVolume,
    pub mute: c_int,
    pub monitor_of_sink: u32,
    pub monitor_of_sink_name: *const c_char,
}

#[repr(C)]
pub(super) struct PaSinkInfo {
    pub name: *const c_char,
    pub index: u32,
    pub description: *const c_char,
}

/// C ABI layout of `pa_sink_input_info` from `/usr/include/pulse/introspect.h`.
#[repr(C)]
pub(super) struct PaSinkInputInfo {
    pub index: u32,
    pub name: *const c_char,
    pub owner_module: u32,
    pub client: u32,
    pub sink: u32,
    pub sample_spec: PaSampleSpec,
    pub channel_map: PaChannelMap,
    pub volume: PaCVolume,
    pub buffer_usec: u64,
    pub sink_usec: u64,
    pub resample_method: *const c_char,
    pub driver: *const c_char,
    pub mute: c_int,
    pub proplist: *const PaProplist,
    pub corked: c_int,
    pub has_volume: c_int,
    pub volume_writable: c_int,
    pub format: *const c_void,
}

pub(super) type PaContextNotifyCb = Option<unsafe extern "C" fn(*mut PaContext, *mut c_void)>;
pub(super) type PaContextSuccessCb =
    Option<unsafe extern "C" fn(*mut PaContext, c_int, *mut c_void)>;
pub(super) type PaContextSubscribeCb =
    Option<unsafe extern "C" fn(*mut PaContext, u32, u32, *mut c_void)>;
pub(super) type PaServerInfoCb =
    Option<unsafe extern "C" fn(*mut PaContext, *const PaServerInfo, *mut c_void)>;
pub(super) type PaSourceInfoCb =
    Option<unsafe extern "C" fn(*mut PaContext, *const PaSourceInfo, c_int, *mut c_void)>;
pub(super) type PaSinkInfoCb =
    Option<unsafe extern "C" fn(*mut PaContext, *const PaSinkInfo, c_int, *mut c_void)>;
pub(super) type PaSinkInputInfoCb =
    Option<unsafe extern "C" fn(*mut PaContext, *const PaSinkInputInfo, c_int, *mut c_void)>;
pub(super) type PaStreamNotifyCb = Option<unsafe extern "C" fn(*mut PaStream, *mut c_void)>;
pub(super) type PaStreamRequestCb = Option<unsafe extern "C" fn(*mut PaStream, usize, *mut c_void)>;
pub(super) type PaFreeCb = Option<unsafe extern "C" fn(*mut c_void)>;

pub(super) type FnContextGetSinkInputInfoList =
    unsafe extern "C" fn(*mut PaContext, PaSinkInputInfoCb, *mut c_void) -> *mut PaOperation;
pub(super) type FnProplistGets =
    unsafe extern "C" fn(*const PaProplist, *const c_char) -> *const c_char;
pub(super) type FnStreamSetMonitorStream = unsafe extern "C" fn(*mut PaStream, u32) -> c_int;
pub(super) type FnContextSubscribe =
    unsafe extern "C" fn(*mut PaContext, u32, PaContextSuccessCb, *mut c_void) -> *mut PaOperation;
pub(super) type FnContextSetSubscribeCallback =
    unsafe extern "C" fn(*mut PaContext, PaContextSubscribeCb, *mut c_void);

/// Resolved optional `libpulse.so.0` symbols used solely for per-application screen-share audio.
///
/// Missing symbols leave all fields `None` so voice calls keep working on older `libpulse` builds.
#[derive(Clone, Copy, Default)]
pub(super) struct OptionalScreenAudioSyms {
    pub context_get_sink_input_info_list: Option<FnContextGetSinkInputInfoList>,
    pub proplist_gets: Option<FnProplistGets>,
    pub stream_set_monitor_stream: Option<FnStreamSetMonitorStream>,
    pub context_subscribe: Option<FnContextSubscribe>,
    pub context_set_subscribe_callback: Option<FnContextSetSubscribeCallback>,
}

/// Non-optional view of the 3 symbols required to isolate a single PulseAudio sink-input.
#[derive(Clone, Copy)]
pub(super) struct SinkInputMonitorSyms {
    pub stream_set_monitor_stream: FnStreamSetMonitorStream,
    pub context_subscribe: FnContextSubscribe,
    pub context_set_subscribe_callback: FnContextSetSubscribeCallback,
}

impl OptionalScreenAudioSyms {
    pub(super) fn require_list_fn(&self) -> Result<FnContextGetSinkInputInfoList, PulseError> {
        self.context_get_sink_input_info_list.ok_or_else(|| {
            PulseError::Unavailable(
                "libpulse.so.0 is missing pa_context_get_sink_input_info_list".to_string(),
            )
        })
    }

    pub(super) fn require_monitor_syms(&self) -> Result<SinkInputMonitorSyms, PulseError> {
        match (
            self.stream_set_monitor_stream,
            self.context_subscribe,
            self.context_set_subscribe_callback,
        ) {
            (
                Some(stream_set_monitor_stream),
                Some(context_subscribe),
                Some(context_set_subscribe_callback),
            ) => Ok(SinkInputMonitorSyms {
                stream_set_monitor_stream,
                context_subscribe,
                context_set_subscribe_callback,
            }),
            _ => Err(PulseError::Unavailable(
                "libpulse.so.0 is missing sink-input isolation symbols".to_string(),
            )),
        }
    }
}

pub(super) struct PulseApi {
    _lib: Library,
    pub threaded_mainloop_new: unsafe extern "C" fn() -> *mut PaThreadedMainloop,
    pub threaded_mainloop_free: unsafe extern "C" fn(*mut PaThreadedMainloop),
    pub threaded_mainloop_start: unsafe extern "C" fn(*mut PaThreadedMainloop) -> c_int,
    pub threaded_mainloop_stop: unsafe extern "C" fn(*mut PaThreadedMainloop),
    pub threaded_mainloop_lock: unsafe extern "C" fn(*mut PaThreadedMainloop),
    pub threaded_mainloop_unlock: unsafe extern "C" fn(*mut PaThreadedMainloop),
    pub threaded_mainloop_get_api:
        unsafe extern "C" fn(*mut PaThreadedMainloop) -> *mut PaMainloopApi,
    pub context_new: unsafe extern "C" fn(*mut PaMainloopApi, *const c_char) -> *mut PaContext,
    pub context_unref: unsafe extern "C" fn(*mut PaContext),
    pub context_set_state_callback:
        unsafe extern "C" fn(*mut PaContext, PaContextNotifyCb, *mut c_void),
    pub context_connect:
        unsafe extern "C" fn(*mut PaContext, *const c_char, c_int, *const c_void) -> c_int,
    pub context_disconnect: unsafe extern "C" fn(*mut PaContext),
    pub context_get_state: unsafe extern "C" fn(*mut PaContext) -> c_int,
    pub context_errno: unsafe extern "C" fn(*mut PaContext) -> c_int,
    pub context_get_server_info:
        unsafe extern "C" fn(*mut PaContext, PaServerInfoCb, *mut c_void) -> *mut PaOperation,
    pub context_get_source_info_list:
        unsafe extern "C" fn(*mut PaContext, PaSourceInfoCb, *mut c_void) -> *mut PaOperation,
    pub context_get_sink_info_list:
        unsafe extern "C" fn(*mut PaContext, PaSinkInfoCb, *mut c_void) -> *mut PaOperation,
    pub operation_cancel: unsafe extern "C" fn(*mut PaOperation),
    pub operation_unref: unsafe extern "C" fn(*mut PaOperation),
    pub stream_new: unsafe extern "C" fn(
        *mut PaContext,
        *const c_char,
        *const PaSampleSpec,
        *const PaChannelMap,
    ) -> *mut PaStream,
    pub stream_unref: unsafe extern "C" fn(*mut PaStream),
    pub stream_set_state_callback:
        unsafe extern "C" fn(*mut PaStream, PaStreamNotifyCb, *mut c_void),
    pub stream_set_read_callback:
        unsafe extern "C" fn(*mut PaStream, PaStreamRequestCb, *mut c_void),
    pub stream_set_write_callback:
        unsafe extern "C" fn(*mut PaStream, PaStreamRequestCb, *mut c_void),
    pub stream_connect_record:
        unsafe extern "C" fn(*mut PaStream, *const c_char, *const PaBufferAttr, c_int) -> c_int,
    pub stream_connect_playback: unsafe extern "C" fn(
        *mut PaStream,
        *const c_char,
        *const PaBufferAttr,
        c_int,
        *const PaCVolume,
        *mut PaStream,
    ) -> c_int,
    pub stream_disconnect: unsafe extern "C" fn(*mut PaStream) -> c_int,
    pub stream_get_state: unsafe extern "C" fn(*mut PaStream) -> c_int,
    pub stream_peek: unsafe extern "C" fn(*mut PaStream, *mut *const c_void, *mut usize) -> c_int,
    pub stream_drop: unsafe extern "C" fn(*mut PaStream) -> c_int,
    pub stream_write:
        unsafe extern "C" fn(*mut PaStream, *const c_void, usize, PaFreeCb, i64, c_int) -> c_int,
    pub strerror: unsafe extern "C" fn(c_int) -> *const c_char,
    pub screen_audio: OptionalScreenAudioSyms,
}

// SAFETY: `PulseApi` holds only the loaded `Library` handle and immutable C function pointers.
unsafe impl Send for PulseApi {}
unsafe impl Sync for PulseApi {}

static PULSE_API: OnceLock<Result<PulseApi, String>> = OnceLock::new();

pub(super) fn load_api() -> Result<&'static PulseApi, PulseError> {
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
            macro_rules! opt_sym {
                ($name:literal, $ty:ty) => {{ lib.get::<$ty>($name).ok().map(|s| *s) }};
            }
            let screen_audio = OptionalScreenAudioSyms {
                context_get_sink_input_info_list: opt_sym!(
                    b"pa_context_get_sink_input_info_list\0",
                    FnContextGetSinkInputInfoList
                ),
                proplist_gets: opt_sym!(b"pa_proplist_gets\0", FnProplistGets),
                stream_set_monitor_stream: opt_sym!(
                    b"pa_stream_set_monitor_stream\0",
                    FnStreamSetMonitorStream
                ),
                context_subscribe: opt_sym!(b"pa_context_subscribe\0", FnContextSubscribe),
                context_set_subscribe_callback: opt_sym!(
                    b"pa_context_set_subscribe_callback\0",
                    FnContextSetSubscribeCallback
                ),
            };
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
                operation_cancel: sym!(
                    b"pa_operation_cancel\0",
                    unsafe extern "C" fn(*mut PaOperation)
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
                screen_audio,
                _lib: lib,
            })
        }
    });

    match cached {
        Ok(api) => Ok(api),
        Err(msg) => Err(PulseError::Unavailable(msg.clone())),
    }
}

pub(super) fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated string from libpulse.
    unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

/// Read the last PulseAudio error message from `ctx`.
///
/// # Safety
/// Caller MUST hold `pa_threaded_mainloop_lock` (or be executing inside a libpulse mainloop
/// callback) and guarantee `ctx` is a valid non-null `pa_context`.
pub(super) unsafe fn pulse_error_text_locked(api: &PulseApi, ctx: *mut PaContext) -> String {
    // SAFETY: Caller guarantees `ctx` is valid and mainloop lock is held.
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
