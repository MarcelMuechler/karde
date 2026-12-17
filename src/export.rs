//! Export of a schema's parser description (#56) as a regular expression (#52), a Grok
//! pattern (#53) or a Vector Remap Language program (#54), for tools that cannot run karde.
//!
//! The pattern describes the most common line shape. What it cannot express exactly is reported
//! as a limitation instead of being silently approximated; formats without a fixed field order
//! (JSON Lines, logfmt) are refused. Types are not checked by the pattern: field types are
//! claims of the schema, the pattern only splits.

mod pattern;

use crate::model::{Format, Schema};

/// Target syntax for an exported parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// `(?P<name>...)`: Python, Rust `regex`, PCRE, Go.
    Regex,
    /// Grok (Logstash, Elasticsearch ingest): Oniguruma `(?<name>...)`.
    Grok,
    /// Vector Remap Language (#54): a program that parses `.message` and merges the fields into
    /// the event; lines that do not match stay unchanged.
    Vrl,
}

/// Exported parser and its known limitations.
#[derive(Debug, Clone, PartialEq)]
pub struct Export {
    /// Pattern or program in the requested dialect.
    pub pattern: String,
    /// Where the pattern differs from what karde does.
    pub limitations: Vec<String>,
}

const QUOTED_BODY: &str = r#"(?:[^"\\]|\\.)*"#;

const SOURCE_CORRECTION_NOTE: &str = "exported fields use the original parser names. Apply profile source corrections in the consumer";

fn has_source_corrections(schema: &Schema) -> bool {
    schema.fields.iter().any(|field| field.source.is_some())
}

/// Exports a parser from its schema. Returns an error for an invalid parser description
/// or a format the requested dialect cannot represent.
pub fn export(schema: &Schema, dialect: Dialect) -> Result<Export, String> {
    crate::format::parser(schema.format, &schema.parser)
        .ok_or("the profile's parser description does not fit its format")?;
    if dialect == Dialect::Vrl {
        return vrl(schema);
    }
    pattern::generate(schema, dialect)
}

/// VRL: JSON Lines and logfmt have parse functions; every other format is the exported regex.
fn vrl(schema: &Schema) -> Result<Export, String> {
    // What else must hold before the parsed object is merged.
    let mut guard = String::new();
    let (call, mut limitations) = match schema.format {
        Format::JsonLines | Format::JsonArray => (
            "parse_json(.message)".to_string(),
            vec![
                "parse_json uses VRL numeric handling. karde emits JSON integers outside the signed 64-bit range as exact decimal strings"
                    .to_string(),
            ],
        ),
        Format::Logfmt => {
            // VRL also reads bare words and keys with blanks; karde keeps such lines raw
            // (#401), so only a line of two or more pairs is merged.
            let pair = format!(r#"[^ \t="]+=(?:"{QUOTED_BODY}"|[^ \t"]*)"#);
            guard = format!(r"&& match(string!(.message), r'^[ \t]*{pair}(?:[ \t]+{pair})+[ \t]*$') ");
            (
                r#"parse_key_value(.message, whitespace: "strict")"#.to_string(),
                Vec::new(),
            )
        }
        Format::Xml => (
            "parse_xml(.message)".to_string(),
            vec![
                "parse_xml nests the root element and names text `text`; karde drops the root, \
                 uses `#text` and maps `<Data Name=\"n\">` children to `n`"
                    .to_string(),
            ],
        ),
        Format::Cef => (
            "parse_cef(.message)".to_string(),
            vec!["fields before CEF: (syslog header, prefix) are dropped".to_string()],
        ),
        Format::Leef => return Err("VRL has no LEEF parser".into()),
        _ => {
            let e = pattern::generate(schema, Dialect::Regex)?;
            // A raw string cannot contain its own quote; no pattern above produces one.
            if e.pattern.contains('\'') {
                return Err("the pattern contains ' and cannot be a VRL raw string".into());
            }
            (
                format!("parse_regex(.message, r'{}')", e.pattern),
                e.limitations,
            )
        }
    };
    if has_source_corrections(schema)
        && !limitations
            .iter()
            .any(|note| note == SOURCE_CORRECTION_NOTE)
    {
        limitations.push(SOURCE_CORRECTION_NOTE.into());
    }
    let mut program = String::new();
    for note in &limitations {
        program += &format!("# note: {note}\n");
    }
    program += &format!("parsed, err = {call}\n");
    if schema.format == Format::JsonArray {
        program += "if err == null && is_array(parsed) {\n  .items = parsed\n}";
    } else {
        program += &format!(
            "if err == null && is_object(parsed) {guard}{{\n  . = merge(., object!(parsed))\n}}"
        );
    }
    Ok(Export {
        pattern: program,
        limitations,
    })
}
