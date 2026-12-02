//! Rendering results for people: colored JSON, tables, and errors.

use std::fmt::Write as _;

use comfy_table::presets::UTF8_FULL_CONDENSED;
use comfy_table::{ContentArrangement, Table};
use serde_json::Value as Json;

use crate::engine::{EvalError, Output};

/// prybox's muted colors (xterm-256 palette), shared by the REPL and the output.
pub mod palette {
    use nu_ansi_term::Color;

    /// Framework globals and models.
    pub const ACCENT: Color = Color::Fixed(110);
    /// JSON object keys and table headers.
    pub const KEY: Color = Color::Fixed(110);
    /// JavaScript keywords.
    pub const KEYWORD: Color = Color::Fixed(140);
    /// Strings.
    pub const STRING: Color = Color::Fixed(108);
    /// Numbers.
    pub const NUMBER: Color = Color::Fixed(180);
    /// `true`, `false`, `null`, `undefined`.
    pub const LITERAL: Color = Color::Fixed(109);
    /// Comments, hints, and other quiet text.
    pub const MUTED: Color = Color::Fixed(244);
    /// Errors.
    pub const ERROR: Color = Color::Fixed(167);
    /// Warnings, and dry-run mode.
    pub const WARNING: Color = Color::Fixed(179);
    /// Read-only mode.
    pub const SAFE: Color = Color::Fixed(108);

    /// Whether to color the REPL's own messages: not when `NO_COLOR` is set (no-color.org).
    #[must_use]
    pub fn enabled() -> bool {
        std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
    }

    /// `text` in `color`, or plain when [`enabled`] says not to color.
    pub fn paint(color: Color, text: impl std::fmt::Display) -> String {
        if enabled() {
            color.paint(text.to_string()).to_string()
        } else {
            text.to_string()
        }
    }
}

/// How to render.
#[derive(Clone, Copy, Debug)]
pub struct RenderStyle {
    /// Use ANSI colors.
    pub color: bool,
    /// Show arrays of objects as tables.
    pub auto_table: bool,
    /// The terminal width, for wrapping tables.
    pub width: Option<u16>,
    /// Print a top-level string without quotes, as a script's output.
    pub raw_strings: bool,
}

impl Default for RenderStyle {
    fn default() -> Self {
        Self {
            color: false,
            auto_table: true,
            width: None,
            raw_strings: false,
        }
    }
}

/// Render an evaluation's output. `None` for `undefined`, which prints nothing.
#[must_use]
pub fn render(output: &Output, style: &RenderStyle) -> Option<String> {
    match output {
        Output::Undefined => None,
        Output::Table { rows, columns } => Some(table(rows, columns.as_deref(), style)),
        Output::Value(Json::String(text)) if style.raw_strings => Some(text.clone()),
        Output::Value(value) if style.auto_table && is_tabular(value) => {
            Some(table(value.as_array().map_or(&[][..], Vec::as_slice), None, style))
        }
        Output::Value(value) => Some(json(value, style.color)),
    }
}

/// Whether a value reads best as a table: a non-empty array of flat objects.
#[must_use]
pub fn is_tabular(value: &Json) -> bool {
    let Some(rows) = value.as_array() else { return false };
    !rows.is_empty()
        && rows.len() <= 5_000
        && rows.iter().all(|row| {
            row.as_object().is_some_and(|object| {
                !object.is_empty() && object.len() <= 24 && object.values().all(|v| !v.is_object())
            })
        })
}

/// Rows as a table, with a row count below it.
#[must_use]
pub fn table(rows: &[Json], columns: Option<&[String]>, style: &RenderStyle) -> String {
    let columns: Vec<String> = match columns {
        Some(columns) => columns.to_vec(),
        None => {
            let mut columns: Vec<String> = Vec::new();
            for row in rows {
                if let Some(object) = row.as_object() {
                    for key in object.keys() {
                        if !columns.contains(key) {
                            columns.push(key.clone());
                        }
                    }
                }
            }
            if columns.is_empty() {
                vec!["value".into()]
            } else {
                columns
            }
        }
    };

    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic);
    if let Some(width) = style.width {
        table.set_width(width);
    } else if table.width().is_some_and(|width| width < 20) {
        // A terminal that reports no real width (0 in some CI and SSH setups) would squeeze
        // every column to one character, so don't wrap at all...
        table.set_content_arrangement(ContentArrangement::Disabled);
    }
    if !style.color {
        table.force_no_tty();
    }
    table.set_header(columns.iter().map(|column| {
        let mut cell = comfy_table::Cell::new(column);
        if style.color {
            cell = cell.fg(comfy_table::Color::AnsiValue(110));
        }
        cell
    }));

    for row in rows {
        let cells = columns.iter().map(|column| {
            let value = match row {
                Json::Object(object) => object.get(column).unwrap_or(&Json::Null),
                other if column == "value" => other,
                _ => &Json::Null,
            };
            let mut cell = comfy_table::Cell::new(cell_text(value));
            if style.color {
                cell = match value {
                    Json::Null => cell.fg(comfy_table::Color::AnsiValue(244)),
                    Json::Number(_) => cell.fg(comfy_table::Color::AnsiValue(180)),
                    Json::Bool(_) => cell.fg(comfy_table::Color::AnsiValue(109)),
                    _ => cell,
                };
            }
            cell
        });
        table.add_row(cells);
    }

    let count = rows.len();
    let footer = format!("({count} {})", if count == 1 { "row" } else { "rows" });
    let footer = if style.color {
        palette::MUTED.paint(footer).to_string()
    } else {
        footer
    };
    format!("{table}\n{footer}")
}

fn cell_text(value: &Json) -> String {
    let text = match value {
        Json::Null => "NULL".to_owned(),
        Json::String(text) => text.clone(),
        other => other.to_string(),
    };
    if text.chars().count() > 120 {
        let truncated: String = text.chars().take(117).collect();
        format!("{truncated}...")
    } else {
        text
    }
}

/// Pretty JSON, colored when `color` is set.
#[must_use]
pub fn json(value: &Json, color: bool) -> String {
    if !color {
        return serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    }
    let mut out = String::new();
    write_json(&mut out, value, 0);
    out
}

fn write_json(out: &mut String, value: &Json, indent: usize) {
    let pad = "  ".repeat(indent + 1);
    let close = "  ".repeat(indent);
    match value {
        Json::Null => out.push_str(&palette::LITERAL.paint("null").to_string()),
        Json::Bool(b) => out.push_str(&palette::LITERAL.paint(b.to_string()).to_string()),
        Json::Number(n) => out.push_str(&palette::NUMBER.paint(n.to_string()).to_string()),
        Json::String(s) => out.push_str(&palette::STRING.paint(Json::String(s.clone()).to_string()).to_string()),
        Json::Array(items) if items.is_empty() => out.push_str("[]"),
        Json::Array(items) => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                out.push_str(&pad);
                write_json(out, item, indent + 1);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            let _ = write!(out, "{close}]");
        }
        Json::Object(map) if map.is_empty() => out.push_str("{}"),
        Json::Object(map) => {
            out.push_str("{\n");
            let len = map.len();
            for (i, (key, item)) in map.iter().enumerate() {
                let _ = write!(
                    out,
                    "{pad}{}: ",
                    palette::KEY.paint(Json::String(key.clone()).to_string())
                );
                write_json(out, item, indent + 1);
                if i + 1 < len {
                    out.push(',');
                }
                out.push('\n');
            }
            let _ = write!(out, "{close}}}");
        }
    }
}

/// An error with the user's own stack frames below it.
#[must_use]
pub fn error(error: &EvalError, color: bool) -> String {
    let headline = format!("{}: {}", error.name(), error.message());
    let mut out = if color {
        palette::ERROR.paint(headline).to_string()
    } else {
        headline
    };

    if let Some(stack) = error.stack() {
        for frame in stack.lines() {
            out.push('\n');
            out.push_str(&if color {
                palette::MUTED.paint(format!("    {frame}")).to_string()
            } else {
                format!("    {frame}")
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn arrays_of_flat_objects_are_tabular() {
        assert!(is_tabular(&json!([{ "id": 1 }, { "id": 2, "name": "x" }])));
        assert!(!is_tabular(&json!([])));
        assert!(!is_tabular(&json!([1, 2])));
        assert!(!is_tabular(&json!([{ "nested": { "a": 1 } }])));
    }

    #[test]
    fn renders_a_table_with_a_row_count() {
        let rendered = table(
            &[json!({ "id": 1, "title": "Dune" }), json!({ "id": 2, "title": null })],
            None,
            &RenderStyle::default(),
        );
        assert!(rendered.contains("Dune"));
        assert!(rendered.contains("NULL"));
        assert!(rendered.ends_with("(2 rows)"));
    }

    #[test]
    fn plain_json_is_pretty_printed() {
        assert_eq!(json(&json!({ "a": [1] }), false), "{\n  \"a\": [\n    1\n  ]\n}");
    }

    #[test]
    fn colored_json_keeps_structure() {
        let colored = json(&json!({ "a": "b" }), true);
        assert!(colored.contains("\u{1b}["));
        assert!(colored.starts_with("{\n"));
    }

    #[test]
    fn strings_print_raw_for_scripts() {
        let style = RenderStyle {
            raw_strings: true,
            ..RenderStyle::default()
        };
        assert_eq!(render(&Output::Value(json!("hi")), &style).as_deref(), Some("hi"));
        assert_eq!(render(&Output::Undefined, &style), None);
    }
}
