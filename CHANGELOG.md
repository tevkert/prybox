# Changelog

All notable changes to prybox are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and prybox uses [Semantic Versioning](https://semver.org/).

## [0.2.1] - 2026-12-04

### Changed

- The README shows a recorded demo, and its manual installation step asks for prybox 0.2.

## [0.2.0] - 2026-12-04

### Changed

- prybox now depends on `laravel-rust` 0.2. Apps still on `laravel-rust` 0.1 keep using prybox 0.1, which works with 0.1.0 through 0.1.6.
- `cargo prybox install` adds the prybox made for the app's `laravel-rust`: prybox 0.1 for `laravel-rust` 0.1, prybox 0.2 for 0.2. It stops with a message for a `laravel-rust` series it doesn't know.

## [0.1.0] - 2026-12-03

The first release.

### Added

- **A REPL** for Laravel for Rust apps, `cargo pry` or `./app pry`:
  - JavaScript on an embedded QuickJS engine, with top-level `await` and variables kept across inputs;
  - completion for globals, tables, columns, jobs, and commands;
  - history, and slash commands.
- **Headless runs** for scripts and coding agents:
  - `-e`, script files, and stdin;
  - `--json` with a versioned envelope and exit codes;
  - `--describe`, and `--serve` for one session over JSON lines;
  - `--timeout`, and Ctrl+C that cancels a running script.
- **Safety modes:**
  - `--read-only` refuses writes and rolls back each input. It is the default when `APP_ENV=production`.
  - `--dry-run` runs database writes and then rolls them back. It records mail, notifications, SMS, broadcasts, and HTTP requests instead of sending them.
  - Both cover every connection a script uses. An audit hook sees every evaluation.
- **Your app's code in scripts:**
  - `prybox::discover!()` finds models (with relations, scopes, factories, and methods), container services, jobs, events, notifications, and config sections.
  - `#[prybox::expose]` exposes any other function or `impl` block.
- **The scripting API:**
  - model queries and writes that run your hooks and events;
  - raw table queries on `db`, with joins, groups, aggregates, and raw SQL;
  - paging with `chunk` and `chunkById`, and transactions;
  - in-process requests to your routes;
  - cache, queue, events, notifications, storage, HTTP, Redis, and `config()`, with secrets hidden.
- **`cargo prybox install`:**
  - adds prybox to an app with the same database features as its `laravel-rust`;
  - registers the service provider and adds `discover!()`;
  - writes an agent skill.
- **Supported databases:** SQLite, PostgreSQL, MySQL, and MariaDB, on `laravel-rust` 0.1 (tested with 0.1.0 through 0.1.4).

[0.2.1]: https://github.com/tevkert/prybox/releases/tag/v0.2.1
[0.2.0]: https://github.com/tevkert/prybox/releases/tag/v0.2.0
[0.1.0]: https://github.com/tevkert/prybox/releases/tag/v0.1.0
