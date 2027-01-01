use std::path::{Path, PathBuf};

const VENDOR_ROOT: &str = "vendor/faster-enhancer";

const COMMON_FLAGS: &[&str] = &[
    "-std=c11",
    "-Wall",
    "-Wextra",
    "-Wno-unused-parameter",
    "-fno-math-errno",
    "-fno-trapping-math",
    "-ffinite-math-only",
    "-fmerge-all-constants",
    "-fno-exceptions",
    "-fno-stack-protector",
    "-fvisibility=hidden",
];

// Baseline translation units for x86_64: CPU detection and dispatchers MUST NOT
// receive -mavx2 or higher so they cannot SIGILL on older CPUs.
const X86_BASE_SRCS: &[&str] = &[
    "src/fe_fft.c",
    "src/fe_pipeline.c",
    "src/fe_profile.c",
    "src/fe_weights.c",
    "src/nn/fe_conv.c",
    "src/qgemm/qgemm_dispatch.c",
    "src/qgemm/qgemm_pack.c",
    "src/qgemm/x86/cpu_x86.c",
];

const X86_AVX2_SRCS: &[&str] = &["src/qgemm/x86/qgemm_avx2.c", "src/fft/fft_avx2.c"];

const X86_AVX2_F16C_SRCS: &[&str] = &[
    "src/winograd/fe_winograd.c",
    "src/qgemm/qgemm_quant.c",
    "src/nn/fe_activations.c",
    "src/nn/fe_attention.c",
    "src/fe_engine.c",
    "src/nn/fe_gru.c",
    "src/nn/fe_qgemm.c",
    "src/nn/fe_sgemm.c",
    "src/fe_stft.c",
    "src/nn/fe_vec.c",
];

const X86_AVXVNNI_SRCS: &[&str] = &["src/qgemm/x86/qgemm_avxvnni.c"];

const X86_AVX512VNNI_SRCS: &[&str] = &["src/qgemm/x86/qgemm_avx512vnni.c", "src/fft/fft_avx512.c"];

const ARM_BASE_SRCS: &[&str] = &[
    "src/fe_engine.c",
    "src/fe_fft.c",
    "src/fe_pipeline.c",
    "src/fe_profile.c",
    "src/fe_stft.c",
    "src/fe_weights.c",
    "src/nn/fe_activations.c",
    "src/nn/fe_attention.c",
    "src/nn/fe_conv.c",
    "src/nn/fe_gru.c",
    "src/nn/fe_qgemm.c",
    "src/nn/fe_sgemm.c",
    "src/nn/fe_vec.c",
    "src/qgemm/qgemm_dispatch.c",
    "src/qgemm/qgemm_pack.c",
    "src/qgemm/qgemm_quant.c",
    "src/winograd/fe_winograd.c",
    "src/qgemm/arm/cpu_arm.c",
    "src/qgemm/arm/qgemm_neon.c",
    "src/fft/fft_neon.c",
];

const ARM_DOTPROD_SRCS: &[&str] = &["src/qgemm/arm/qgemm_dotprod.c"];

const ARM_I8MM_SRCS: &[&str] = &["src/qgemm/arm/qgemm_i8mm.c"];

fn main() {
    println!("cargo:rustc-check-cfg=cfg(has_fast_enhancer)");

    if std::env::var_os("CARGO_FEATURE_WORKER").is_none() {
        return;
    }

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" && std::env::var_os("CARGO_FEATURE_SCREEN_CAPTURE").is_some() {
        build_linux_pipewire_wrap_shim();
    }

    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch != "x86_64" && target_arch != "aarch64" {
        println!("cargo:warning=faster-enhancer skipped: unsupported target arch '{target_arch}'");
        return;
    }

    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target = std::env::var("TARGET").unwrap_or_default();

    let msvc_clang = if target_env == "msvc" {
        match find_gnu_clang() {
            Some(clang) => Some(clang),
            None => {
                println!(
                    "cargo:warning=faster-enhancer skipped on MSVC: GNU-driver clang not found"
                );
                return;
            }
        }
    } else {
        None
    };

    emit_rerun_if_changed(Path::new(VENDOR_ROOT));

    let mut objects = Vec::new();
    match target_arch.as_str() {
        "x86_64" => {
            objects.extend(compile_group(
                X86_BASE_SRCS,
                &[],
                msvc_clang.as_deref(),
                &target,
            ));
            objects.extend(compile_group(
                X86_AVX2_SRCS,
                &["-mavx2", "-mfma"],
                msvc_clang.as_deref(),
                &target,
            ));
            objects.extend(compile_group(
                X86_AVX2_F16C_SRCS,
                &["-mavx2", "-mfma", "-mf16c"],
                msvc_clang.as_deref(),
                &target,
            ));
            objects.extend(compile_group(
                X86_AVXVNNI_SRCS,
                &["-mavx2", "-mfma", "-mavxvnni"],
                msvc_clang.as_deref(),
                &target,
            ));
            objects.extend(compile_group(
                X86_AVX512VNNI_SRCS,
                &[
                    "-mavx2",
                    "-mfma",
                    "-mavx512f",
                    "-mavx512bw",
                    "-mavx512vl",
                    "-mavx512vnni",
                ],
                msvc_clang.as_deref(),
                &target,
            ));
        }
        "aarch64" => {
            objects.extend(compile_group(
                ARM_BASE_SRCS,
                &[],
                msvc_clang.as_deref(),
                &target,
            ));
            objects.extend(compile_group(
                ARM_DOTPROD_SRCS,
                &["-march=armv8.2-a+dotprod"],
                msvc_clang.as_deref(),
                &target,
            ));
            objects.extend(compile_group(
                ARM_I8MM_SRCS,
                &["-march=armv8.6-a+dotprod+i8mm"],
                msvc_clang.as_deref(),
                &target,
            ));
        }
        _ => return,
    }

    // Archive all object files into a single static library so cross-TU calls
    // between baseline dispatchers and ISA-specialized kernels link cleanly
    // regardless of linker archive ordering.
    let mut archive = cc::Build::new();
    if let Some(clang) = msvc_clang.as_deref() {
        archive.compiler(clang);
    }
    archive.objects(objects);
    archive.compile("fe");

    if target_os != "windows" {
        println!("cargo:rustc-link-lib=m");
    }
    println!("cargo:rustc-cfg=has_fast_enhancer");
}

fn compile_group(
    rel_files: &[&str],
    extra_flags: &[&str],
    msvc_clang: Option<&Path>,
    target: &str,
) -> Vec<PathBuf> {
    let vendor = Path::new(VENDOR_ROOT);
    let mut build = cc::Build::new();
    build
        .include(vendor.join("include"))
        .include(vendor.join("src"))
        .include(vendor.join("src/internal"))
        .opt_level(3)
        .define("NDEBUG", None)
        .warnings(false);

    if let Some(clang) = msvc_clang {
        build.compiler(clang);
        if !target.is_empty() {
            build.flag(format!("--target={target}"));
        }
    }

    for flag in COMMON_FLAGS {
        build.flag(flag);
    }
    for flag in extra_flags {
        build.flag(flag);
    }
    for rel in rel_files {
        build.file(vendor.join(rel));
    }

    build.compile_intermediates()
}

fn find_gnu_clang() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in ["clang.exe", "clang"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let default_llvm = PathBuf::from(r"C:\Program Files\LLVM\bin\clang.exe");
    if default_llvm.is_file() {
        return Some(default_llvm);
    }
    None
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

fn emit_rerun_if_changed(vendor: &Path) {
    let include_h = vendor.join("include/fe.h");
    if include_h.exists() {
        println!("cargo:rerun-if-changed={}", include_h.display());
    }
    let weights = vendor.join("weights/fe.q8");
    if weights.exists() {
        println!("cargo:rerun-if-changed={}", weights.display());
    }
    emit_dir_rerun(&vendor.join("src"));
}

fn emit_dir_rerun(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            emit_dir_rerun(&path);
        } else if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("c" | "h" | "inl")
        ) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}
