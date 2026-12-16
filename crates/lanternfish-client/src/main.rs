//! The `lfrg` binary (design `docs/design/rg-client.md`).

fn main() {
    let mut sys = lanternfish_client::RealSys::new();
    let mut argv = Vec::new();
    for a in std::env::args_os() {
        match a.into_string() {
            Ok(s) => argv.push(s),
            Err(_) => {
                eprintln!("lfrg: arguments must be UTF-8 (the server searches UTF-8 text)");
                std::process::exit(lanternfish_client::EXIT_ERROR);
            }
        }
    }
    let code = lanternfish_client::run(argv, &mut sys);
    let _ = lanternfish_client::Sys::out(&mut sys).flush();
    std::process::exit(code);
}
