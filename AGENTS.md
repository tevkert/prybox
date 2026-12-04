# prybox

A tinker-style REPL and scripting console for Laravel for Rust (`laravel-rust`) apps. The
workspace holds the library (`prybox/`), its macros (`prybox-macros/`), the installer
(`cargo-prybox/`), and a demo app whose integration tests cover the library
(`examples/demo-app/tests/prybox.rs`).

## Skills

- `upgrading-laravel-rust` (`.agents/skills/upgrading-laravel-rust/SKILL.md`): upgrade
  `laravel-rust` and apply the release's upgrade guide. prybox is a library, so the bump goes in
  both `prybox/Cargo.toml` and `examples/demo-app/Cargo.toml`, and a new `laravel-rust` minor
  series means a new prybox minor release.
