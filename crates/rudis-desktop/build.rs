use std::path::Path;

fn main() {
    println!("cargo:rerun-if-env-changed=RUDIS_WINDOWS_RESOURCE");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Ok(resource_path) = std::env::var("RUDIS_WINDOWS_RESOURCE") else {
        return;
    };
    let trimmed = resource_path.trim();
    if trimmed.is_empty() {
        return;
    }
    let path = Path::new(trimmed);
    if path.is_file() {
        println!("cargo:rerun-if-changed={trimmed}");
        println!("cargo:rustc-link-arg-bin=rudis-desktop={trimmed}");
    }
}
