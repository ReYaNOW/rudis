//! Android JNI entrypoints (`dev.rudis.app.NativeBridge`) and Rust -> Kotlin bridge adapters.

#![cfg(target_os = "android")]

use std::cell::RefCell;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use jni::objects::{
    GlobalRef, JByteArray, JByteBuffer, JClass, JObject, JObjectArray, JString, JValue,
};
use jni::sys::{
    JNI_ERR, JNI_FALSE, JNI_TRUE, JNI_VERSION_1_6, jboolean, jbyteArray, jfloat, jint, jlong,
};
use jni::{JNIEnv, JavaVM};
use rudis_core::{
    MediaDevice, MediaEngineError, RemoteVideoQuality, SecretStoreError, VideoColorSpace, VideoSlot,
};
use rudis_draw::TextureIds;
use rudis_gl::GlExecutor;
use rudis_proto::{EffectiveNetworkMode, NetworkTransportClass};
use rudis_text::{SystemFallbackFonts, TextSystem};
use rudis_ui::mobile::TouchAction;
use serde::Serialize;
use uuid::Uuid;

use crate::egl::{self, EglState};
use crate::emoji::AndroidEmojiRaster;
use crate::media::{
    CallMediaBridge, JoinRoomCommand, PlayoutVolumes, RoomConnectionState, VideoFrameMeta,
    media_lowbw::MAX_DATA_PACKET_BYTES,
};
use crate::protocol::{MAX_AUDIO_BANDS, MAX_AUDIO_CHANNELS, MAX_AUDIO_FRAMES};
use crate::storage::{KeystoreBridge, classify_keystore_exception};
use crate::ui_session::{ActivityUiWaker, UiSession};
use crate::{HostBridges, HostInitConfig, HostShellBridge, NotificationBridge, RudisCoreHost};

const CLASS_KEYSTORE: &str = "dev/rudis/app/KeystoreBridge";
const CLASS_NOTIFICATION: &str = "dev/rudis/app/NotificationBridge";
const CLASS_CALL_MEDIA: &str = "dev/rudis/app/CallMediaBridge";
const CLASS_HOST_SHELL: &str = "dev/rudis/app/HostShellBridge";
const CLASS_EMOJI: &str = "dev/rudis/app/EmojiBridge";

struct CachedClasses {
    app: GlobalRef,
    keystore: GlobalRef,
    notification: GlobalRef,
    call_media: GlobalRef,
    host_shell: GlobalRef,
    emoji: GlobalRef,
}

static JVM_PTR: OnceLock<usize> = OnceLock::new();
static CACHED_CLASSES: OnceLock<CachedClasses> = OnceLock::new();
static UI_WAKER: OnceLock<Arc<ActivityUiWaker>> = OnceLock::new();

thread_local! {
    /// UI/GL-thread-confined `UiSession` (owns `!Send` `TextSystem` and `GlExecutor`).
    static UI_SESSION: RefCell<Option<UiSession<GlExecutor>>> = const { RefCell::new(None) };
}

fn get_jvm() -> Result<JavaVM, String> {
    let ptr = *JVM_PTR
        .get()
        .ok_or_else(|| "JVM not initialized (JNI_OnLoad did not run)".to_string())?;
    // SAFETY: Pointer came from JNI_OnLoad and outlives the process.
    unsafe { JavaVM::from_raw(ptr as *mut jni::sys::JavaVM) }.map_err(|e| e.to_string())
}

fn cached_classes() -> Result<&'static CachedClasses, String> {
    CACHED_CLASSES
        .get()
        .ok_or_else(|| "JNI bridge classes not cached (nativeInitHost did not run)".to_string())
}

fn take_java_exception(env: &mut JNIEnv<'_>) -> String {
    let Ok(exc) = env.exception_occurred() else {
        let _ = env.exception_clear();
        return "JavaException".to_string();
    };
    let _ = env.exception_clear();
    if exc.is_null() {
        return "JavaException".to_string();
    }
    let result = env.with_local_frame(8, |env| -> jni::errors::Result<String> {
        let class_name = env
            .get_object_class(&exc)
            .ok()
            .and_then(|cls| {
                env.call_method(cls, "getName", "()Ljava/lang/String;", &[])
                    .ok()
            })
            .and_then(|v| v.l().ok())
            .and_then(|obj| {
                let jstr = JString::from(obj);
                env.get_string(&jstr)
                    .ok()
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "Throwable".to_string());
        let _ = env.exception_clear();
        let msg = env
            .call_method(&exc, "getMessage", "()Ljava/lang/String;", &[])
            .ok()
            .and_then(|v| v.l().ok())
            .filter(|obj| !obj.is_null())
            .and_then(|obj| {
                let jstr = JString::from(obj);
                env.get_string(&jstr)
                    .ok()
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let _ = env.exception_clear();
        if msg.is_empty() {
            Ok(class_name)
        } else {
            Ok(format!("{class_name}: {msg}"))
        }
    });
    let _ = env.delete_local_ref(exc);
    let _ = env.exception_clear();
    result.unwrap_or_else(|_| "JavaException".to_string())
}

fn classify_keystore_error(env: &mut JNIEnv<'_>, err: jni::errors::Error) -> SecretStoreError {
    let detail = match err {
        jni::errors::Error::JavaException => take_java_exception(env),
        other => other.to_string(),
    };
    classify_keystore_exception(detail)
}

fn cache_class(env: &mut JNIEnv<'_>, name: &str) -> Result<GlobalRef, String> {
    let cls = env.find_class(name).map_err(|err| match err {
        jni::errors::Error::JavaException => format!("{name}: {}", take_java_exception(env)),
        other => format!("{name}: {other}"),
    })?;
    env.new_global_ref(cls)
        .map_err(|err| format!("{name} global ref: {err}"))
}

fn read_jstring(env: &mut JNIEnv<'_>, s: &JString<'_>) -> Result<String, String> {
    if s.is_null() {
        return Err("null JString".to_string());
    }
    env.get_string(s)
        .map(|jstr| jstr.to_string_lossy().into_owned())
        .map_err(|err| err.to_string())
}

fn with_attached_local_frame<T>(
    capacity: i32,
    f: impl FnOnce(&mut JNIEnv<'_>, &'static CachedClasses) -> T,
) -> Result<T, String> {
    let classes = cached_classes()?;
    let vm = get_jvm()?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    env.with_local_frame(capacity, |env| -> jni::errors::Result<T> {
        Ok(f(env, classes))
    })
    .map_err(|e| e.to_string())
}

fn read_font_paths(env: &mut JNIEnv<'_>, array: &JObjectArray<'_>) -> Vec<PathBuf> {
    if array.is_null() {
        return Vec::new();
    }
    let Ok(len) = env.get_array_length(array) else {
        return Vec::new();
    };
    if len <= 0 {
        return Vec::new();
    }
    let mut paths = Vec::with_capacity(len as usize);
    for idx in 0..len {
        let _ = env.with_local_frame(4, |env| -> jni::errors::Result<()> {
            if let Ok(elem) = env.get_object_array_element(array, idx)
                && !elem.is_null()
            {
                let jstr = JString::from(elem);
                if let Ok(path) = env.get_string(&jstr) {
                    let s = path.to_string_lossy();
                    if !s.is_empty() {
                        paths.push(PathBuf::from(s.as_ref()));
                    }
                }
            }
            Ok(())
        });
    }
    paths
}

/// Calls `dev.rudis.app.EmojiBridge.raster(cluster: String, sizePx: Int): ByteArray?`.
pub(crate) fn raster_emoji_via_jni(cluster: &str, size_px: u32) -> Option<Vec<u8>> {
    let size_i32 = i32::try_from(size_px).ok()?;
    with_attached_local_frame(8, |env, classes| {
        let cls = <&JClass>::from(classes.emoji.as_obj());
        let jcluster = env.new_string(cluster).ok()?;
        let result = match env.call_static_method(
            cls,
            "raster",
            "(Ljava/lang/String;I)[B",
            &[JValue::Object(&jcluster), JValue::Int(size_i32)],
        ) {
            Ok(val) => val,
            Err(jni::errors::Error::JavaException) => {
                let _ = take_java_exception(env);
                return None;
            }
            Err(_) => return None,
        };
        let obj = result.l().ok()?;
        if obj.is_null() {
            return None;
        }
        let arr = JByteArray::from(obj);
        env.convert_byte_array(arr).ok()
    })
    .ok()
    .flatten()
}

struct JniKeystoreBridge;

impl KeystoreBridge for JniKeystoreBridge {
    fn save_secret(&self, key: &str, bytes: &[u8]) -> Result<(), SecretStoreError> {
        with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.keystore.as_obj());
            let jkey = env
                .new_string(key)
                .map_err(|e| SecretStoreError::Io(e.to_string()))?;
            let jbytes = env
                .byte_array_from_slice(bytes)
                .map_err(|e| SecretStoreError::Io(e.to_string()))?;
            env.call_static_method(
                cls,
                "saveSecret",
                "(Landroid/content/Context;Ljava/lang/String;[B)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Object(&jkey),
                    JValue::Object(&jbytes),
                ],
            )
            .map_err(|err| classify_keystore_error(env, err))?;
            Ok(())
        })
        .map_err(SecretStoreError::Unavailable)?
    }

    fn load_secret(&self, key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.keystore.as_obj());
            let jkey = env
                .new_string(key)
                .map_err(|e| SecretStoreError::Io(e.to_string()))?;
            let val = env
                .call_static_method(
                    cls,
                    "loadSecret",
                    "(Landroid/content/Context;Ljava/lang/String;)[B",
                    &[JValue::Object(classes.app.as_obj()), JValue::Object(&jkey)],
                )
                .map_err(|err| classify_keystore_error(env, err))?;
            let obj = val.l().map_err(|e| SecretStoreError::Io(e.to_string()))?;
            if obj.is_null() {
                return Ok(None);
            }
            let bytes = env
                .convert_byte_array(JByteArray::from(obj))
                .map_err(|e| SecretStoreError::Io(e.to_string()))?;
            Ok(Some(bytes))
        })
        .map_err(SecretStoreError::Unavailable)?
    }

    fn delete_secret(&self, key: &str) -> Result<(), SecretStoreError> {
        with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.keystore.as_obj());
            let jkey = env
                .new_string(key)
                .map_err(|e| SecretStoreError::Io(e.to_string()))?;
            env.call_static_method(
                cls,
                "deleteSecret",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(classes.app.as_obj()), JValue::Object(&jkey)],
            )
            .map_err(|err| classify_keystore_error(env, err))?;
            Ok(())
        })
        .map_err(SecretStoreError::Unavailable)?
    }
}

struct JniNotificationBridge;

impl JniNotificationBridge {
    fn call_void(&self, method: &str) {
        let _ = with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.notification.as_obj());
            if let Err(jni::errors::Error::JavaException) = env.call_static_method(
                cls,
                method,
                "(Landroid/content/Context;)V",
                &[JValue::Object(classes.app.as_obj())],
            ) {
                tracing::warn!("NotificationBridge.{method}: {}", take_java_exception(env));
            }
        });
    }
}

impl NotificationBridge for JniNotificationBridge {
    fn notify_message(&self, chat_id: Uuid, title: &str, body: &str) {
        let _ = with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.notification.as_obj());
            let (Ok(jchat), Ok(jtitle), Ok(jbody)) = (
                env.new_string(chat_id.to_string()),
                env.new_string(title),
                env.new_string(body),
            ) else {
                return;
            };
            if let Err(jni::errors::Error::JavaException) = env.call_static_method(
                cls,
                "notifyMessage",
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Object(&jchat),
                    JValue::Object(&jtitle),
                    JValue::Object(&jbody),
                ],
            ) {
                tracing::warn!(
                    "NotificationBridge.notifyMessage: {}",
                    take_java_exception(env)
                );
            }
        });
    }

    fn start_ringtone(&self, call_id: Uuid, caller_name: &str) {
        let _ = with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.notification.as_obj());
            let (Ok(jcall), Ok(jname)) = (
                env.new_string(call_id.to_string()),
                env.new_string(caller_name),
            ) else {
                return;
            };
            if let Err(jni::errors::Error::JavaException) = env.call_static_method(
                cls,
                "startRingtone",
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Object(&jcall),
                    JValue::Object(&jname),
                ],
            ) {
                tracing::warn!(
                    "NotificationBridge.startRingtone: {}",
                    take_java_exception(env)
                );
            }
        });
    }

    fn stop_ringtone(&self) {
        self.call_void("stopRingtone");
    }

    fn play_message_sound(&self) {
        self.call_void("playMessageSound");
    }

    fn set_unread_badge(&self, count: u32) {
        let count_i32 = i32::try_from(count).unwrap_or(i32::MAX);
        let _ = with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.notification.as_obj());
            if let Err(jni::errors::Error::JavaException) = env.call_static_method(
                cls,
                "setUnreadBadge",
                "(Landroid/content/Context;I)V",
                &[JValue::Object(classes.app.as_obj()), JValue::Int(count_i32)],
            ) {
                tracing::warn!(
                    "NotificationBridge.setUnreadBadge: {}",
                    take_java_exception(env)
                );
            }
        });
    }

    fn play_mute_sound(&self) {
        self.call_void("playMuteSound");
    }

    fn play_unmute_sound(&self) {
        self.call_void("playUnmuteSound");
    }

    fn play_deafen_sound(&self) {
        self.call_void("playDeafenSound");
    }

    fn play_undeafen_sound(&self) {
        self.call_void("playUndeafenSound");
    }

    fn play_call_join_sound(&self) {
        self.call_void("playCallJoinSound");
    }

    fn play_call_leave_sound(&self) {
        self.call_void("playCallLeaveSound");
    }
}

struct JniHostShellBridge;

impl HostShellBridge for JniHostShellBridge {
    fn set_network_callback_active(&self, active: bool) {
        let _ = with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.host_shell.as_obj());
            if let Err(jni::errors::Error::JavaException) = env.call_static_method(
                cls,
                "setNetworkCallbackActive",
                "(Landroid/content/Context;Z)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Bool(if active { JNI_TRUE } else { JNI_FALSE }),
                ],
            ) {
                tracing::warn!(
                    "HostShellBridge.setNetworkCallbackActive: {}",
                    take_java_exception(env)
                );
            }
        });
    }

    fn clear_upload_cache(&self) {
        let _ = with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.host_shell.as_obj());
            if let Err(jni::errors::Error::JavaException) = env.call_static_method(
                cls,
                "clearUploadCache",
                "(Landroid/content/Context;)V",
                &[JValue::Object(classes.app.as_obj())],
            ) {
                tracing::warn!(
                    "HostShellBridge.clearUploadCache: {}",
                    take_java_exception(env)
                );
            }
        });
    }
}

#[derive(Serialize)]
struct PlayoutVolumesJson {
    deafened: bool,
    audio_focus_muted: bool,
    master_volume: f32,
    peer_volumes: Vec<(String, f32)>,
    screen_volumes: Vec<(String, f32)>,
}

#[derive(Serialize)]
struct JoinRoomCommandJson<'a> {
    call_session_id: u64,
    url: &'a str,
    token: &'a str,
    local_user_id: String,
    with_video: bool,
    camera: &'a str,
    audio_output: Option<&'a str>,
    mic_muted: bool,
    deafened: bool,
    desired_webrtc_ns: bool,
    effective_mode: EffectiveNetworkMode,
    probe_pending: bool,
    playout_volumes: PlayoutVolumesJson,
}

fn volumes_to_json(v: &PlayoutVolumes) -> PlayoutVolumesJson {
    PlayoutVolumesJson {
        deafened: v.deafened,
        audio_focus_muted: v.audio_focus_muted,
        master_volume: v.master_volume,
        peer_volumes: v
            .peer_volumes
            .iter()
            .map(|(k, val)| (k.to_string(), *val))
            .collect(),
        screen_volumes: v
            .screen_volumes
            .iter()
            .map(|(k, val)| (k.to_string(), *val))
            .collect(),
    }
}

struct JniCallMediaBridge;

impl JniCallMediaBridge {
    fn map_err(env: &mut JNIEnv<'_>, err: jni::errors::Error) -> MediaEngineError {
        let msg = match err {
            jni::errors::Error::JavaException => take_java_exception(env),
            other => other.to_string(),
        };
        MediaEngineError::OperationFailed(msg)
    }
}

impl CallMediaBridge for JniCallMediaBridge {
    fn join_room(&self, cmd: JoinRoomCommand) -> Result<(), MediaEngineError> {
        let payload = JoinRoomCommandJson {
            call_session_id: cmd.call_session_id,
            url: &cmd.url,
            token: &cmd.token,
            local_user_id: cmd.local_user_id.to_string(),
            with_video: cmd.with_video,
            camera: &cmd.camera,
            audio_output: cmd.audio_output.as_deref(),
            mic_muted: cmd.mic_muted,
            deafened: cmd.deafened,
            desired_webrtc_ns: cmd.desired_webrtc_ns,
            effective_mode: cmd.effective_mode,
            probe_pending: cmd.probe_pending,
            playout_volumes: volumes_to_json(&cmd.playout_volumes),
        };
        let json = serde_json::to_string(&payload)
            .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
        with_attached_local_frame(8, |env, classes| {
            let jjson = env
                .new_string(&json)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "joinRoom",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(classes.app.as_obj()), JValue::Object(&jjson)],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn refresh_token(
        &self,
        call_session_id: u64,
        url: &str,
        token: &str,
        state: RoomConnectionState,
    ) -> Result<(), MediaEngineError> {
        let state_str = match state {
            RoomConnectionState::Disconnected => "disconnected",
            RoomConnectionState::Reconnecting => "reconnecting",
            RoomConnectionState::Connected => "connected",
        };
        with_attached_local_frame(8, |env, classes| {
            let jurl = env
                .new_string(url)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let jtoken = env
                .new_string(token)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let jstate = env
                .new_string(state_str)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "refreshToken",
                "(Landroid/content/Context;JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Object(&jurl),
                    JValue::Object(&jtoken),
                    JValue::Object(&jstate),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn leave_room(&self, call_session_id: u64) -> Result<(), MediaEngineError> {
        with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "leaveRoom",
                "(Landroid/content/Context;J)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn set_mic_muted(&self, call_session_id: u64, muted: bool) -> Result<(), MediaEngineError> {
        with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "setMicMuted",
                "(Landroid/content/Context;JZ)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Bool(if muted { JNI_TRUE } else { JNI_FALSE }),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn set_camera_enabled(
        &self,
        call_session_id: u64,
        enabled: bool,
        device_id: &str,
    ) -> Result<(), MediaEngineError> {
        with_attached_local_frame(8, |env, classes| {
            let jdev = env
                .new_string(device_id)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "setCameraEnabled",
                "(Landroid/content/Context;JZLjava/lang/String;)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Bool(if enabled { JNI_TRUE } else { JNI_FALSE }),
                    JValue::Object(&jdev),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn switch_camera(&self, call_session_id: u64, device_id: &str) -> Result<(), MediaEngineError> {
        with_attached_local_frame(8, |env, classes| {
            let jdev = env
                .new_string(device_id)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "switchCamera",
                "(Landroid/content/Context;JLjava/lang/String;)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Object(&jdev),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn set_audio_output(&self, device_id: Option<&str>) -> Result<(), MediaEngineError> {
        with_attached_local_frame(8, |env, classes| {
            let jdev = match device_id {
                Some(id) => env
                    .new_string(id)
                    .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?
                    .into(),
                None => JObject::null(),
            };
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "setAudioOutput",
                "(Landroid/content/Context;Ljava/lang/String;)V",
                &[JValue::Object(classes.app.as_obj()), JValue::Object(&jdev)],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn set_playout_volumes(
        &self,
        call_session_id: u64,
        volumes: &PlayoutVolumes,
    ) -> Result<(), MediaEngineError> {
        let json = serde_json::to_string(&volumes_to_json(volumes))
            .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
        with_attached_local_frame(8, |env, classes| {
            let jjson = env
                .new_string(&json)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "setPlayoutVolumes",
                "(Landroid/content/Context;JLjava/lang/String;)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Object(&jjson),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        let json = with_attached_local_frame(8, |env, classes| {
            let cls = <&JClass>::from(classes.call_media.as_obj());
            let val = env
                .call_static_method(
                    cls,
                    "listAudioOutputsJson",
                    "(Landroid/content/Context;)Ljava/lang/String;",
                    &[JValue::Object(classes.app.as_obj())],
                )
                .map_err(|err| Self::map_err(env, err))?;
            let obj = val
                .l()
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            if obj.is_null() {
                return Ok(None);
            }
            let json = env
                .get_string(&JString::from(obj))
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?
                .to_string_lossy()
                .into_owned();
            Ok(Some(json))
        })
        .map_err(MediaEngineError::OperationFailed)??;
        let Some(json) = json else {
            return Ok(Vec::new());
        };
        serde_json::from_str(&json).map_err(|e| MediaEngineError::OperationFailed(e.to_string()))
    }

    fn set_network_profile(
        &self,
        call_session_id: u64,
        mode: EffectiveNetworkMode,
        transport: NetworkTransportClass,
        probe_pending: bool,
    ) -> Result<(), MediaEngineError> {
        let mode_str = match mode {
            EffectiveNetworkMode::Normal => "normal",
            EffectiveNetworkMode::Survival => "survival",
        };
        let transport_str = match transport {
            NetworkTransportClass::Unknown => "unknown",
            NetworkTransportClass::WifiOrEthernet => "wifi_or_ethernet",
            NetworkTransportClass::Cellular => "cellular",
            NetworkTransportClass::Offline => "offline",
        };
        with_attached_local_frame(8, |env, classes| {
            let jmode = env
                .new_string(mode_str)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let jtransport = env
                .new_string(transport_str)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "setNetworkProfile",
                "(Landroid/content/Context;JLjava/lang/String;Ljava/lang/String;Z)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Object(&jmode),
                    JValue::Object(&jtransport),
                    JValue::Bool(if probe_pending { JNI_TRUE } else { JNI_FALSE }),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn set_remote_track_subscription(
        &self,
        call_session_id: u64,
        user_id: Uuid,
        track_sid: &str,
        subscribed: bool,
        quality: Option<RemoteVideoQuality>,
        disable_fec: bool,
    ) -> Result<(), MediaEngineError> {
        let user_str = user_id.to_string();
        let quality_str = quality.map(|q| match q {
            RemoteVideoQuality::Low => "low",
            RemoteVideoQuality::Medium => "medium",
            RemoteVideoQuality::High => "high",
        });
        with_attached_local_frame(12, |env, classes| {
            let juser = env
                .new_string(&user_str)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let jsid = env
                .new_string(track_sid)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let jquality = match quality_str {
                Some(q) => env
                    .new_string(q)
                    .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?
                    .into(),
                None => JObject::null(),
            };
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "setRemoteTrackSubscription",
                "(Landroid/content/Context;JLjava/lang/String;Ljava/lang/String;ZLjava/lang/String;Z)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Object(&juser),
                    JValue::Object(&jsid),
                    JValue::Bool(if subscribed { JNI_TRUE } else { JNI_FALSE }),
                    JValue::Object(&jquality),
                    JValue::Bool(if disable_fec { JNI_TRUE } else { JNI_FALSE }),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }

    fn publish_data(
        &self,
        call_session_id: u64,
        topic: &str,
        payload: &[u8],
        reliable: bool,
        destination_identities: &[Uuid],
    ) -> Result<(), MediaEngineError> {
        let dest_strings: Vec<String> = destination_identities
            .iter()
            .map(ToString::to_string)
            .collect();
        let dest_json = serde_json::to_string(&dest_strings)
            .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
        with_attached_local_frame(12, |env, classes| {
            let jtopic = env
                .new_string(topic)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let jpayload = env
                .byte_array_from_slice(payload)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let jdest = env
                .new_string(&dest_json)
                .map_err(|e| MediaEngineError::OperationFailed(e.to_string()))?;
            let cls = <&JClass>::from(classes.call_media.as_obj());
            env.call_static_method(
                cls,
                "publishData",
                "(Landroid/content/Context;JLjava/lang/String;[BZLjava/lang/String;)V",
                &[
                    JValue::Object(classes.app.as_obj()),
                    JValue::Long(call_session_id as jlong),
                    JValue::Object(&jtopic),
                    JValue::Object(&jpayload),
                    JValue::Bool(if reliable { JNI_TRUE } else { JNI_FALSE }),
                    JValue::Object(&jdest),
                ],
            )
            .map_err(|err| Self::map_err(env, err))?;
            Ok(())
        })
        .map_err(MediaEngineError::OperationFailed)?
    }
}

fn parse_video_slot(
    env: &mut JNIEnv<'_>,
    slot_kind: jint,
    peer_uuid: &JString<'_>,
) -> Option<VideoSlot> {
    match slot_kind {
        0 => Some(VideoSlot::LocalPreview),
        1 => {
            let s = read_jstring(env, peer_uuid).ok()?;
            let id = Uuid::parse_str(s.trim()).ok()?;
            Some(VideoSlot::Remote(id))
        }
        2 => Some(VideoSlot::LocalScreen),
        3 => {
            let s = read_jstring(env, peer_uuid).ok()?;
            let id = Uuid::parse_str(s.trim()).ok()?;
            Some(VideoSlot::RemoteScreen(id))
        }
        _ => None,
    }
}

fn parse_color_space(code: jint) -> VideoColorSpace {
    match code {
        1 => VideoColorSpace::Bt709Limited,
        2 => VideoColorSpace::Bt601Full,
        3 => VideoColorSpace::Bt709Full,
        _ => VideoColorSpace::Bt601Limited,
    }
}

fn parse_touch_action(action: jint) -> Option<TouchAction> {
    match action {
        0 => Some(TouchAction::Down),
        1 => Some(TouchAction::Up),
        2 => Some(TouchAction::Move),
        3 => Some(TouchAction::Cancel),
        _ => None,
    }
}

fn empty_byte_array(env: &mut JNIEnv<'_>) -> jbyteArray {
    env.byte_array_from_slice(&[])
        .map(|arr| arr.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// Called by `System.loadLibrary("rudis_android")`: caches `JavaVM` and installs rustls ring once.
#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm: JavaVM, _reserved: *mut c_void) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        RudisCoreHost::install_crypto_provider();
        let _ = JVM_PTR.set(vm.get_java_vm_pointer() as usize);
        JNI_VERSION_1_6
    }))
    .unwrap_or(JNI_ERR)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativePrewarm(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    let _ = catch_unwind(AssertUnwindSafe(egl::prewarm));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeInitHost(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    app: JObject<'_>,
    files_dir: JString<'_>,
    cache_dir: JString<'_>,
    os_version: JString<'_>,
    system_font_paths: JObjectArray<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        if app.is_null() {
            return Err("nativeInitHost: app is null".to_string());
        }
        let app_ref = env.new_global_ref(&app).map_err(|e| e.to_string())?;
        let classes = CachedClasses {
            app: app_ref,
            keystore: cache_class(&mut env, CLASS_KEYSTORE)?,
            notification: cache_class(&mut env, CLASS_NOTIFICATION)?,
            call_media: cache_class(&mut env, CLASS_CALL_MEDIA)?,
            host_shell: cache_class(&mut env, CLASS_HOST_SHELL)?,
            emoji: cache_class(&mut env, CLASS_EMOJI)?,
        };
        let _ = CACHED_CLASSES.set(classes);

        let files_dir_str = read_jstring(&mut env, &files_dir)?;
        let _cache_dir_str = read_jstring(&mut env, &cache_dir).unwrap_or_default();
        let os_version_str = read_jstring(&mut env, &os_version)?;
        let font_paths = read_font_paths(&mut env, &system_font_paths);

        let waker = Arc::clone(UI_WAKER.get_or_init(|| Arc::new(ActivityUiWaker::new())));
        UI_SESSION.with(|cell| {
            let mut session_slot = cell.borrow_mut();
            if session_slot.is_none() {
                let text = TextSystem::new(
                    Box::new(SystemFallbackFonts::from_paths(font_paths)),
                    Box::new(AndroidEmojiRaster::new_android()),
                    TextureIds::new(),
                );
                *session_slot = Some(UiSession::new(
                    Arc::clone(&waker),
                    Box::new(EglState::new()),
                    text,
                ));
            }
        });

        let _ = RudisCoreHost::init_global(
            HostInitConfig {
                files_dir: PathBuf::from(files_dir_str),
                device_label: "Android".to_string(),
                default_server_url: None,
                os_version: os_version_str,
            },
            HostBridges {
                keystore: Arc::new(JniKeystoreBridge),
                media: Arc::new(JniCallMediaBridge),
                notifications: Arc::new(JniNotificationBridge),
                shell: Arc::new(JniHostShellBridge),
                waker,
            },
        )?;
        Ok(())
    }));

    match ok {
        Ok(Ok(())) => JNI_TRUE,
        Ok(Err(err)) => {
            tracing::error!("nativeInitHost failed: {err}");
            JNI_FALSE
        }
        Err(_) => JNI_FALSE,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeHostEvent(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    payload_utf8: JByteArray<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if payload_utf8.is_null() {
            return false;
        }
        let Some(host) = RudisCoreHost::global() else {
            return false;
        };
        let Ok(bytes) = env.convert_byte_array(payload_utf8) else {
            return false;
        };
        host.handle_host_event(&bytes).is_ok()
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeAttachActivity(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity: JObject<'_>,
    activity_gen: jlong,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity.is_null() || activity_gen <= 0 {
            return false;
        }
        let Ok(activity_ref) = env.new_global_ref(&activity) else {
            return false;
        };
        let wake_cb: crate::ui_session::WakeCallback = Arc::new(move || {
            let Ok(vm) = get_jvm() else {
                return;
            };
            let Ok(mut env) = vm.attach_current_thread() else {
                return;
            };
            let _ = env.with_local_frame(4, |env| -> jni::errors::Result<()> {
                if let Err(jni::errors::Error::JavaException) =
                    env.call_method(activity_ref.as_obj(), "requestRender", "()V", &[])
                {
                    let _ = take_java_exception(env);
                }
                Ok(())
            });
        });
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.attach_activity(activity_gen as u64, Some(wake_cb))
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeDetachActivity(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 {
            return false;
        }
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.detach_activity(activity_gen as u64)
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeSurfaceCreated(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    surface: JObject<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 || surface.is_null() {
            return false;
        }
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            if !session.is_active_gen(activity_gen as u64) {
                return false;
            }
            // SAFETY: `env` and non-null `surface` belong to the calling UI thread.
            let executor = match unsafe {
                egl::create_surface(env.get_raw(), surface.as_raw().cast::<c_void>(), 0, 0)
            } {
                Ok(exec) => exec,
                Err(err) => {
                    tracing::error!("nativeSurfaceCreated failed: {err}");
                    let _ = session.on_surface_destroyed(activity_gen as u64);
                    return false;
                }
            };
            session.on_surface_created(activity_gen as u64, executor)
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeSurfaceChanged(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    w: jint,
    h: jint,
    density: jfloat,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 || w <= 0 || h <= 0 {
            return false;
        }
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.on_surface_changed(activity_gen as u64, w as u32, h as u32, density)
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeSurfaceDestroyed(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 {
            return false;
        }
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.on_surface_destroyed(activity_gen as u64)
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeTouch(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    action: jint,
    pointer_id: jint,
    x: jfloat,
    y: jfloat,
    time_nanos: jlong,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 || !x.is_finite() || !y.is_finite() {
            return false;
        }
        let Some(touch_action) = parse_touch_action(action) else {
            return false;
        };
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.on_touch(
                activity_gen as u64,
                touch_action,
                pointer_id,
                x,
                y,
                time_nanos.max(0) as u64,
            )
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeFrame(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    frame_time_nanos: jlong,
) -> jbyteArray {
    let bytes = catch_unwind(AssertUnwindSafe(|| -> Option<Vec<u8>> {
        if activity_gen <= 0 {
            return None;
        }
        let host = RudisCoreHost::global()?;
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let session = slot.as_mut()?;
            session.render_frame(activity_gen as u64, &host, frame_time_nanos.max(0) as u64)
        })
    }));
    match bytes {
        Ok(Some(buf)) => env
            .byte_array_from_slice(&buf)
            .map(|arr| arr.into_raw())
            .unwrap_or_else(|_| {
                let _ = env.exception_clear();
                empty_byte_array(&mut env)
            }),
        _ => empty_byte_array(&mut env),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeSetInsets(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    top: jint,
    bottom: jint,
    left: jint,
    right: jint,
    ime: jint,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 {
            return false;
        }
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.on_insets(activity_gen as u64, top, bottom, left, right, ime)
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeFieldHeight(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    field_id: JString<'_>,
    height_px: jfloat,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 || !height_px.is_finite() || height_px <= 0.0 {
            return false;
        }
        let Ok(id) = read_jstring(&mut env, &field_id) else {
            return false;
        };
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.on_field_height(activity_gen as u64, &id, height_px)
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeFieldFocus(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    field_id: JString<'_>,
    focused: jboolean,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 {
            return false;
        }
        let Ok(id) = read_jstring(&mut env, &field_id) else {
            return false;
        };
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            session.on_field_focus(activity_gen as u64, &id, focused != 0)
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeActivityEvent(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    activity_gen: jlong,
    payload_utf8: JByteArray<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if activity_gen <= 0 || payload_utf8.is_null() {
            return false;
        }
        let Some(host) = RudisCoreHost::global() else {
            return false;
        };
        let Ok(bytes) = env.convert_byte_array(payload_utf8) else {
            return false;
        };
        UI_SESSION.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return false;
            };
            matches!(
                session.on_activity_event(activity_gen as u64, &host, &bytes),
                Ok(true)
            )
        })
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeVideoFrameYuv(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: jlong,
    slot_kind: jint,
    peer_uuid: JString<'_>,
    w: jint,
    h: jint,
    rotation_deg: jint,
    mirror: jboolean,
    color_space: jint,
    yuv_direct_buf: JByteBuffer<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if session_id <= 0 || w <= 0 || h <= 0 || rotation_deg < 0 || yuv_direct_buf.is_null() {
            return false;
        }
        let Some(host) = RudisCoreHost::global() else {
            return false;
        };
        let Some(slot) = parse_video_slot(&mut env, slot_kind, &peer_uuid) else {
            return false;
        };
        let Ok(ptr) = env.get_direct_buffer_address(&yuv_direct_buf) else {
            return false;
        };
        let Ok(cap) = env.get_direct_buffer_capacity(&yuv_direct_buf) else {
            return false;
        };
        if ptr.is_null() || cap == 0 {
            return false;
        }
        let Ok(rot) = u16::try_from(rotation_deg) else {
            return false;
        };
        // SAFETY: `ptr` and `cap` come from a valid non-null JNI DirectByteBuffer for this call.
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, cap) };
        let meta = VideoFrameMeta {
            slot,
            width: w as u32,
            height: h as u32,
            rotation_deg: rot,
            mirror: mirror != 0,
        };
        matches!(
            host.media().on_video_frame_yuv(
                session_id as u64,
                meta,
                parse_color_space(color_space),
                bytes,
            ),
            Ok(true)
        )
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeVideoFrame(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: jlong,
    slot_kind: jint,
    peer_uuid: JString<'_>,
    w: jint,
    h: jint,
    rotation_deg: jint,
    mirror: jboolean,
    rgba_direct_buf: JByteBuffer<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if session_id <= 0 || w <= 0 || h <= 0 || rotation_deg < 0 || rgba_direct_buf.is_null() {
            return false;
        }
        let Some(host) = RudisCoreHost::global() else {
            return false;
        };
        let Some(slot) = parse_video_slot(&mut env, slot_kind, &peer_uuid) else {
            return false;
        };
        let Ok(ptr) = env.get_direct_buffer_address(&rgba_direct_buf) else {
            return false;
        };
        let Ok(cap) = env.get_direct_buffer_capacity(&rgba_direct_buf) else {
            return false;
        };
        if ptr.is_null() || cap == 0 {
            return false;
        }
        let Ok(rot) = u16::try_from(rotation_deg) else {
            return false;
        };
        // SAFETY: `ptr` and `cap` come from a valid non-null JNI DirectByteBuffer for this call.
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, cap) };
        let meta = VideoFrameMeta {
            slot,
            width: w as u32,
            height: h as u32,
            rotation_deg: rot,
            mirror: mirror != 0,
        };
        matches!(
            host.media()
                .on_video_frame_rgba(session_id as u64, meta, bytes),
            Ok(true)
        )
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// Real-time WebRTC audio capture callback: strictly zero-alloc and zero-JNI-object-creation.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeAudioProcessFrame(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: jlong,
    pcm_direct_buf: JByteBuffer<'_>,
    frames: jint,
    sample_rate: jint,
    channels: jint,
    bands: jint,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if session_id <= 0 || sample_rate <= 0 || pcm_direct_buf.is_null() {
            return false;
        }
        let (Ok(frames_u), Ok(channels_u), Ok(bands_u)) = (
            usize::try_from(frames),
            usize::try_from(channels),
            usize::try_from(bands),
        ) else {
            return false;
        };
        if !(1..=MAX_AUDIO_FRAMES).contains(&frames_u)
            || !(1..=MAX_AUDIO_CHANNELS).contains(&channels_u)
            || !(1..=MAX_AUDIO_BANDS).contains(&bands_u)
        {
            return false;
        }
        let Some(sample_count) = frames_u
            .checked_mul(channels_u)
            .and_then(|n| n.checked_mul(bands_u))
        else {
            return false;
        };
        let Some(required_bytes) = sample_count.checked_mul(2) else {
            return false;
        };
        let Ok(ptr) = env.get_direct_buffer_address(&pcm_direct_buf) else {
            return false;
        };
        let Ok(cap) = env.get_direct_buffer_capacity(&pcm_direct_buf) else {
            return false;
        };
        if ptr.is_null()
            || required_bytes > cap
            || !(ptr as usize).is_multiple_of(std::mem::align_of::<i16>())
        {
            return false;
        }
        let Some(host) = RudisCoreHost::global() else {
            return false;
        };
        // SAFETY: `ptr` is non-null, aligned to `i16`, and has at least `sample_count * 2` bytes
        // exclusively owned by the WebRTC capture thread for the duration of this JNI call.
        let pcm = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<i16>(), sample_count) };
        host.media().on_audio_process_frame(
            session_id as u64,
            pcm,
            frames_u,
            sample_rate as u32,
            channels_u,
            bands_u,
        )
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeDesiredWebRtcNs(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        RudisCoreHost::global().is_some_and(|host| host.media().desired_webrtc_ns())
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_rudis_app_NativeBridge_nativeRoomDataReceived(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    session_id: jlong,
    sender_uuid: JString<'_>,
    topic: JString<'_>,
    direct_buf: JByteBuffer<'_>,
) -> jboolean {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if session_id <= 0 || sender_uuid.is_null() || topic.is_null() || direct_buf.is_null() {
            return false;
        }
        let Some(host) = RudisCoreHost::global() else {
            return false;
        };
        let Ok(ptr) = env.get_direct_buffer_address(&direct_buf) else {
            return false;
        };
        let Ok(cap) = env.get_direct_buffer_capacity(&direct_buf) else {
            return false;
        };
        if ptr.is_null() || cap == 0 || cap > MAX_DATA_PACKET_BYTES {
            return false;
        }
        let Ok(sender_str) = read_jstring(&mut env, &sender_uuid) else {
            return false;
        };
        let Ok(topic_str) = read_jstring(&mut env, &topic) else {
            return false;
        };
        // SAFETY: `ptr` is non-null and `cap` is verified in `1..=MAX_DATA_PACKET_BYTES`
        // from a valid JNI DirectByteBuffer for the duration of this call.
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, cap) };
        host.media()
            .on_room_data_received(session_id as u64, &sender_str, &topic_str, bytes)
    }));
    if matches!(ok, Ok(true)) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}
