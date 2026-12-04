//! `cargo prybox install`: add the prybox console to a Laravel for Rust application.
//!
//! Cargo runs any program named `cargo-<name>` on the `PATH` as `cargo <name>`, so after
//! `cargo install cargo-prybox`, `cargo prybox install` runs this binary.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use cargo_prybox::project::{cargo, collect_rust_files, locate_manifest, package_of};
use cargo_prybox::{
    SourceEdit, add_agents_note, add_discover_macro, add_provider, agent_skill, feature_drift, mentions_prybox,
    mirrored_features, provider_expression,
};
use serde_json::Value as Json;

const HELP: &str = "\
Add the prybox console to a Laravel for Rust application.

Usage: cargo prybox install [OPTIONS]
       cargo pry [PRY ARGUMENTS]     (open the console: see `cargo pry --help`)

It adds the `prybox` dependency, with the same database, redis, and s3 features as the
app's `laravel-rust` dependency, and registers prybox's service provider where the app calls
`Application::configure()`. It adds `prybox::discover!();` to `src/lib.rs` (or `src/main.rs`),
which makes the app's models, jobs, services, events, and notifications available to scripts,
and writes an agent skill to `.agents/skills/prybox/SKILL.md`. Running it again changes
nothing, except to refresh a skill it wrote for an older version.

Options:
      --manifest-path <PATH>  The app's Cargo.toml (default: the one for the current directory)
      --command-name <NAME>   Name the console command, such as `tinker` (default: `pry`)
      --version <VERSION>     The prybox version to depend on (default: this helper's version)
      --path <DIR>            Depend on a local checkout of prybox instead of crates.io
      --git <URL>             Depend on a git repository of prybox instead of crates.io
      --branch <BRANCH>       With --git: the branch to use
      --dry-run               Show what would change without changing anything
  -h, --help                  Print this help
";

#[derive(Debug, Default)]
struct Options {
    manifest_path: Option<PathBuf>,
    command_name: Option<String>,
    version: Option<String>,
    path: Option<PathBuf>,
    git: Option<String>,
    branch: Option<String>,
    dry_run: bool,
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `cargo prybox install` runs `cargo-prybox prybox install`...
    if args.first().is_some_and(|arg| arg == "prybox") {
        args.remove(0);
    }

    match args.first().map(String::as_str) {
        Some("run") => cargo_prybox::launch::main(args[1..].to_vec()),
        Some("install") => match parse(&args[1..]).and_then(install) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        },
        None | Some("-h" | "--help" | "help") => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("-V" | "--version") => {
            println!("cargo-prybox {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("error: unknown command `{other}`\n\n{HELP}");
            ExitCode::from(2)
        }
    }
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| args.next().cloned())
                .ok_or_else(|| format!("`{flag}` needs a value"))
        };
        match flag {
            "--manifest-path" => options.manifest_path = Some(PathBuf::from(value()?)),
            "--command-name" => options.command_name = Some(value()?),
            "--version" => options.version = Some(value()?),
            "--path" => options.path = Some(PathBuf::from(value()?)),
            "--git" => options.git = Some(value()?),
            "--branch" => options.branch = Some(value()?),
            "--dry-run" => options.dry_run = true,
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown option `{other}`; see `cargo prybox install --help`")),
        }
    }
    if options.path.is_some() && options.git.is_some() {
        return Err("pass either --path or --git, not both".into());
    }
    if options.branch.is_some() && options.git.is_none() {
        return Err("--branch only applies with --git".into());
    }
    Ok(options)
}

fn install(options: Options) -> Result<(), String> {
    let manifest = match &options.manifest_path {
        Some(path) => path
            .canonicalize()
            .map_err(|error| format!("can't find {}: {error}", path.display()))?,
        None => locate_manifest()?,
    };
    let package = package_of(&manifest)?;
    let name = package["name"].as_str().unwrap_or("the app").to_owned();
    // The agent files go where the user pointed, such as a workspace's root; the dependency and
    // the code edits go to the app's own package, which a workspace manifest may only name...
    let workspace_root = manifest.parent().unwrap_or(Path::new(".")).to_path_buf();
    let manifest = package["manifest_path"].as_str().map_or(manifest, PathBuf::from);

    let dependencies = package["dependencies"].as_array().cloned().unwrap_or_default();
    let laravel = dependencies
        .iter()
        .find(|dependency| dependency["name"] == "laravel-rust" && dependency["kind"].is_null())
        .ok_or_else(|| {
            format!(
                "`{name}` doesn't depend on `laravel-rust`, so it isn't a Laravel for Rust app ({})",
                manifest.display()
            )
        })?;
    let laravel_name = laravel["rename"].as_str().unwrap_or("laravel-rust").to_owned();
    let app_features = package["features"].as_object().cloned().unwrap_or_default();
    let app_drift = cargo_prybox::app_feature_drift(&app_features, &laravel_name);
    let laravel_features: Vec<String> = laravel["features"]
        .as_array()
        .map(|features| features.iter().filter_map(|f| f.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let features = mirrored_features(&laravel_features);
    let prybox_dependency = dependencies
        .iter()
        .find(|dependency| dependency["name"] == "prybox" && dependency["kind"].is_null());
    let has_prybox = prybox_dependency.is_some();
    let prybox_features: Vec<String> = prybox_dependency
        .and_then(|dependency| dependency["features"].as_array())
        .map(|features| features.iter().filter_map(|f| f.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();

    println!(
        "Installing prybox into `{name}`{}",
        if options.dry_run { " (dry run)" } else { "" }
    );

    // 1. The dependency...
    if has_prybox {
        // Keep prybox's features in step with the app's, such as after switching database
        // driver or adding Redis...
        let (missing, stale) = feature_drift(&features, &prybox_features);
        // ...a driver an app feature turns on is the app feature's business, not stale...
        let enabled_by_app = |feature: &String| {
            app_features
                .values()
                .flat_map(|enables| enables.as_array().into_iter().flatten())
                .filter_map(|entry| entry.as_str())
                .any(|entry| {
                    entry == format!("{laravel_name}/{feature}") || entry == format!("{laravel_name}?/{feature}")
                })
        };
        let stale: Vec<String> = stale.into_iter().filter(|feature| !enabled_by_app(feature)).collect();
        if missing.is_empty() {
            println!("  ✓ Cargo.toml already depends on prybox");
        } else {
            let mut add = cargo();
            add.arg("add")
                .arg("--manifest-path")
                .arg(&manifest)
                .arg("prybox")
                .arg("--features")
                .arg(missing.join(","));
            if options.dry_run {
                add.arg("--dry-run");
            }
            let output = add
                .output()
                .map_err(|error| format!("can't run `cargo add`: {error}"))?;
            if !output.status.success() {
                return Err(format!(
                    "`cargo add prybox` failed:\n{}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            println!(
                "  ✓ {} prybox's features to match the app: {}",
                if options.dry_run { "would add" } else { "added" },
                missing.join(", ")
            );
        }
        if !stale.is_empty() {
            println!(
                "  - prybox still enables {}, which the app's laravel-rust no longer does; remove {} from prybox's features in Cargo.toml",
                stale.join(", "),
                if stale.len() == 1 { "it" } else { "them" }
            );
        }
    } else {
        let mut add = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
        add.arg("add").arg("--manifest-path").arg(&manifest);
        match (&options.path, &options.git) {
            (Some(path), _) => {
                add.arg("prybox").arg("--path").arg(path);
            }
            (None, Some(git)) => {
                add.arg("prybox").arg("--git").arg(git);
                if let Some(branch) = &options.branch {
                    add.arg("--branch").arg(branch);
                }
            }
            (None, None) => {
                let own = env!("CARGO_PKG_VERSION");
                let version = match &options.version {
                    Some(version) => version.clone(),
                    None => match cargo_prybox::prybox_series(laravel["req"].as_str().unwrap_or("*"))? {
                        Some(series) if !own.starts_with(&format!("{series}.")) => {
                            println!("  - the app uses an older laravel-rust, so it gets prybox {series}");
                            series.to_owned()
                        }
                        _ => own.to_owned(),
                    },
                };
                add.arg(format!("prybox@{version}"));
            }
        }
        if !features.is_empty() {
            add.arg("--features").arg(features.join(","));
        }
        if options.dry_run {
            add.arg("--dry-run");
        }

        let output = add
            .output()
            .map_err(|error| format!("can't run `cargo add`: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let hint = if options.path.is_none() && options.git.is_none() {
                "\n\nIf prybox isn't on crates.io yet, point at a checkout with --path <dir> or --git <url>."
            } else {
                ""
            };
            return Err(format!("`cargo add prybox` failed:\n{}{hint}", stderr.trim()));
        }
        let features = if features.is_empty() {
            String::new()
        } else {
            format!(" with features {}", features.join(", "))
        };
        println!(
            "  ✓ {} the prybox dependency{features}",
            if options.dry_run { "would add" } else { "added" }
        );
    }

    // The drivers the app's own features turn on, which prybox needs in the same features...
    if !app_drift.is_empty() {
        let text = std::fs::read_to_string(&manifest).map_err(|error| format!("can't read Cargo.toml: {error}"))?;
        let mut edited = text.clone();
        for (app_feature, feature) in &app_drift {
            match cargo_prybox::add_app_feature(&edited, app_feature, &laravel_name, feature) {
                Some(next) => {
                    edited = next;
                    println!(
                        "  ✓ {}\"prybox/{feature}\" to the app's `{app_feature}` feature, beside laravel-rust's",
                        if options.dry_run { "would add " } else { "added " }
                    );
                }
                None => println!(
                    "  - add \"prybox/{feature}\" to the app's `{app_feature}` feature, which enables laravel-rust's"
                ),
            }
        }
        if edited != text && !options.dry_run {
            std::fs::write(&manifest, edited).map_err(|error| format!("can't write Cargo.toml: {error}"))?;
        }
    }

    // 2. The provider...
    let provider = provider_expression(options.command_name.as_deref());
    let source_file = find_configure_source(&package)?;
    let relative = source_file
        .strip_prefix(manifest.parent().unwrap_or(Path::new(".")))
        .unwrap_or(&source_file)
        .display()
        .to_string();
    let source = std::fs::read_to_string(&source_file).map_err(|error| format!("can't read {relative}: {error}"))?;

    // The app may register prybox somewhere else, such as through a helper in another file...
    let root = manifest.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut sources = Vec::new();
    collect_rust_files(&root.join("src"), &mut sources);
    let registered_elsewhere = sources
        .iter()
        .filter(|path| **path != source_file)
        .find(|path| std::fs::read_to_string(path).is_ok_and(|text| mentions_prybox(&text)));

    let edit = match registered_elsewhere {
        Some(path) => {
            let path = path.strip_prefix(&root).unwrap_or(path).display().to_string();
            println!("  ✓ {path} already registers prybox's provider, so {relative} is left as it is");
            SourceEdit::AlreadyInstalled
        }
        None => add_provider(&source, &provider),
    };

    match edit {
        SourceEdit::AlreadyInstalled if registered_elsewhere.is_some() => {}
        SourceEdit::AlreadyInstalled => println!("  ✓ {relative} already registers prybox"),
        SourceEdit::NotFound => {
            return Err(format!(
                "couldn't find `Application::configure()` in {relative}. Register prybox yourself:\n\n    \
                 .with_providers(|providers| {{ providers.add({provider}); }})"
            ));
        }
        SourceEdit::Edited { source: edited, change } => {
            if !options.dry_run {
                std::fs::write(&source_file, &edited).map_err(|error| format!("can't write {relative}: {error}"))?;
            }
            println!(
                "  ✓ {relative}: {}{change}",
                if options.dry_run { "would have " } else { "" }
            );
            print_added_lines(&source, &edited);
        }
    }

    // 3. The app's models, jobs, services, events, and notifications: one macro at the crate
    // root, where Laravel discovers the app's own registrations too...
    let crate_root = [root.join("src/lib.rs"), root.join("src/main.rs")]
        .into_iter()
        .find(|path| path.exists());
    if let Some(crate_root) = &crate_root {
        let relative = crate_root
            .strip_prefix(&root)
            .unwrap_or(crate_root)
            .display()
            .to_string();
        let source = std::fs::read_to_string(crate_root).map_err(|error| format!("can't read {relative}: {error}"))?;
        match add_discover_macro(&source) {
            SourceEdit::Edited { source: edited, change } => {
                if !options.dry_run {
                    std::fs::write(crate_root, &edited).map_err(|error| format!("can't write {relative}: {error}"))?;
                }
                println!(
                    "  ✓ {relative}: {}{change}",
                    if options.dry_run { "would have " } else { "" }
                );
                print_added_lines(&source, &edited);
            }
            _ => println!("  ✓ {relative} already lets scripts use the app's models, jobs, and services"),
        }
    }

    let detected = {
        let mut files = Vec::new();
        collect_rust_files(&root.join("src"), &mut files);
        files
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok())
            .find_map(|source| cargo_prybox::configured_command_name(&source))
    };
    let command = options.command_name.as_deref().or(detected.as_deref()).unwrap_or("pry");
    let binary = package["targets"]
        .as_array()
        .and_then(|targets| {
            targets
                .iter()
                .find(|t| t["kind"].as_array().is_some_and(|k| k.iter().any(|k| k == "bin")))
        })
        .and_then(|target| target["name"].as_str())
        .unwrap_or(&name)
        .to_owned();

    // 4. The agent skill...
    let skill_file = workspace_root.join(".agents/skills/prybox/SKILL.md");
    let fresh = agent_skill(&binary, command);
    let existing = std::fs::read_to_string(&skill_file).ok();
    let would = if options.dry_run { "would have " } else { "" };
    match cargo_prybox::skill_update(existing.as_deref(), &fresh) {
        cargo_prybox::SkillUpdate::Current => println!("  ✓ .agents/skills/prybox/SKILL.md is up to date"),
        cargo_prybox::SkillUpdate::Kept => {
            println!("  - .agents/skills/prybox/SKILL.md has your edits (no prybox marker), so it's left as is")
        }
        update => {
            if !options.dry_run {
                std::fs::create_dir_all(skill_file.parent().unwrap_or(&workspace_root))
                    .map_err(|error| error.to_string())?;
                std::fs::write(&skill_file, &fresh).map_err(|error| format!("can't write the agent skill: {error}"))?;
            }
            if update == cargo_prybox::SkillUpdate::Write {
                println!(
                    "  ✓ {would}added .agents/skills/prybox/SKILL.md, which teaches coding agents to query the app"
                );
            } else {
                println!("  ✓ {would}refreshed .agents/skills/prybox/SKILL.md for this version of prybox");
            }
        }
    }
    let agents_file = workspace_root.join("AGENTS.md");
    if let Ok(agents) = std::fs::read_to_string(&agents_file) {
        match add_agents_note(&agents) {
            SourceEdit::Edited { source: edited, change } => {
                if !options.dry_run {
                    std::fs::write(&agents_file, edited).map_err(|error| format!("can't write AGENTS.md: {error}"))?;
                }
                println!(
                    "  ✓ AGENTS.md: {}{change}",
                    if options.dry_run { "would have " } else { "" }
                );
            }
            _ => println!("  ✓ AGENTS.md already mentions prybox"),
        }
    }

    println!(
        "\nDone. Open the console with:\n\n    cargo pry                     while developing: builds if the code changed, then opens the console\n    ./{binary} {command}          in production: it's built into the binary you deploy\n\nScripts and agents: ./{binary} {command} -e 'await db.tables()' --json --read-only\n(`cargo pry` comes with this helper: `cargo install cargo-prybox` installs both.)"
    );
    Ok(())
}

/// The file that calls `Application::configure()`: `src/app.rs` in a standard app, or any other
/// source file of the package.
fn find_configure_source(package: &Json) -> Result<PathBuf, String> {
    let manifest = PathBuf::from(package["manifest_path"].as_str().unwrap_or_default());
    let root = manifest.parent().unwrap_or(Path::new(".")).to_path_buf();
    let conventional = root.join("src").join("app.rs");
    if contains_configure(&conventional) {
        return Ok(conventional);
    }

    let mut candidates = Vec::new();
    collect_rust_files(&root.join("src"), &mut candidates);
    candidates.sort();
    candidates
        .into_iter()
        .find(|path| contains_configure(path))
        .ok_or_else(|| {
            "couldn't find where the app calls `Application::configure()` under src/. Register prybox yourself:\n\n    \
             .with_providers(|providers| { providers.add(prybox::Prybox::provider()); })"
                .into()
        })
}

/// Whether code in the file, not a comment or a string, calls `Application::configure()`.
fn contains_configure(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|source| cargo_prybox::mentions_configure(&source))
}

/// Print the lines the edit added, with a `+`, so the user sees exactly what changed.
fn print_added_lines(before: &str, after: &str) {
    let before: Vec<&str> = before.lines().collect();
    let after: Vec<&str> = after.lines().collect();
    let prefix = before.iter().zip(&after).take_while(|(a, b)| a == b).count();
    let suffix = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    for line in &after[prefix..after.len().saturating_sub(suffix).max(prefix)] {
        println!("      + {line}");
    }
}
