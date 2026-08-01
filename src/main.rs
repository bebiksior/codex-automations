fn main() {
    if let Err(error) = codex_automations::run() {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}
