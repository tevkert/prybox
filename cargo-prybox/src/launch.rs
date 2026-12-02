//! `cargo pry`: build the app if its code changed, then open its prybox console, fast.
//!
//! `cargo run -- pry` works, but on some platforms it starts slowly every time. Recent Cargo
//! versions replace the app's binary with a fresh copy on every build, even when nothing was
//! recompiled. macOS scans every new executable before its first run, which adds about two
//! seconds to each `cargo run`. Other platforms with on-access scanners behave the same way.
//!
//! `cargo pry` keeps its own hard link to the binary and replaces the link only when the build
//! really changed (the copy keeps the original's size and modification time). The OS only
//! scans after a real rebuild, so starting the console is instant otherwise. Nothing on the
//! machine needs configuring, and it works the same on macOS, Linux, and Windows.

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use serde_json::Value as Json;

use crate::project::{cargo, collect_rust_files, locate_manifest, package_of};

const HELP: &str = "\
Open your Laravel for Rust app's prybox console, building the app first if its code changed.

Usage: cargo pry [LAUNCHER OPTIONS] [PRY ARGUMENTS]...

Everything after the launcher options goes to the console command, so these all work:
  cargo pry
  cargo pry -e 'await db.users.count()' --json --read-only
  cargo pry scripts/backfill.js --dry-run

Launcher options (they must come first):
      --manifest-path <PATH>  The app's Cargo.toml (default: the one for the current directory)
      --release               Build and run the release profile
      --command <NAME>        The console command's name (default: found in your code, or `pry`)
  -h, --help                  Print this help (use `cargo pry -- --help` for the console's help)
";

#[derive(Debug, Default)]
struct Options {
    manifest_path: Option<PathBuf>,
    release: bool,
    command: Option<String>,
    passthrough: Vec<String>,
}

/// Run `cargo pry` with the arguments after the program name.
#[must_use]
pub fn main(args: Vec<String>) -> ExitCode {
    match parse(args).and_then(run) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse(args: Vec<String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.peek().cloned() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag.to_owned(), Some(value.to_owned())),
            _ => (arg.clone(), None),
        };
        match flag.as_str() {
            "--manifest-path" | "--command" => {
                args.next();
                let value = inline
                    .or_else(|| args.next())
                    .ok_or_else(|| format!("`{flag}` needs a value"))?;
                if flag == "--manifest-path" {
                    options.manifest_path = Some(PathBuf::from(value));
                } else {
                    options.command = Some(value);
                }
            }
            "--release" => {
                args.next();
                options.release = true;
            }
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "--" => {
                args.next();
                break;
            }
            _ => break,
        }
    }
    options.passthrough = args.collect();
    Ok(options)
}

fn run(options: Options) -> Result<ExitCode, String> {
    // Asking Cargo about the project (`cargo metadata`) costs more than the build check itself,
    // so in the usual case, a package's own directory, read its Cargo.toml directly...
    let (manifest, package_name) = match &options.manifest_path {
        Some(path) => {
            let path = path
                .canonicalize()
                .map_err(|error| format!("can't find {}: {error}", path.display()))?;
            let name = package_name(&path);
            (path, name)
        }
        None => match nearest_package_manifest() {
            Some(found) => found,
            None => {
                let manifest = locate_manifest()?;
                let package = package_of(&manifest)?;
                let manifest = PathBuf::from(package["manifest_path"].as_str().unwrap_or_default());
                let name = package["name"].as_str().map(str::to_owned);
                (manifest, name)
            }
        },
    };
    let root = manifest.parent().unwrap_or(Path::new(".")).to_path_buf();
    let command = match options.command.clone() {
        Some(command) => command,
        None => configured_command(&root).unwrap_or_else(|| "pry".into()),
    };

    let executable = build(&manifest, package_name.as_deref(), options.release)?;
    let stable = stable_link(&executable)?;

    let mut console = std::process::Command::new(&stable);
    console.arg(&command).args(&options.passthrough);
    exec(console)
}

/// The nearest Cargo.toml above the current directory that declares a package, and its name.
fn nearest_package_manifest() -> Option<(PathBuf, Option<String>)> {
    let mut directory = std::env::current_dir().ok()?;
    loop {
        let manifest = directory.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            // A workspace-only manifest has no package to run: let Cargo find the app...
            if !text.lines().any(|line| line.trim() == "[package]") {
                return None;
            }
            return Some((manifest, package_name_in(&text)));
        }
        if !directory.pop() {
            return None;
        }
    }
}

fn package_name(manifest: &Path) -> Option<String> {
    package_name_in(&std::fs::read_to_string(manifest).ok()?)
}

/// The `name` in a manifest's `[package]` table.
fn package_name_in(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package {
            if let Some(value) = line
                .strip_prefix("name")
                .map(str::trim_start)
                .and_then(|rest| rest.strip_prefix('='))
            {
                return Some(value.trim().trim_matches('"').to_owned());
            }
        }
    }
    None
}

/// The name the app gave the command with `.command_name("..")`, if it renamed it.
fn configured_command(root: &Path) -> Option<String> {
    let mut files = Vec::new();
    collect_rust_files(&root.join("src"), &mut files);
    files
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .find_map(|source| crate::configured_command_name(&source))
}

/// Build the package's binaries if needed, and return the path Cargo reports for the app's.
fn build(manifest: &Path, package: Option<&str>, release: bool) -> Result<PathBuf, String> {
    let mut command = cargo();
    command
        .args([
            "build",
            "--quiet",
            "--bins",
            "--message-format=json-render-diagnostics",
            "--manifest-path",
        ])
        .arg(manifest)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if release {
        command.arg("--release");
    }

    // A no-op build takes a fraction of a second; say something only when it's compiling...
    let (finished, waiting) = std::sync::mpsc::channel::<()>();
    let notice = std::thread::spawn(move || {
        if waiting.recv_timeout(Duration::from_millis(700)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            eprintln!("Building the app...");
        }
    });

    let mut child = command.spawn().map_err(|error| format!("can't run cargo: {error}"))?;
    let manifest_directory = manifest.parent().map(Path::to_path_buf);
    let mut binaries: Vec<(String, PathBuf)> = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Ok(message) = serde_json::from_str::<Json>(&line) else {
                continue;
            };
            if message["reason"] != "compiler-artifact" {
                continue;
            }
            // Only this package's binaries, not those of its path dependencies...
            let ours = message["manifest_path"]
                .as_str()
                .and_then(|path| Path::new(path).parent().map(Path::to_path_buf))
                .is_some_and(|directory| Some(&directory) == manifest_directory.as_ref());
            if let (true, Some(path), Some(name)) =
                (ours, message["executable"].as_str(), message["target"]["name"].as_str())
            {
                binaries.push((name.to_owned(), PathBuf::from(path)));
            }
        }
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    let _ = finished.send(());
    let _ = notice.join();

    if !status.success() {
        return Err("the app didn't compile; fix the errors above and run `cargo pry` again".into());
    }
    match binaries.as_slice() {
        [] => Err("the app has no binary to run".into()),
        [(_, only)] => Ok(only.clone()),
        many => many
            .iter()
            .find(|(name, _)| Some(name.as_str()) == package)
            .map(|(_, path)| path.clone())
            .ok_or_else(|| {
                let names: Vec<&str> = many.iter().map(|(name, _)| name.as_str()).collect();
                format!(
                    "the app has several binaries ({}); keep one, or name the app's after the package",
                    names.join(", ")
                )
            }),
    }
}

/// A link to `executable` that stays the same file until the build changes.
///
/// The link lives next to the binary, in `.prybox/`. When the binary's size and modification
/// time still match the link's, the link is current and stays. Otherwise it's replaced with a
/// hard link to the new binary, or a copy where hard links aren't possible.
fn stable_link(executable: &Path) -> Result<PathBuf, String> {
    let directory = executable.parent().unwrap_or(Path::new(".")).join(".prybox");
    let link = directory.join(executable.file_name().unwrap_or_default());

    let identity = |path: &Path| {
        std::fs::metadata(path)
            .ok()
            .map(|metadata| (metadata.len(), metadata.modified().ok()))
    };
    let current = identity(executable).ok_or_else(|| format!("{} is missing", executable.display()))?;
    if identity(&link) == Some(current) {
        return Ok(link);
    }

    std::fs::create_dir_all(&directory).map_err(|error| format!("can't create {}: {error}", directory.display()))?;
    // Made under a name of this process's own, then renamed over the link, so two launches at
    // once never write to a link the other made, which may be the binary itself...
    let staged = directory.join(format!(
        "{}.{}",
        executable.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&staged);
    if std::fs::hard_link(executable, &staged).is_err() {
        std::fs::copy(executable, &staged)
            .map_err(|error| format!("can't copy the binary to {}: {error}", staged.display()))?;
        let modified = std::fs::metadata(executable).and_then(|metadata| metadata.modified());
        if let (Ok(modified), Ok(file)) = (modified, std::fs::File::options().write(true).open(&staged)) {
            let _ = file.set_modified(modified);
        }
    }
    if let Err(error) = std::fs::rename(&staged, &link) {
        let _ = std::fs::remove_file(&staged);
        return Err(format!("can't place the binary at {}: {error}", link.display()));
    }
    Ok(link)
}

/// Replace this process with the console, so it owns the terminal and gets Ctrl+C directly.
#[cfg(unix)]
fn exec(mut command: std::process::Command) -> Result<ExitCode, String> {
    use std::os::unix::process::CommandExt as _;

    let error = command.exec();
    Err(format!("can't start the app: {error}"))
}

/// Windows has no `exec`: run the console, and pass its exit code on.
#[cfg(not(unix))]
fn exec(mut command: std::process::Command) -> Result<ExitCode, String> {
    let status = command
        .status()
        .map_err(|error| format!("can't start the app: {error}"))?;
    Ok(ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn launcher_options_come_first_and_the_rest_passes_through() {
        let options = parse(args(&["--release", "--command=tinker", "-e", "1", "--json"])).unwrap();
        assert!(options.release);
        assert_eq!(options.command.as_deref(), Some("tinker"));
        assert_eq!(options.passthrough, ["-e", "1", "--json"]);

        let options = parse(args(&["-e", "--release"])).unwrap();
        assert!(
            !options.release,
            "after the first console argument, everything is the console's"
        );
        assert_eq!(options.passthrough, ["-e", "--release"]);

        let options = parse(args(&["--", "--help"])).unwrap();
        assert_eq!(options.passthrough, ["--help"]);
    }

    #[test]
    fn reads_the_package_name() {
        let manifest = "[package]\nname = \"bookshop\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"app\"\n";
        assert_eq!(package_name_in(manifest).as_deref(), Some("bookshop"));
        assert_eq!(package_name_in("[workspace]\nmembers = []\n"), None);
    }

    #[test]
    fn the_link_follows_the_build() {
        let directory = std::env::temp_dir().join(format!("cargo-pry-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("app");

        std::fs::write(&binary, b"build one").unwrap();
        let link = stable_link(&binary).unwrap();
        assert_eq!(std::fs::read(&link).unwrap(), b"build one");

        // Cargo's fresh copy of an unchanged build: same size and time, so the link stays...
        let modified = std::fs::metadata(&binary).unwrap().modified().unwrap();
        std::fs::remove_file(&binary).unwrap();
        std::fs::write(&binary, b"build one").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&binary)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let before = std::fs::metadata(&link).unwrap().modified().unwrap();
        assert_eq!(stable_link(&binary).unwrap(), link);
        assert_eq!(std::fs::metadata(&link).unwrap().modified().unwrap(), before);

        // A real rebuild replaces it...
        std::fs::remove_file(&binary).unwrap();
        std::fs::write(&binary, b"build number two").unwrap();
        let link = stable_link(&binary).unwrap();
        assert_eq!(std::fs::read(&link).unwrap(), b"build number two");

        std::fs::remove_dir_all(&directory).unwrap();
    }
}
