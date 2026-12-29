fn main() {
    if let Err(err) = rudis_server::run_cli() {
        eprintln!("rudis-server error: {err}");
        std::process::exit(1);
    }
}
