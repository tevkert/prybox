//! The pieces of `cargo prybox install` that don't touch the file system or run Cargo, so they
//! can be tested on their own, plus the helpers both commands share.

pub mod launch;
pub mod project;

/// The `laravel-rust` features that prybox mirrors, so prybox's bindings match the app's drivers.
pub const MIRRORED_FEATURES: &[&str] = &["database-sqlite", "database-mysql", "database-postgres", "redis", "s3"];

/// The prybox features to enable for an app whose `laravel-rust` dependency has `features`.
#[must_use]
pub fn mirrored_features<S: AsRef<str>>(features: &[S]) -> Vec<String> {
    MIRRORED_FEATURES
        .iter()
        .filter(|feature| features.iter().any(|enabled| enabled.as_ref() == **feature))
        .map(|feature| (*feature).to_owned())
        .collect()
}

/// Each `laravel-rust` series prybox supports, with the prybox series built on it. A build has one
/// `laravel-rust`, so an app needs the prybox made for its series.
pub const SERIES: &[(&str, &str)] = &[("0.1", "0.1"), ("0.2", "0.2")];

/// The series a version requirement such as `^0.1.4`, `0.2`, or `=0.2.0` picks: `0.1` for a 0.x
/// requirement, `1` for 1.x. `None` when the requirement has no single lowest version, such as
/// `*` or `>=0.1, <0.3`.
#[must_use]
pub fn requirement_series(requirement: &str) -> Option<String> {
    let requirement = requirement.trim();
    if requirement.contains(',') {
        return None;
    }
    let version = requirement
        .strip_prefix(['^', '=', '~'])
        .unwrap_or(requirement)
        .trim_start();
    let mut parts = version.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    if major > 0 {
        return Some(major.to_string());
    }
    let minor: u64 = parts.next()?.parse().ok()?;
    Some(format!("0.{minor}"))
}

/// The prybox series for an app whose `laravel-rust` requirement is `requirement`: `Ok(None)`
/// when the requirement doesn't name a series, and an error for a series prybox doesn't support.
pub fn prybox_series(requirement: &str) -> Result<Option<&'static str>, String> {
    let Some(series) = requirement_series(requirement) else {
        return Ok(None);
    };
    SERIES
        .iter()
        .find(|(laravel, _)| *laravel == series)
        .map(|(_, prybox)| Some(*prybox))
        .ok_or_else(|| {
            let supported: Vec<&str> = SERIES.iter().map(|(laravel, _)| *laravel).collect();
            format!(
                "the app uses laravel-rust {series}, and this cargo-prybox knows prybox for laravel-rust {} only; \
                 update it with `cargo install cargo-prybox`, or pick a prybox with --version",
                supported.join(" and ")
            )
        })
}

/// The mirrored features each of the app's own `[features]` enables on laravel-rust, as
/// `(app feature, mirrored feature)`, when that app feature doesn't enable it on prybox too.
/// `laravel` is the dependency's name in the manifest, which a rename may change.
#[must_use]
pub fn app_feature_drift(
    features: &serde_json::Map<String, serde_json::Value>,
    laravel: &str,
) -> Vec<(String, String)> {
    let mut drift = Vec::new();
    for (feature, enables) in features {
        let enables: Vec<&str> = enables
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        for mirrored in MIRRORED_FEATURES {
            let on = |dependency: &str| {
                enables.iter().any(|entry| {
                    *entry == format!("{dependency}/{mirrored}") || *entry == format!("{dependency}?/{mirrored}")
                })
            };
            if on(laravel) && !on("prybox") {
                drift.push((feature.clone(), (*mirrored).to_owned()));
            }
        }
    }
    drift
}

/// `manifest` with `"prybox/<feature>"` added after `"<laravel>/<feature>"` in the app feature
/// `app_feature`, or `None` when that entry isn't there to follow.
#[must_use]
pub fn add_app_feature(manifest: &str, app_feature: &str, laravel: &str, feature: &str) -> Option<String> {
    let section = manifest
        .find("\n[features]")
        .map(|at| at + 1)
        .or_else(|| manifest.starts_with("[features]").then_some(0))?;
    let body = section + "[features]".len();
    let end = manifest[body..].find("\n[").map_or(manifest.len(), |at| body + at);
    // The feature's own `name = [..]`, up to the next key...
    let key = manifest[body..end].lines().scan(body, |offset, line| {
        let start = *offset;
        *offset += line.len() + 1;
        Some((start, line))
    });
    let mut start = None;
    let mut stop = end;
    for (at, line) in key {
        let name = line.split('=').next().unwrap_or("").trim().trim_matches('"');
        if line.contains('=') && !line.trim_start().starts_with('"') && !line.trim_start().starts_with('#') {
            if start.is_some() {
                stop = at;
                break;
            }
            if name == app_feature {
                start = Some(at);
            }
        }
    }
    let start = start?;
    for entry in [format!("\"{laravel}/{feature}\""), format!("\"{laravel}?/{feature}\"")] {
        if let Some(at) = manifest[start..stop].find(&entry) {
            let insert = start + at + entry.len();
            return Some(format!(
                "{}, \"prybox/{feature}\"{}",
                &manifest[..insert],
                &manifest[insert..]
            ));
        }
    }
    None
}

/// How prybox's features differ from the ones the app needs: those to add, and mirrored features
/// prybox still enables that the app's `laravel-rust` dropped.
#[must_use]
pub fn feature_drift(wanted: &[String], current: &[String]) -> (Vec<String>, Vec<String>) {
    let missing = wanted
        .iter()
        .filter(|feature| !current.contains(feature))
        .cloned()
        .collect();
    let stale = current
        .iter()
        .filter(|feature| MIRRORED_FEATURES.contains(&feature.as_str()) && !wanted.contains(feature))
        .cloned()
        .collect();
    (missing, stale)
}

/// The expression that builds prybox's service provider.
#[must_use]
pub fn provider_expression(command_name: Option<&str>) -> String {
    match command_name {
        None | Some("pry") => "prybox::Prybox::provider()".to_owned(),
        Some(name) => format!("prybox::Prybox::configure().command_name({name:?}).build()"),
    }
}

/// Add `prybox::discover!();` to the crate root (`src/lib.rs`, or `src/main.rs` for an app
/// without a library), so scripts can use the app's models, jobs, services, events, and
/// notifications.
#[must_use]
pub fn add_discover_macro(source: &str) -> SourceEdit {
    add_macro(
        source,
        "discover",
        "Lets prybox scripts use the app: its models, jobs, services, events, and notifications.",
    )
}

fn add_macro(source: &str, name: &str, comment: &str) -> SourceEdit {
    // `discover!(`, not `other_discover!(`...
    let needle = format!("{name}!(");
    let mut from = 0;
    while let Some(at) = find_code(source, &needle, from) {
        let before = source[..at].chars().next_back();
        if !before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            return SourceEdit::AlreadyInstalled;
        }
        from = at + needle.len();
    }
    let mut edited = source.trim_end().to_owned();
    edited.push_str(&format!("\n\n// {comment}\nprybox::{name}!();\n"));
    SourceEdit::Edited {
        source: edited,
        change: format!("added `prybox::{name}!();`"),
    }
}

/// The agent skill that teaches coding agents to use prybox, for an app whose binary is `binary`
/// and whose console command is `command`.
#[must_use]
pub fn agent_skill(binary: &str, command: &str) -> String {
    include_str!("../templates/SKILL.md")
        .replace("{{BINARY}}", binary)
        .replace("{{COMMAND}}", command)
        .replace("{{VERSION}}", env!("CARGO_PKG_VERSION"))
}

/// The marker that says the installer wrote the skill and may refresh it.
const SKILL_MARKER: &str = "<!-- prybox-skill ";

/// What installing does to the agent skill.
#[derive(Debug, PartialEq, Eq)]
pub enum SkillUpdate {
    /// There's none yet: write it.
    Write,
    /// The installer wrote it, and this version's differs: write it again.
    Refresh,
    /// It's already this version's.
    Current,
    /// Someone removed the marker to keep their edits: leave it.
    Kept,
}

/// Whether to write the agent skill, given the file there now, if any, and this version's.
#[must_use]
pub fn skill_update(existing: Option<&str>, fresh: &str) -> SkillUpdate {
    match existing {
        None => SkillUpdate::Write,
        Some(existing) if existing == fresh => SkillUpdate::Current,
        Some(existing) if existing.contains(SKILL_MARKER) => SkillUpdate::Refresh,
        Some(_) => SkillUpdate::Kept,
    }
}

/// Point `AGENTS.md` at the prybox skill, unless it already mentions prybox.
#[must_use]
pub fn add_agents_note(agents: &str) -> SourceEdit {
    if agents.contains("prybox") {
        return SourceEdit::AlreadyInstalled;
    }
    let mut edited = agents.trim_end().to_owned();
    edited.push_str(
        "\n\n## Querying the app\n\nTo look at real data, check the schema, or verify a change, query the app with prybox: \
         `cargo pry -e '<js>' --json --read-only`. See `.agents/skills/prybox/SKILL.md`.\n",
    );
    SourceEdit::Edited {
        source: edited,
        change: "pointed agents at the prybox skill".into(),
    }
}

/// The console's name, when the source renames it with `.command_name("..")`.
#[must_use]
pub fn configured_command_name(source: &str) -> Option<String> {
    let start = find_code(source, ".command_name(\"", 0)? + ".command_name(\"".len();
    let end = source[start..].find('"')?;
    Some(source[start..start + end].to_owned()).filter(|name| !name.is_empty())
}

/// What adding the provider to a source file did.
#[derive(Debug, PartialEq, Eq)]
pub enum SourceEdit {
    /// The file already registers prybox.
    AlreadyInstalled,
    /// The new source, and a short description of the change.
    Edited { source: String, change: String },
    /// The file has no `Application::configure()` to add the provider to.
    NotFound,
}

/// Register prybox's provider in the source that configures the application.
///
/// When the application already has a `.with_providers(|providers| { .. })` block, the provider is
/// added at its top. Otherwise a new `.with_providers(..)` call goes right after
/// `Application::configure()`. Laravel for Rust runs every `with_providers` callback, so either
/// way works alongside the app's other providers.
#[must_use]
pub fn add_provider(source: &str, provider: &str) -> SourceEdit {
    if mentions_prybox(source) {
        return SourceEdit::AlreadyInstalled;
    }

    let Some(configure) = find_code(source, "Application::configure()", 0) else {
        return SourceEdit::NotFound;
    };
    let after_configure = configure + "Application::configure()".len();

    if let Some(edit) = add_to_existing_block(source, after_configure, provider) {
        return edit;
    }

    // A new `.with_providers(..)` call, indented like the chain's next call...
    let line_start = source[..configure].rfind('\n').map_or(0, |i| i + 1);
    let line_indent: String = source[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let rest = &source[after_configure..];
    let next_call_indent = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))
        .and_then(|next| {
            let indent: String = next.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
            next[indent.len()..].starts_with('.').then_some(indent)
        });
    let indent = next_call_indent.unwrap_or_else(|| format!("{line_indent}    "));

    // When the chain continues on the same line, move the rest to its own line too...
    let continues_inline = rest.starts_with('.');
    let call = format!(
        "\n{indent}.with_providers(|providers| {{\n{indent}    providers.add({provider});\n{indent}}}){}",
        if continues_inline {
            format!("\n{indent}")
        } else {
            String::new()
        }
    );
    let mut edited = String::with_capacity(source.len() + call.len());
    edited.push_str(&source[..after_configure]);
    edited.push_str(&call);
    edited.push_str(&source[after_configure..]);

    SourceEdit::Edited {
        source: edited,
        change: "added a `.with_providers(..)` call after `Application::configure()`".into(),
    }
}

/// Whether code (not a comment or string) calls `Application::configure()`.
#[must_use]
pub fn mentions_configure(source: &str) -> bool {
    find_code(source, "Application::configure()", 0).is_some()
}

/// Whether code (not a comment or string) already registers prybox's service provider, in any
/// form: `prybox::Prybox::provider()`, `Prybox::configure()`, the provider type, or a helper that
/// returns a `PryboxBuilder`. Other uses, such as `#[prybox::expose]` or `prybox::discover!()`,
/// don't count: they need the provider too.
#[must_use]
pub fn mentions_prybox(source: &str) -> bool {
    [
        "Prybox::provider",
        "Prybox::configure",
        "PryboxServiceProvider",
        "PryboxBuilder",
    ]
    .iter()
    .any(|needle| find_code(source, needle, 0).is_some())
}

/// Add the provider inside the first `.with_providers(|name| { .. })` block of the chain that
/// starts at `from`, not one in a later function.
fn add_to_existing_block(source: &str, from: usize, provider: &str) -> Option<SourceEdit> {
    let call = find_code(source, ".with_providers(", from).filter(|call| *call < chain_end(source, from))?;
    let mut position = call + ".with_providers(".len();
    let skip_whitespace = |position: &mut usize| {
        while source[*position..].starts_with(char::is_whitespace) {
            *position += source[*position..].chars().next().map_or(1, char::len_utf8);
        }
    };

    skip_whitespace(&mut position);
    if source[position..].starts_with("move") {
        position += "move".len();
        skip_whitespace(&mut position);
    }
    let parameters = source[position..].strip_prefix('|')?;
    let close = parameters.find('|')?;
    let name = parameters[..close]
        .split(':')
        .next()?
        .trim()
        .trim_start_matches("mut ")
        .trim();
    if name.is_empty() || name == "_" || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    position += 1 + close + 1;
    skip_whitespace(&mut position);
    if !source[position..].starts_with('{') {
        // An expression body, such as `|p| p.add(..)`: leave it, and add a call of our own...
        return None;
    }
    let brace = position;
    let after_brace = brace + 1;

    let line_end = source[after_brace..]
        .find('\n')
        .map_or(source.len(), |i| after_brace + i);
    let rest_of_line = &source[after_brace..line_end];
    let statement = format!("{name}.add({provider});");

    let insertion = if rest_of_line.trim().is_empty() && line_end < source.len() {
        // A multi-line block: match the indentation of the block's first line...
        let next_line = &source[line_end + 1..];
        let next_indent: String = next_line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let indent = if next_line[next_indent.len()..].starts_with('}') {
            format!("{next_indent}    ")
        } else {
            next_indent
        };
        (line_end + 1, format!("{indent}{statement}\n"))
    } else {
        // A one-line block, such as `{ providers.add(x); }`...
        (after_brace, format!(" {statement}"))
    };

    let mut edited = String::with_capacity(source.len() + insertion.1.len());
    edited.push_str(&source[..insertion.0]);
    edited.push_str(&insertion.1);
    edited.push_str(&source[insertion.0..]);
    Some(SourceEdit::Edited {
        source: edited,
        change: format!("added `{statement}` to the existing `.with_providers(..)` block"),
    })
}

/// Where the expression chain that starts at `from` ends: its `;`, or the `}` that closes the
/// block it's in, outside comments, strings, and nested brackets.
fn chain_end(source: &str, from: usize) -> usize {
    let mut depth = 0usize;
    let mut position = from;
    while position < source.len() {
        let Some(at) = ["(", ")", "[", "]", "{", "}", ";"]
            .iter()
            .filter_map(|token| find_code(source, token, position))
            .min()
        else {
            break;
        };
        match &source[at..=at] {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" if depth > 0 => depth -= 1,
            "}" => return at,
            ";" if depth == 0 => return at,
            _ => {}
        }
        position = at + 1;
    }
    source.len()
}

/// The position of `needle` at or after `from`, skipping matches inside comments, strings, raw
/// strings, and character literals.
fn find_code(source: &str, needle: &str, from: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i >= from && bytes[i..].starts_with(needle.as_bytes()) {
            return Some(i);
        }
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            // `r"..."` and `r#"..."#`, which end only at a quote with as many `#`s...
            b'r' if (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
                && matches!(bytes.get(i + 1), Some(b'"' | b'#')) =>
            {
                let hashes = bytes[i + 1..].iter().take_while(|byte| **byte == b'#').count();
                if bytes.get(i + 1 + hashes) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let closing: Vec<u8> = std::iter::once(b'"').chain(std::iter::repeat_n(b'#', hashes)).collect();
                let body = i + 2 + hashes;
                i = bytes[body..]
                    .windows(closing.len())
                    .position(|window| window == closing)
                    .map_or(bytes.len(), |at| body + at + closing.len());
            }
            // A character literal, such as `'"'` or `'\''`; a lifetime has no closing quote...
            b'\'' => {
                let literal = if bytes.get(i + 1) == Some(&b'\\') {
                    bytes[i + 2..]
                        .iter()
                        .take(10)
                        .position(|byte| *byte == b'\'')
                        .map(|at| i + 2 + at + 1)
                } else {
                    source
                        .get(i + 1..)
                        .and_then(|rest| rest.chars().next())
                        .map(|c| i + 1 + c.len_utf8())
                        .filter(|end| bytes.get(*end) == Some(&b'\''))
                        .map(|end| end + 1)
                };
                i = literal.unwrap_or(i + 1);
            }
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod skill_tests {
    use super::*;

    #[test]
    fn refreshes_the_skill_it_wrote_and_keeps_an_edited_one() {
        let fresh = agent_skill("shop", "pry");
        assert!(fresh.contains(SKILL_MARKER) && fresh.contains(env!("CARGO_PKG_VERSION")));
        assert_eq!(skill_update(None, &fresh), SkillUpdate::Write);
        assert_eq!(skill_update(Some(&fresh), &fresh), SkillUpdate::Current);
        let older = fresh.replace(env!("CARGO_PKG_VERSION"), "0.0.1");
        assert_eq!(skill_update(Some(&older), &fresh), SkillUpdate::Refresh);
        let edited: String = fresh
            .lines()
            .filter(|line| !line.contains(SKILL_MARKER))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(skill_update(Some(&edited), &fresh), SkillUpdate::Kept);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDER: &str = "prybox::Prybox::provider()";

    fn edited(source: &str) -> String {
        match add_provider(source, PROVIDER) {
            SourceEdit::Edited { source, .. } => source,
            other => panic!("expected an edit, got {other:?}"),
        }
    }

    #[test]
    fn adds_a_call_to_a_fresh_application() {
        let source = r#"pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_migrations(migrations())
        .with_routing(|routing, _| {
            routing.web(routes::web);
        })
}
"#;
        assert_eq!(
            edited(source),
            r#"pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_providers(|providers| {
            providers.add(prybox::Prybox::provider());
        })
        .with_migrations(migrations())
        .with_routing(|routing, _| {
            routing.web(routes::web);
        })
}
"#
        );
    }

    #[test]
    fn reads_code_past_literals_and_into_the_right_chain() {
        assert!(!mentions_configure(
            "//! See main.rs for Application::configure().\nfn x() {}"
        ));
        assert_eq!(
            find_code(
                "let q = '\"'; let s = r#\"a\"b\"#; Application::configure()",
                "Application",
                0
            ),
            Some(31)
        );
        assert_eq!(
            find_code("fn f<'a>(x: &'a str) { Application::configure() }", "Application", 0),
            Some(23)
        );
        assert_eq!(
            add_macro("other_discover!();", "discover", "x"),
            SourceEdit::Edited {
                source: "other_discover!();\n\n// x\nprybox::discover!();\n".into(),
                change: "added `prybox::discover!();`".into(),
            }
        );
        // A later function's `.with_providers(..)` isn't the app's...
        let source = "pub fn configure() -> B {\n    Application::configure()\n        .with_routing(r)\n}\n\n#[cfg(test)]\nfn test_configure() -> B {\n    Application::configure()\n        .with_providers(|providers| {\n            providers.add(x());\n        })\n}\n";
        let SourceEdit::Edited { source: edited, .. } = add_provider(source, "prybox::Prybox::provider()") else {
            panic!()
        };
        let first = edited.find("prybox::Prybox::provider()").unwrap();
        assert!(first < edited.find("test_configure").unwrap(), "{edited}");
    }

    #[test]
    fn mirrors_drivers_the_apps_own_features_enable() {
        let manifest = "[package]\nname = \"app\"\n\n[features]\ndefault = [\"sqlite\"]\nsqlite = [\"laravel-rust/database-sqlite\"]\npg = [\n    \"laravel-rust/database-postgres\",\n    \"prybox/database-postgres\",\n]\n\n[dependencies]\n";
        let features: serde_json::Map<String, serde_json::Value> = serde_json::from_value(serde_json::json!({
            "default": ["sqlite"],
            "sqlite": ["laravel-rust/database-sqlite"],
            "pg": ["laravel-rust/database-postgres", "prybox/database-postgres"],
        }))
        .unwrap();
        assert_eq!(
            app_feature_drift(&features, "laravel-rust"),
            [("sqlite".to_owned(), "database-sqlite".to_owned())]
        );
        let edited = add_app_feature(manifest, "sqlite", "laravel-rust", "database-sqlite").unwrap();
        assert!(
            edited.contains("sqlite = [\"laravel-rust/database-sqlite\", \"prybox/database-sqlite\"]"),
            "{edited}"
        );
        assert!(
            edited.contains("pg = [\n    \"laravel-rust/database-postgres\",\n    \"prybox/database-postgres\",\n]"),
            "{edited}"
        );
        assert_eq!(
            add_app_feature(manifest, "missing", "laravel-rust", "database-sqlite"),
            None
        );
    }

    #[test]
    fn picks_the_prybox_made_for_the_apps_laravel_rust() {
        assert_eq!(requirement_series("^0.1"), Some("0.1".into()));
        assert_eq!(requirement_series("^0.2.0"), Some("0.2".into()));
        assert_eq!(requirement_series("= 0.1.4"), Some("0.1".into()));
        assert_eq!(requirement_series("~0.2"), Some("0.2".into()));
        assert_eq!(requirement_series("^1.3"), Some("1".into()));
        assert_eq!(requirement_series("*"), None);
        assert_eq!(requirement_series(">=0.1, <0.3"), None);
        assert_eq!(requirement_series("^0"), None);

        assert_eq!(prybox_series("^0.1"), Ok(Some("0.1")));
        assert_eq!(prybox_series("^0.2"), Ok(Some("0.2")));
        assert_eq!(prybox_series("*"), Ok(None));
        assert!(prybox_series("^0.9").unwrap_err().contains("laravel-rust 0.9"));
        // This helper's own version is one of the series it installs...
        let own = env!("CARGO_PKG_VERSION").rsplit_once('.').unwrap().0;
        assert!(SERIES.iter().any(|(_, prybox)| *prybox == own), "{own}");
    }

    #[test]
    fn reads_past_non_ascii_source() {
        let edited = edited("fn café() {} // naïve\nfn setup() { Application::configure(); }");
        assert!(
            edited.contains("providers.add(prybox::Prybox::provider());"),
            "{edited}"
        );
    }

    #[test]
    fn adds_to_an_existing_providers_block() {
        let source = r#"    Application::configure()
        .with_migrations(migrations())
        .with_providers(|providers| {
            providers.add(example_package::InspireServiceProvider);
        })
"#;
        assert_eq!(
            edited(source),
            r#"    Application::configure()
        .with_migrations(migrations())
        .with_providers(|providers| {
            providers.add(prybox::Prybox::provider());
            providers.add(example_package::InspireServiceProvider);
        })
"#
        );
    }

    #[test]
    fn respects_the_closure_parameter_name_and_one_line_blocks() {
        let source = "Application::configure().with_providers(move |p: &mut Providers| { p.add(Other); }).run()";
        assert_eq!(
            edited(source),
            "Application::configure().with_providers(move |p: &mut Providers| { p.add(prybox::Prybox::provider()); p.add(Other); }).run()"
        );
    }

    #[test]
    fn empty_blocks_get_indented() {
        let source = "    Application::configure()\n        .with_providers(|providers| {\n        })\n";
        assert_eq!(
            edited(source),
            "    Application::configure()\n        .with_providers(|providers| {\n            providers.add(prybox::Prybox::provider());\n        })\n"
        );
    }

    #[test]
    fn expression_closures_get_a_call_of_their_own() {
        let source = "fn main() {\n    Application::configure().with_providers(|p| p.add(Other)).run()\n}\n";
        assert_eq!(
            edited(source),
            "fn main() {\n    Application::configure()\n        .with_providers(|providers| {\n            providers.add(prybox::Prybox::provider());\n        })\n        .with_providers(|p| p.add(Other)).run()\n}\n"
        );
    }

    #[test]
    fn running_twice_changes_nothing() {
        let once = edited("Application::configure()\n    .run()");
        assert_eq!(add_provider(&once, PROVIDER), SourceEdit::AlreadyInstalled);
    }

    #[test]
    fn any_existing_use_of_prybox_counts_as_installed() {
        let helper = "use prybox::{Prybox, PryboxBuilder};\nfn x() { Application::configure().with_providers(|p| { p.add(prybox().build()); }) }";
        assert_eq!(add_provider(helper, PROVIDER), SourceEdit::AlreadyInstalled);
        assert_eq!(
            add_provider(
                "Application::configure()\n    .with_providers(|p| { p.add(Prybox::provider()); })",
                PROVIDER
            ),
            SourceEdit::AlreadyInstalled
        );
        // ...but other uses of prybox, and comments, don't...
        assert!(matches!(
            add_provider(
                "#[prybox::expose]\nfn f() {}\nprybox::models!();\nApplication::configure()",
                PROVIDER
            ),
            SourceEdit::Edited { .. }
        ));
        assert!(matches!(
            add_provider("// TODO: prybox::Prybox\nApplication::configure()", PROVIDER),
            SourceEdit::Edited { .. }
        ));
    }

    #[test]
    fn ignores_mentions_in_comments_and_strings() {
        assert_eq!(
            add_provider("// Application::configure()\nfn x() {}", PROVIDER),
            SourceEdit::NotFound
        );
        assert_eq!(
            add_provider(r#"let s = "Application::configure()";"#, PROVIDER),
            SourceEdit::NotFound
        );
    }

    #[test]
    fn mirrors_driver_features() {
        assert_eq!(
            mirrored_features(&["database-postgres", "inertia", "redis"]),
            ["database-postgres", "redis"]
        );
        assert!(mirrored_features::<&str>(&[]).is_empty());
    }

    #[test]
    fn adds_the_discover_macro_once() {
        let source = "mod app;\npub mod models;\n";
        let SourceEdit::Edited { source: edited, .. } = add_discover_macro(source) else {
            panic!("expected an edit")
        };
        assert!(edited.starts_with(source.trim_end()) && edited.trim_end().ends_with("prybox::discover!();"));
        assert_eq!(add_discover_macro(&edited), SourceEdit::AlreadyInstalled);
    }

    #[test]
    fn writes_the_agent_skill_for_the_app() {
        let skill = agent_skill("bookshop", "tinker");
        assert!(skill.starts_with("---\nname: prybox\n"));
        assert!(skill.contains("./bookshop tinker -e"));
        assert!(!skill.contains("{{"));

        let SourceEdit::Edited { source, .. } = add_agents_note("# Agents\n\nRules.\n") else {
            panic!("expected an edit")
        };
        assert!(source.contains(".agents/skills/prybox/SKILL.md"));
        assert_eq!(add_agents_note(&source), SourceEdit::AlreadyInstalled);
    }

    #[test]
    fn finds_a_renamed_command() {
        assert_eq!(
            configured_command_name("Prybox::configure().command_name(\"tinker\").build()").as_deref(),
            Some("tinker")
        );
        assert_eq!(
            configured_command_name("// .command_name(\"old\")\nPrybox::provider()"),
            None
        );
        assert_eq!(configured_command_name("Prybox::provider()"), None);
    }

    #[test]
    fn finds_feature_drift() {
        let wanted = vec!["database-postgres".to_owned(), "redis".to_owned()];
        let current = vec!["database-sqlite".to_owned(), "redis".to_owned()];
        assert_eq!(
            feature_drift(&wanted, &current),
            (vec!["database-postgres".to_owned()], vec!["database-sqlite".to_owned()])
        );
        assert_eq!(feature_drift(&wanted, &wanted), (vec![], vec![]));
    }

    #[test]
    fn names_the_command() {
        assert_eq!(provider_expression(None), "prybox::Prybox::provider()");
        assert_eq!(
            provider_expression(Some("tinker")),
            r#"prybox::Prybox::configure().command_name("tinker").build()"#
        );
    }
}
