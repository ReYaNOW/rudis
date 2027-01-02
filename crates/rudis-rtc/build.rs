fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" && std::env::var_os("CARGO_FEATURE_SCREEN_CAPTURE").is_some() {
        build_linux_pipewire_wrap_shim();
    }
}

fn build_linux_pipewire_wrap_shim() {
    const SHIM_SRC: &str = "src/screen_capture/pipewire_wrap_shim.c";
    const SHADOWED_PW_SYMBOLS: &[&str] = &[
        "pw_init",
        "pw_context_new",
        "pw_context_destroy",
        "pw_context_connect_fd",
        "pw_core_disconnect",
        "pw_stream_new",
        "pw_stream_destroy",
        "pw_stream_connect",
        "pw_stream_add_listener",
        "pw_stream_update_params",
        "pw_stream_dequeue_buffer",
        "pw_stream_queue_buffer",
    ];

    println!("cargo:rerun-if-changed={SHIM_SRC}");
    cc::Build::new()
        .file(SHIM_SRC)
        .flag("-std=c11")
        .flag("-Wall")
        .flag("-Wextra")
        .warnings(true)
        .link_lib_modifier("+whole-archive")
        .compile("rudis_pw_wrap_shim");

    println!("cargo:rustc-link-lib=dl");
    for sym in SHADOWED_PW_SYMBOLS {
        println!("cargo:rustc-link-arg=-Wl,--wrap={sym}");
    }
}
