//! Offscreen EGL: surfaceless Mesa display, pbuffer and an OpenGL ES 3.0
//! context. The rest of the app sees `GlExecutor` built from a symbol loader
//! (`rudis_gl::GlExecutor::from_loader`).
//!
//! On Linux the library is loaded dynamically with `dlopen("libEGL.so.1")`.
//! Non-Linux platforms compile a stub preserving the public API and returning
//! errors from `loader()` and `HeadlessGl::new(...)`.

#[cfg(target_os = "linux")]
mod imp {
    use rudis_gl::GlExecutor;
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr;
    use std::sync::Mutex;

    /// Live contexts on the shared surfaceless display; the last one terminates it.
    static DISPLAY_USERS: Mutex<usize> = Mutex::new(0);

    type Object = *mut c_void;
    type GetProc = unsafe extern "C" fn(*const c_char) -> *const c_void;
    type MakeCurrent = unsafe extern "C" fn(Object, Object, Object, Object) -> u32;
    type Destroy = unsafe extern "C" fn(Object, Object) -> u32;
    type Terminate = unsafe extern "C" fn(Object) -> u32;

    const EGL_NONE: i32 = 0x3038;
    const EGL_SURFACE_TYPE: i32 = 0x3033;
    const EGL_PBUFFER_BIT: i32 = 0x0001;
    const EGL_RENDERABLE_TYPE: i32 = 0x3040;
    const EGL_OPENGL_ES3_BIT: i32 = 0x0040;
    const EGL_RED_SIZE: i32 = 0x3024;
    const EGL_GREEN_SIZE: i32 = 0x3023;
    const EGL_BLUE_SIZE: i32 = 0x3022;
    const EGL_ALPHA_SIZE: i32 = 0x3021;
    const EGL_WIDTH: i32 = 0x3057;
    const EGL_HEIGHT: i32 = 0x3056;
    const EGL_CONTEXT_MAJOR_VERSION: i32 = 0x3098;
    const EGL_CONTEXT_MINOR_VERSION: i32 = 0x30FB;
    const EGL_OPENGL_ES_API: u32 = 0x30A0;
    const EGL_EXTENSIONS: i32 = 0x3055;
    const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;

    /// Handle of `libEGL.so.1`; closed on drop.
    struct Library(Object);

    impl Drop for Library {
        fn drop(&mut self) {
            unsafe {
                libc::dlclose(self.0);
            }
        }
    }

    impl Library {
        unsafe fn open() -> Result<Self, String> {
            let raw =
                unsafe { libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if raw.is_null() {
                return Err("dlopen libEGL.so.1 failed".into());
            }
            Ok(Library(raw))
        }
    }

    unsafe fn symbol<T: Copy>(library: &Library, name: &str) -> Result<T, String> {
        unsafe {
            let c = CString::new(name).map_err(|_| format!("bad symbol {name}"))?;
            let p = libc::dlsym(library.0, c.as_ptr());
            if p.is_null() {
                return Err(format!("dlsym: missing {name}"));
            }
            Ok(std::mem::transmute_copy(&p))
        }
    }

    /// Loader of GL entry points over `libEGL.so.1` (`eglGetProcAddress`), for
    /// `GlExecutor::from_loader`. The library stays loaded while the loader lives;
    /// the context must be current on the calling thread when the loader is used.
    pub fn loader() -> Result<impl FnMut(&str) -> *const c_void, String> {
        unsafe {
            let library = Library::open()?;
            let get_proc: GetProc = symbol(&library, "eglGetProcAddress")?;
            Ok(move |name: &str| -> *const c_void {
                let Ok(name) = CString::new(name) else {
                    return ptr::null();
                };
                get_proc(name.as_ptr())
            })
        }
    }

    /// Surfaceless EGL display + pbuffer + current GLES 3.0 context.
    pub struct HeadlessGl {
        display: Object,
        surface: Object,
        context: Object,
        width: u32,
        height: u32,
        get_proc: GetProc,
        make_current: MakeCurrent,
        destroy_surface: Destroy,
        destroy_context: Destroy,
        terminate: Terminate,
        _library: Library,
    }

    impl HeadlessGl {
        /// Creates a `width`x`height` pbuffer and makes a GLES 3.0 context current
        /// on the calling thread.
        pub fn new(width: u32, height: u32) -> Result<Self, String> {
            if width == 0 || height == 0 {
                return Err("EGL pbuffer dimensions must be non-zero".into());
            }
            unsafe {
                let lib = Library::open()?;
                let get_error: unsafe extern "C" fn() -> u32 = symbol(&lib, "eglGetError")?;
                let query_string: unsafe extern "C" fn(Object, i32) -> *const c_char =
                    symbol(&lib, "eglQueryString")?;
                let get_display: unsafe extern "C" fn(u32, Object, *const isize) -> Object =
                    symbol(&lib, "eglGetPlatformDisplay")?;
                let initialize: unsafe extern "C" fn(Object, *mut i32, *mut i32) -> u32 =
                    symbol(&lib, "eglInitialize")?;
                let bind_api: unsafe extern "C" fn(u32) -> u32 = symbol(&lib, "eglBindAPI")?;
                let choose_config: unsafe extern "C" fn(
                    Object,
                    *const i32,
                    *mut Object,
                    i32,
                    *mut i32,
                ) -> u32 = symbol(&lib, "eglChooseConfig")?;
                let create_pbuffer: unsafe extern "C" fn(Object, Object, *const i32) -> Object =
                    symbol(&lib, "eglCreatePbufferSurface")?;
                let create_context: unsafe extern "C" fn(
                    Object,
                    Object,
                    Object,
                    *const i32,
                ) -> Object = symbol(&lib, "eglCreateContext")?;
                let make_current: MakeCurrent = symbol(&lib, "eglMakeCurrent")?;
                let get_proc: GetProc = symbol(&lib, "eglGetProcAddress")?;
                let destroy_surface: Destroy = symbol(&lib, "eglDestroySurface")?;
                let destroy_context: Destroy = symbol(&lib, "eglDestroyContext")?;
                let terminate: Terminate = symbol(&lib, "eglTerminate")?;
                let err = |stage: &str| format!("{stage}: eglGetError=0x{:04X}", get_error());

                let ext = query_string(ptr::null_mut(), EGL_EXTENSIONS);
                let ext = if ext.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(ext).to_string_lossy().into_owned()
                };
                if !ext
                    .split_whitespace()
                    .any(|e| e == "EGL_MESA_platform_surfaceless")
                {
                    return Err(format!(
                        "EGL_MESA_platform_surfaceless missing; client extensions: {ext}"
                    ));
                }
                let display =
                    get_display(EGL_PLATFORM_SURFACELESS_MESA, ptr::null_mut(), ptr::null());
                if display.is_null() {
                    return Err(err("eglGetPlatformDisplay"));
                }
                {
                    let mut users = DISPLAY_USERS
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let (mut major, mut minor) = (0, 0);
                    if *users == 0 && initialize(display, &mut major, &mut minor) != 1 {
                        return Err(err("eglInitialize"));
                    }
                    *users += 1;
                }
                let mut ctx = HeadlessGl {
                    display,
                    surface: ptr::null_mut(),
                    context: ptr::null_mut(),
                    width,
                    height,
                    get_proc,
                    make_current,
                    destroy_surface,
                    destroy_context,
                    terminate,
                    _library: lib,
                };
                if bind_api(EGL_OPENGL_ES_API) != 1 {
                    return Err(err("eglBindAPI(GLES)"));
                }
                let attrs = [
                    EGL_SURFACE_TYPE,
                    EGL_PBUFFER_BIT,
                    EGL_RENDERABLE_TYPE,
                    EGL_OPENGL_ES3_BIT,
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
                let mut config: Object = ptr::null_mut();
                let mut count = 0;
                if choose_config(display, attrs.as_ptr(), &mut config, 1, &mut count) != 1
                    || count != 1
                {
                    return Err(err("eglChooseConfig"));
                }
                let sattrs = [EGL_WIDTH, width as i32, EGL_HEIGHT, height as i32, EGL_NONE];
                ctx.surface = create_pbuffer(display, config, sattrs.as_ptr());
                if ctx.surface.is_null() {
                    return Err(err("eglCreatePbufferSurface"));
                }
                let cattrs = [
                    EGL_CONTEXT_MAJOR_VERSION,
                    3,
                    EGL_CONTEXT_MINOR_VERSION,
                    0,
                    EGL_NONE,
                ];
                ctx.context = create_context(display, config, ptr::null_mut(), cattrs.as_ptr());
                if ctx.context.is_null() {
                    return Err(err("eglCreateContext(GLES 3.0)"));
                }
                if make_current(display, ctx.surface, ctx.surface, ctx.context) != 1 {
                    return Err(err("eglMakeCurrent"));
                }
                Ok(ctx)
            }
        }

        /// Surface size in physical pixels.
        pub fn size(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        /// Symbol loader of this context, for `GlExecutor::from_loader`.
        pub fn loader(&self) -> impl FnMut(&str) -> *const c_void + '_ {
            let get_proc = self.get_proc;
            move |name: &str| -> *const c_void {
                let Ok(name) = CString::new(name) else {
                    return ptr::null();
                };
                unsafe { get_proc(name.as_ptr()) }
            }
        }

        /// Builds a `GlExecutor` on this context (symbols via `eglGetProcAddress`).
        pub fn executor(&self) -> Result<GlExecutor, String> {
            GlExecutor::from_loader(self.loader())
        }
    }

    impl Drop for HeadlessGl {
        fn drop(&mut self) {
            unsafe {
                (self.make_current)(
                    self.display,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                if !self.context.is_null() {
                    (self.destroy_context)(self.display, self.context);
                }
                if !self.surface.is_null() {
                    (self.destroy_surface)(self.display, self.surface);
                }
                let mut users = DISPLAY_USERS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *users = users.saturating_sub(1);
                if *users == 0 {
                    (self.terminate)(self.display);
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use rudis_gl::GlExecutor;
    use std::ffi::c_void;
    use std::ptr;

    const UNSUPPORTED: &str = "surfaceless EGL headless rendering is only supported on Linux";

    /// Loader stub on non-Linux platforms; always returns `Err`.
    pub fn loader() -> Result<impl FnMut(&str) -> *const c_void, String> {
        Err::<fn(&str) -> *const c_void, String>(UNSUPPORTED.into())
    }

    /// Non-Linux stub for surfaceless EGL headless context.
    pub struct HeadlessGl {
        _private: (),
    }

    impl HeadlessGl {
        /// Always returns `Err` on non-Linux platforms.
        pub fn new(_width: u32, _height: u32) -> Result<Self, String> {
            Err(UNSUPPORTED.into())
        }

        /// Surface size in physical pixels.
        pub fn size(&self) -> (u32, u32) {
            (0, 0)
        }

        /// Symbol loader of this context, for `GlExecutor::from_loader`.
        pub fn loader(&self) -> impl FnMut(&str) -> *const c_void + '_ {
            move |_name: &str| -> *const c_void { ptr::null() }
        }

        /// Builds a `GlExecutor` on this context.
        pub fn executor(&self) -> Result<GlExecutor, String> {
            Err(UNSUPPORTED.into())
        }
    }
}

pub use imp::{HeadlessGl, loader};

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::*;
    use std::ffi::c_void;

    #[test]
    fn non_linux_stub_returns_err() {
        assert!(loader().is_err());
        assert!(HeadlessGl::new(64, 64).is_err());

        // Compile-time check that the remaining public Stage 0 API matches.
        fn _assert_api(gl: &HeadlessGl) {
            let _: (u32, u32) = gl.size();
            let mut f = gl.loader();
            let _: *const c_void = f("glGetError");
            let _: Result<rudis_gl::GlExecutor, String> = gl.executor();
        }
    }
}
