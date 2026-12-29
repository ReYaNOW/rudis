//! Builds the `Icon` enum and its SVG primitives from `src/icons/icons.txt`.
//! The parser and code generator live in `src/icons/parse.rs`, shared with
//! tests; a key without a path or an unknown SVG element stops the build.

#[path = "src/icons/parse.rs"]
mod parse;

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=src/icons/icons.txt");
    println!("cargo:rerun-if-changed=src/icons/parse.rs");
    let source = match std::fs::read_to_string("src/icons/icons.txt") {
        Ok(s) => s,
        Err(e) => fail(&format!("cannot read src/icons/icons.txt: {e}")),
    };
    let code = match parse::generate(&source) {
        Ok(c) => c,
        Err(e) => fail(&format!("src/icons/icons.txt: {e}")),
    };
    let out_dir = match std::env::var("OUT_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(e) => fail(&format!("OUT_DIR is not set: {e}")),
    };
    let out = out_dir.join("icons_gen.rs");
    if let Err(e) = std::fs::write(&out, code) {
        fail(&format!("cannot write {}: {e}", out.display()));
    }
}

fn fail(message: &str) -> ! {
    eprintln!("error: {message}");
    std::process::exit(1);
}
