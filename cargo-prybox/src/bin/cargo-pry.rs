//! `cargo pry`: open the app's prybox console, building the app first if its code changed.

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // Cargo runs `cargo pry ...` as `cargo-pry pry ...`...
    if args.first().is_some_and(|arg| arg == "pry") {
        args.remove(0);
    }
    cargo_prybox::launch::main(args)
}
