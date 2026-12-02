//! Finding the app's package and running Cargo, shared by `cargo prybox` and `cargo pry`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value as Json;

/// The `cargo` that ran us, or the one on the `PATH`.
#[must_use]
pub fn cargo() -> Command {
    Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

/// The nearest Cargo.toml, as Cargo itself would find it.
pub fn locate_manifest() -> Result<PathBuf, String> {
    let output = cargo()
        .args(["locate-project", "--message-format", "plain"])
        .output()
        .map_err(|error| format!("can't run cargo: {error}"))?;
    if !output.status.success() {
        return Err(
            "there's no Cargo.toml here or above; run this in your app's directory, or pass --manifest-path".into(),
        );
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
}

/// The package that `manifest` describes, from `cargo metadata`.
pub fn package_of(manifest: &Path) -> Result<Json, String> {
    let output = cargo()
        .args(["metadata", "--format-version", "1", "--no-deps", "--manifest-path"])
        .arg(manifest)
        .output()
        .map_err(|error| format!("can't run `cargo metadata`: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`cargo metadata` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let metadata: Json = serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
    let packages = metadata["packages"].as_array().cloned().unwrap_or_default();

    let same_manifest = |package: &&Json| {
        package["manifest_path"]
            .as_str()
            .and_then(|path| Path::new(path).canonicalize().ok())
            .as_deref()
            == Some(manifest)
    };
    if let Some(package) = packages.iter().find(same_manifest) {
        return Ok(package.clone());
    }

    // A virtual workspace manifest: point at the Laravel app among its members...
    let apps: Vec<&str> = packages
        .iter()
        .filter(|package| {
            package["dependencies"]
                .as_array()
                .is_some_and(|deps| deps.iter().any(|d| d["name"] == "laravel-rust"))
        })
        .filter_map(|package| package["manifest_path"].as_str())
        .collect();
    match apps.as_slice() {
        [only] => package_of(&PathBuf::from(only)),
        [] => Err(format!(
            "{} is a workspace with no Laravel for Rust app in it",
            manifest.display()
        )),
        many => Err(format!(
            "this workspace has several Laravel for Rust apps; pick one with --manifest-path:\n  {}",
            many.join("\n  ")
        )),
    }
}

/// Every `.rs` file under `directory`.
pub fn collect_rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}
