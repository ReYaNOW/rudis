#![cfg(all(target_os = "linux", feature = "worker"))]

//! Regression test for the Linux `libwebrtc.a` `pipewire_stubs` symbol shadowing bug.
//!
//! Static `libwebrtc.a` ships uninitialized hidden stubs (`pw_init`, `pw_context_new`,
//! `pw_context_destroy`, `pw_context_connect_fd`, `pw_core_disconnect`, `pw_stream_*`)
//! whose backing function pointers in `.bss` are NULL. If the linker scans `libwebrtc.a`
//! before `libpipewire-0.3.so`, calling `pipewire::init()` or creating a PipeWire
//! `ContextBox` jumps to `0x0` and crashes with `SIGSEGV`.

#[test]
fn pipewire_init_and_context_do_not_hit_null_webrtc_stubs() {
    // Keep `rudis_rtc` (and its transitive `libwebrtc` dependency) linked into this test
    // binary just like `rudis-media-worker`.
    let sources = rudis_rtc::screen_capture::linux_wayland::list_video_sources()
        .expect("Wayland list_video_sources failed");
    assert!(!sources.is_empty());

    // Calls `pw_init` — previously SIGSEGV'd at 0x0 via WebRTC's `pw_init_ptr`.
    pipewire::init();

    let mainloop =
        pipewire::main_loop::MainLoopBox::new(None).expect("PipeWire MainLoopBox::new failed");

    // Calls `pw_context_new` (and `pw_context_destroy` on drop) — also in WebRTC's 12 stubs.
    // Creating a local PipeWire context does not require a running daemon; if a minimal
    // environment returns Err, reaching Err still proves the real `libpipewire-0.3.so`
    // function ran instead of jumping to NULL.
    let context = pipewire::context::ContextBox::new(mainloop.loop_(), None);
    drop(context);
}
