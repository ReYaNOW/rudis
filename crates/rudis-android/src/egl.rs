//! Android EGL window surface, GLES 3.0 context, and cold-start `gl-prewarm`.
//!
//! Ported from `rlaude/crates/app-android/src/egl.rs`:
//! - Opens `libEGL.so`, `libGLESv2.so`, and `libandroid.so` via `dlopen`.
//! - `prewarm()` builds display, RGBA8888 `EGL_WINDOW_BIT` config, GLES 3.0 context, and
//!   (when `EGL_KHR_surfaceless_context` is advertised) a `GlExecutor`, then calls
//!   `eglMakeCurrent(display, NO_SURFACE, NO_SURFACE, NO_CONTEXT)` + `eglReleaseThread()`
//!   before handing off to the UI thread.
//! - `create_surface()` adopts the prewarmed state on cold start, with synchronous context
//!   recreation fallback on `EGL_BAD_MATCH` or missing surfaceless extension, and sets
//!   `eglSwapInterval(display, 1)`.
//! - `destroy_surface()` unbinds and destroys surface + context without making GL calls on
//!   the dropped `GlExecutor`.

/// Standard EGL error code for success.
pub const EGL_SUCCESS: u32 = 0x3000;
/// Standard EGL error code when the target surface is no longer valid.
pub const EGL_BAD_SURFACE: u32 = 0x300D;
/// Standard EGL error code when a GPU reset or power event invalidated the EGL context.
pub const EGL_CONTEXT_LOST: u32 = 0x300E;

/// Result of presenting the back buffer via `eglSwapBuffers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentOutcome {
    /// `eglSwapBuffers` succeeded (or no surface is currently bound).
    Ok,
    /// `EGL_CONTEXT_LOST` (`0x300E`): all GPU resources and the EGL context are lost.
    ContextLost,
    /// `EGL_BAD_SURFACE` (`0x300D`): the current EGL window surface is no longer valid.
    SurfaceLost,
    /// Any other EGL error code returned by `eglGetError()`.
    OtherError(u32),
}

/// Classifies an `eglGetError()` code returned after a failed `eglSwapBuffers` call.
#[must_use]
pub fn classify_swap_error(error_code: u32) -> PresentOutcome {
    match error_code {
        EGL_SUCCESS => PresentOutcome::Ok,
        EGL_CONTEXT_LOST => PresentOutcome::ContextLost,
        EGL_BAD_SURFACE => PresentOutcome::SurfaceLost,
        other => PresentOutcome::OtherError(other),
    }
}

#[cfg(target_os = "android")]
mod imp {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr;
    use std::sync::{Mutex, OnceLock};

    use rudis_gl::GlExecutor;

    use super::{PresentOutcome, classify_swap_error};

    type EGLDisplay = *mut c_void;
    type EGLConfig = *mut c_void;
    type EGLContext = *mut c_void;
    type EGLSurface = *mut c_void;
    type EGLint = i32;
    type EGLBoolean = u32;
    type EGLenum = u32;
    type ANativeWindow = c_void;

    const EGL_NONE: EGLint = 0x3038;
    const EGL_SURFACE_TYPE: EGLint = 0x3033;
    const EGL_WINDOW_BIT: EGLint = 0x0004;
    const EGL_RENDERABLE_TYPE: EGLint = 0x3040;
    const EGL_OPENGL_ES3_BIT: EGLint = 0x0040;
    const EGL_RED_SIZE: EGLint = 0x3024;
    const EGL_GREEN_SIZE: EGLint = 0x3023;
    const EGL_BLUE_SIZE: EGLint = 0x3022;
    const EGL_ALPHA_SIZE: EGLint = 0x3021;
    const EGL_CONTEXT_CLIENT_VERSION: EGLint = 0x3098;
    const EGL_OPENGL_ES_API: EGLenum = 0x30A0;
    const EGL_EXTENSIONS: EGLint = 0x3055;

    const SURFACELESS_CONTEXT: &[u8] = b"EGL_KHR_surfaceless_context";

    #[derive(Clone, Copy)]
    struct Api {
        get_display: unsafe extern "C" fn(*mut c_void) -> EGLDisplay,
        initialize: unsafe extern "C" fn(EGLDisplay, *mut EGLint, *mut EGLint) -> EGLBoolean,
        bind_api: unsafe extern "C" fn(EGLenum) -> EGLBoolean,
        choose_config: unsafe extern "C" fn(
            EGLDisplay,
            *const EGLint,
            *mut EGLConfig,
            EGLint,
            *mut EGLint,
        ) -> EGLBoolean,
        create_context:
            unsafe extern "C" fn(EGLDisplay, EGLConfig, EGLContext, *const EGLint) -> EGLContext,
        destroy_context: unsafe extern "C" fn(EGLDisplay, EGLContext) -> EGLBoolean,
        create_window_surface: unsafe extern "C" fn(
            EGLDisplay,
            EGLConfig,
            *mut ANativeWindow,
            *const EGLint,
        ) -> EGLSurface,
        destroy_surface: unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean,
        make_current:
            unsafe extern "C" fn(EGLDisplay, EGLSurface, EGLSurface, EGLContext) -> EGLBoolean,
        swap_buffers: unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean,
        swap_interval: unsafe extern "C" fn(EGLDisplay, EGLint) -> EGLBoolean,
        get_error: unsafe extern "C" fn() -> EGLint,
        get_proc_address: unsafe extern "C" fn(*const c_char) -> *const c_void,
        query_string: unsafe extern "C" fn(EGLDisplay, EGLint) -> *const c_char,
        release_thread: unsafe extern "C" fn() -> EGLBoolean,
    }

    #[derive(Clone, Copy)]
    struct Android {
        window_from_surface: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut ANativeWindow,
        window_release: unsafe extern "C" fn(*mut ANativeWindow),
        set_buffers_geometry:
            unsafe extern "C" fn(*mut ANativeWindow, EGLint, EGLint, EGLint) -> EGLint,
    }

    struct Egl {
        display: EGLDisplay,
        config: EGLConfig,
        context: EGLContext,
        window: *mut ANativeWindow,
        surface: EGLSurface,
        width: u32,
        height: u32,
    }

    // SAFETY: EGL and ANativeWindow handles are process-wide pointers; the mutex serializes access.
    unsafe impl Send for Egl {}

    static EGL: Mutex<Egl> = Mutex::new(Egl {
        display: ptr::null_mut(),
        config: ptr::null_mut(),
        context: ptr::null_mut(),
        window: ptr::null_mut(),
        surface: ptr::null_mut(),
        width: 0,
        height: 0,
    });

    struct Prewarmed {
        display: EGLDisplay,
        config: EGLConfig,
        context: EGLContext,
        executor: Option<GlExecutor>,
        info: String,
    }

    // SAFETY: The prewarm thread releases the context before sending `Prewarmed`.
    unsafe impl Send for Prewarmed {}

    static PREWARM: Mutex<Option<std::thread::JoinHandle<Prewarmed>>> = Mutex::new(None);

    fn egl_api() -> Result<Api, String> {
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        API.get_or_init(load_egl).clone()
    }

    fn android_api() -> Result<Android, String> {
        static API: OnceLock<Result<Android, String>> = OnceLock::new();
        API.get_or_init(load_android).clone()
    }

    unsafe fn library(name: &CStr) -> Result<*mut c_void, String> {
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(format!("dlopen {name:?} failed"));
        }
        Ok(handle)
    }

    unsafe fn symbol(handle: *mut c_void, name: &CStr) -> Result<*mut c_void, String> {
        let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
        if found.is_null() {
            return Err(format!("dlsym {name:?} failed"));
        }
        Ok(found)
    }

    unsafe fn entry<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
        let raw = unsafe { symbol(handle, name)? };
        Ok(unsafe { std::mem::transmute_copy(&raw) })
    }

    fn load_egl() -> Result<Api, String> {
        unsafe {
            let lib = library(c"libEGL.so")?;
            Ok(Api {
                get_display: entry(lib, c"eglGetDisplay")?,
                initialize: entry(lib, c"eglInitialize")?,
                bind_api: entry(lib, c"eglBindAPI")?,
                choose_config: entry(lib, c"eglChooseConfig")?,
                create_context: entry(lib, c"eglCreateContext")?,
                destroy_context: entry(lib, c"eglDestroyContext")?,
                create_window_surface: entry(lib, c"eglCreateWindowSurface")?,
                destroy_surface: entry(lib, c"eglDestroySurface")?,
                make_current: entry(lib, c"eglMakeCurrent")?,
                swap_buffers: entry(lib, c"eglSwapBuffers")?,
                swap_interval: entry(lib, c"eglSwapInterval")?,
                get_error: entry(lib, c"eglGetError")?,
                get_proc_address: entry(lib, c"eglGetProcAddress")?,
                query_string: entry(lib, c"eglQueryString")?,
                release_thread: entry(lib, c"eglReleaseThread")?,
            })
        }
    }

    fn load_android() -> Result<Android, String> {
        unsafe {
            let lib = library(c"libandroid.so")?;
            Ok(Android {
                window_from_surface: entry(lib, c"ANativeWindow_fromSurface")?,
                window_release: entry(lib, c"ANativeWindow_release")?,
                set_buffers_geometry: entry(lib, c"ANativeWindow_setBuffersGeometry")?,
            })
        }
    }

    fn gles_lib() -> *mut c_void {
        static LIB: OnceLock<usize> = OnceLock::new();
        let handle = *LIB.get_or_init(|| unsafe {
            libc::dlopen(c"libGLESv2.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) as usize
        });
        handle as *mut c_void
    }

    fn gl_loader(name: &str) -> *const c_void {
        let Ok(name) = CString::new(name) else {
            return ptr::null();
        };
        let lib = gles_lib();
        if !lib.is_null() {
            let sym = unsafe { libc::dlsym(lib, name.as_ptr()) } as *const c_void;
            if !sym.is_null() {
                return sym;
            }
        }
        match egl_api() {
            Ok(api) => unsafe { (api.get_proc_address)(name.as_ptr()) },
            Err(_) => ptr::null(),
        }
    }

    unsafe fn surfaceless(api: &Api, display: EGLDisplay) -> bool {
        let text = unsafe { (api.query_string)(display, EGL_EXTENSIONS) };
        if text.is_null() {
            return false;
        }
        unsafe { CStr::from_ptr(text) }
            .to_bytes()
            .split(|byte| *byte == b' ')
            .any(|name| name == SURFACELESS_CONTEXT)
    }

    unsafe fn open_display(api: &Api) -> Option<(EGLDisplay, EGLConfig)> {
        unsafe {
            let display = (api.get_display)(ptr::null_mut());
            if display.is_null() {
                tracing::warn!("egl: eglGetDisplay failed");
                return None;
            }
            let (mut major, mut minor) = (0, 0);
            if (api.initialize)(display, &mut major, &mut minor) == 0 {
                tracing::warn!("egl: eglInitialize failed");
                return None;
            }
            if (api.bind_api)(EGL_OPENGL_ES_API) == 0 {
                tracing::warn!("egl: eglBindAPI(OPENGL_ES) failed");
                return None;
            }
            let attribs = [
                EGL_RENDERABLE_TYPE,
                EGL_OPENGL_ES3_BIT,
                EGL_SURFACE_TYPE,
                EGL_WINDOW_BIT,
                EGL_RED_SIZE,
                8,
                EGL_GREEN_SIZE,
                8,
                EGL_BLUE_SIZE,
                8,
                EGL_ALPHA_SIZE,
                8,
                EGL_NONE,
            ];
            let mut config: EGLConfig = ptr::null_mut();
            let mut count: EGLint = 0;
            if (api.choose_config)(display, attribs.as_ptr(), &mut config, 1, &mut count) == 0
                || count == 0
            {
                tracing::warn!("egl: no GLES 3.0 RGBA8888 window config");
                return None;
            }
            Some((display, config))
        }
    }

    unsafe fn new_context(api: &Api, display: EGLDisplay, config: EGLConfig) -> EGLContext {
        let attribs = [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE];
        unsafe { (api.create_context)(display, config, ptr::null_mut(), attribs.as_ptr()) }
    }

    unsafe fn gl_info(api: &Api) -> String {
        const GL_RENDERER: u32 = 0x1F01;
        const GL_VERSION: u32 = 0x1F02;
        let raw = unsafe { (api.get_proc_address)(c"glGetString".as_ptr()) };
        if raw.is_null() {
            return "?".to_string();
        }
        let get = unsafe {
            std::mem::transmute::<*const c_void, unsafe extern "C" fn(u32) -> *const c_char>(raw)
        };
        let text = |name| {
            let value = unsafe { get(name) };
            if value.is_null() {
                "?".to_string()
            } else {
                unsafe { CStr::from_ptr(value) }
                    .to_string_lossy()
                    .into_owned()
            }
        };
        format!("{} | {}", text(GL_VERSION), text(GL_RENDERER))
    }

    pub fn prewarm() {
        let Ok(mut slot) = PREWARM.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        match std::thread::Builder::new()
            .name("gl-prewarm".to_string())
            .spawn(run_prewarm)
        {
            Ok(handle) => *slot = Some(handle),
            Err(error) => tracing::warn!("prewarm: thread not started: {error}"),
        }
    }

    fn run_prewarm() -> Prewarmed {
        let mut prewarmed = Prewarmed {
            display: ptr::null_mut(),
            config: ptr::null_mut(),
            context: ptr::null_mut(),
            executor: None,
            info: String::new(),
        };
        let Ok(api) = egl_api() else {
            return prewarmed;
        };
        unsafe {
            let Some((display, config)) = open_display(&api) else {
                return prewarmed;
            };
            prewarmed.display = display;
            prewarmed.config = config;
            prewarmed.context = new_context(&api, display, config);
            if prewarmed.context.is_null() {
                tracing::warn!(
                    "prewarm: eglCreateContext failed: 0x{:x}",
                    (api.get_error)()
                );
                return prewarmed;
            }
            if !surfaceless(&api, display) {
                tracing::info!("prewarm: no EGL_KHR_surfaceless_context, context only");
                return prewarmed;
            }
            if (api.make_current)(display, ptr::null_mut(), ptr::null_mut(), prewarmed.context) == 0
            {
                tracing::warn!(
                    "prewarm: surfaceless eglMakeCurrent failed: 0x{:x}",
                    (api.get_error)()
                );
                return prewarmed;
            }
            prewarmed.info = gl_info(&api);
            match GlExecutor::from_loader(gl_loader) {
                Ok(executor) => prewarmed.executor = Some(executor),
                Err(error) => tracing::warn!("prewarm: executor: {error}"),
            }
            (api.make_current)(display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            (api.release_thread)();
        }
        prewarmed
    }

    fn adopt(api: &Api, state: &mut Egl) -> Option<GlExecutor> {
        let handle = PREWARM.lock().ok()?.take()?;
        let prewarmed = match handle.join() {
            Ok(prewarmed) => prewarmed,
            Err(_) => {
                tracing::warn!("prewarm: worker panicked");
                return None;
            }
        };
        if prewarmed.display.is_null() {
            return None;
        }
        if !state.display.is_null() || !state.context.is_null() {
            if !prewarmed.context.is_null() {
                unsafe { (api.destroy_context)(prewarmed.display, prewarmed.context) };
            }
            return None;
        }
        state.display = prewarmed.display;
        state.config = prewarmed.config;
        state.context = prewarmed.context;
        if !prewarmed.info.is_empty() {
            tracing::info!("prewarm: {}", prewarmed.info);
        }
        prewarmed.executor
    }

    unsafe fn cleanup_surface_handles(api: &Api, android: &Android, state: &mut Egl) {
        unsafe {
            if !state.surface.is_null() {
                (api.make_current)(
                    state.display,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                (api.destroy_surface)(state.display, state.surface);
                state.surface = ptr::null_mut();
            }
            if !state.window.is_null() {
                (android.window_release)(state.window);
                state.window = ptr::null_mut();
            }
        }
    }

    /// Creates the EGL window surface for `surface`, binds the GLES 3.0 context, and
    /// returns a ready [`GlExecutor`].
    ///
    /// # Safety
    /// `env` and `surface` must be the valid `JNIEnv` and non-null `android.view.Surface`
    /// jobject on the calling UI thread.
    pub unsafe fn create_surface(
        env: *mut ::jni::sys::JNIEnv,
        surface: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<GlExecutor, String> {
        if env.is_null() || surface.is_null() {
            return Err("create_surface: null JNIEnv or Surface".to_string());
        }
        let api = egl_api()?;
        let android = android_api()?;
        let mut state = EGL
            .lock()
            .map_err(|_| "EGL state mutex poisoned".to_string())?;
        let mut prewarmed = adopt(&api, &mut state);
        if state.display.is_null() {
            let Some((display, config)) = (unsafe { open_display(&api) }) else {
                return Err("EGL display failed to open".to_string());
            };
            state.display = display;
            state.config = config;
        }
        unsafe {
            cleanup_surface_handles(&api, &android, &mut state);
            let window = (android.window_from_surface)(env.cast::<c_void>(), surface);
            if window.is_null() {
                return Err("ANativeWindow_fromSurface returned null".to_string());
            }
            let attribs = [EGL_NONE];
            let egl_surface =
                (api.create_window_surface)(state.display, state.config, window, attribs.as_ptr());
            if egl_surface.is_null() {
                let code = (api.get_error)();
                (android.window_release)(window);
                return Err(format!("eglCreateWindowSurface failed: 0x{code:x}"));
            }
            state.window = window;
            state.surface = egl_surface;
            state.width = width;
            state.height = height;
            if width > 0 && height > 0 {
                (android.set_buffers_geometry)(window, width as EGLint, height as EGLint, 0);
            }
            let mut fresh = false;
            if state.context.is_null() {
                state.context = new_context(&api, state.display, state.config);
                if state.context.is_null() {
                    let code = (api.get_error)();
                    cleanup_surface_handles(&api, &android, &mut state);
                    return Err(format!("eglCreateContext failed: 0x{code:x}"));
                }
                fresh = true;
            }
            if (api.make_current)(state.display, state.surface, state.surface, state.context) == 0 {
                let code = (api.get_error)();
                tracing::warn!(
                    "surfaceCreated: eglMakeCurrent failed: 0x{code:x}, recreating context"
                );
                (api.make_current)(
                    state.display,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                (api.destroy_context)(state.display, state.context);
                prewarmed = None;
                state.context = new_context(&api, state.display, state.config);
                if state.context.is_null()
                    || (api.make_current)(
                        state.display,
                        state.surface,
                        state.surface,
                        state.context,
                    ) == 0
                {
                    let retry_code = (api.get_error)();
                    cleanup_surface_handles(&api, &android, &mut state);
                    return Err(format!("eglMakeCurrent retry failed: 0x{retry_code:x}"));
                }
                fresh = true;
            }
            (api.swap_interval)(state.display, 1);
            let executor = match prewarmed {
                Some(executor) if !fresh => executor,
                _ => {
                    let executor = GlExecutor::from_loader(gl_loader)?;
                    tracing::info!(
                        "surface: context #{}: {}",
                        if fresh { "new" } else { "kept" },
                        gl_info(&api)
                    );
                    executor
                }
            };
            Ok(executor)
        }
    }

    pub fn resize_surface(width: u32, height: u32) {
        let mut state = match EGL.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        state.width = width;
        state.height = height;
        if state.window.is_null() || width == 0 || height == 0 {
            return;
        }
        match android_api() {
            Ok(android) => unsafe {
                (android.set_buffers_geometry)(state.window, width as EGLint, height as EGLint, 0);
            },
            Err(error) => tracing::warn!("resize: {error}"),
        }
    }

    pub fn destroy_surface() {
        let Ok(api) = egl_api() else {
            return;
        };
        let mut state = match EGL.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        unsafe {
            if !state.surface.is_null() {
                (api.make_current)(
                    state.display,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                (api.destroy_surface)(state.display, state.surface);
                state.surface = ptr::null_mut();
            }
            if !state.window.is_null() {
                if let Ok(android) = android_api() {
                    (android.window_release)(state.window);
                }
                state.window = ptr::null_mut();
            }
            if !state.context.is_null() {
                (api.destroy_context)(state.display, state.context);
                state.context = ptr::null_mut();
            }
            (api.release_thread)();
        }
    }

    pub fn present() -> PresentOutcome {
        let Ok(api) = egl_api() else {
            return PresentOutcome::Ok;
        };
        let state = match EGL.lock() {
            Ok(state) => state,
            Err(_) => return PresentOutcome::Ok,
        };
        if state.surface.is_null() {
            return PresentOutcome::Ok;
        }
        if unsafe { (api.swap_buffers)(state.display, state.surface) } == 0 {
            let code = unsafe { (api.get_error)() } as u32;
            let outcome = classify_swap_error(code);
            tracing::warn!("swap: eglSwapBuffers failed: 0x{code:x} ({outcome:?})");
            return outcome;
        }
        PresentOutcome::Ok
    }
}

#[cfg(not(target_os = "android"))]
mod imp {
    use super::PresentOutcome;

    pub fn prewarm() {}
    pub fn resize_surface(_width: u32, _height: u32) {}
    pub fn destroy_surface() {}
    pub fn present() -> PresentOutcome {
        PresentOutcome::Ok
    }
}

/// Process-wide Android EGL handle facade implementing [`crate::ui_session::SurfaceBackend`].
#[derive(Debug, Default)]
pub struct EglState;

impl EglState {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl crate::ui_session::SurfaceBackend for EglState {
    fn resize_surface(&mut self, width: u32, height: u32) {
        resize_surface(width, height);
    }

    fn destroy_surface(&mut self) {
        destroy_surface();
    }

    fn present(&mut self) -> PresentOutcome {
        present()
    }
}

pub use imp::{destroy_surface, present, prewarm, resize_surface};

#[cfg(target_os = "android")]
pub use imp::create_surface;

#[cfg(test)]
mod tests {
    use super::{
        EGL_BAD_SURFACE, EGL_CONTEXT_LOST, EGL_SUCCESS, PresentOutcome, classify_swap_error,
    };

    #[test]
    fn classify_swap_error_maps_success_to_ok() {
        assert_eq!(classify_swap_error(EGL_SUCCESS), PresentOutcome::Ok);
    }

    #[test]
    fn classify_swap_error_maps_context_lost() {
        assert_eq!(
            classify_swap_error(EGL_CONTEXT_LOST),
            PresentOutcome::ContextLost
        );
    }

    #[test]
    fn classify_swap_error_maps_bad_surface() {
        assert_eq!(
            classify_swap_error(EGL_BAD_SURFACE),
            PresentOutcome::SurfaceLost
        );
    }

    #[test]
    fn classify_swap_error_preserves_unknown_error_codes() {
        const EGL_BAD_ALLOC: u32 = 0x3003;
        assert_eq!(
            classify_swap_error(EGL_BAD_ALLOC),
            PresentOutcome::OtherError(EGL_BAD_ALLOC)
        );
        assert_eq!(
            classify_swap_error(0xDEAD),
            PresentOutcome::OtherError(0xDEAD)
        );
    }
}
