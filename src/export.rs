//! Export of a schema's parser description (#56) as a regular expression (#52), a Grok
//! pattern (#53) or a Vector Remap Language program (#54), for tools that cannot run loglens.
//!
//! The pattern describes the most common line shape. What it cannot express exactly is reported
//! as a limitation instead of being silently approximated; formats without a fixed field order
//! (JSON Lines, logfmt) are refused. Types are not checked by the pattern: field types are
//! claims of the schema, the pattern only splits.

use std::collections::{HashMap, HashSet};

use crate::format::access::{COMBINED_PARTS, MAX_PARTS};
use crate::format::csv::directive;
use crate::model::{
    DataType, FieldSource, Format, ParserSpec, Schema, TextBoundary, TextColumn, TokenKind,
};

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

#[derive(Debug, Clone, PartialEq)]
pub struct Export {
    pub pattern: String,
    /// Where the pattern differs from what loglens does.
    pub limitations: Vec<String>,
}

/// Blank-delimited word as the text tokenizer sees it: a word ending with `:` is a colon token.
const WORD: &str = r"[^ \t|]*[^ \t|:]";
/// Bracket content with up to two levels of nested brackets.
const BALANCED: &str = r"(?:[^\[\]]|\[(?:[^\[\]]|\[[^\[\]]*\])*\])*?";
const QUOTED_BODY: &str = r#"(?:[^"\\]|\\.)*"#;

struct Builder {
    dialect: Dialect,
    limitations: Vec<String>,
}

impl Builder {
    fn group(&self, name: &str, pattern: &str) -> String {
        match (self.dialect, name, pattern) {
            (Dialect::Grok, _, ".*") => format!("%{{GREEDYDATA:{name}}}"),
            (Dialect::Grok, _, _) => format!("(?<{name}>{pattern})"),
            (Dialect::Regex | Dialect::Vrl, _, _) => format!("(?P<{name}>{pattern})"),
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.limitations.contains(&text) {
            self.limitations.push(text);
        }
    }
}

/// A group name for a field name: letters, digits and `_`, not starting with a digit.
fn group_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if !out.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        out.insert(0, '_');
    }
    out
}

fn escape(c: char) -> String {
    match c {
        '\t' => r"\t".into(),
        c if r"\.+*?()|[]{}^$#&-~ ".contains(c) => format!(r"\{c}"),
        c => c.to_string(),
    }
}

const SOURCE_CORRECTION_NOTE: &str = "exported fields use the original parser names. Apply profile source corrections in the consumer";

fn has_source_corrections(schema: &Schema) -> bool {
    schema.fields.iter().any(|field| field.source.is_some())
}

pub fn export(schema: &Schema, dialect: Dialect) -> Result<Export, String> {
    crate::format::parser(schema.format, &schema.parser)
        .ok_or("the profile's parser description does not fit its format")?;
    if dialect == Dialect::Vrl {
        return vrl(schema);
    }
    let mut b = Builder {
        dialect,
        limitations: Vec::new(),
    };
    if has_source_corrections(schema) {
        b.note(SOURCE_CORRECTION_NOTE);
    }
    let pattern = match (&schema.parser, schema.format) {
        (_, Format::JsonLines) => return Err(
            "JSON Lines needs a JSON parser; it has no fixed field order a pattern could describe"
                .into(),
        ),
        (_, Format::Xml) => {
            return Err(
                "XML needs an XML parser; a pattern cannot describe nested elements".into(),
            );
        }
        (_, Format::MysqlSlow) => {
            return Err("MySQL slow-query records span multiple lines".into());
        }
        (_, Format::Logfmt) => {
            return Err(
                "logfmt has no fixed key order; use a key=value parser (e.g. Logstash kv) instead"
                    .into(),
            );
        }
        (_, Format::Cef | Format::Leef) => {
            return Err(
                "CEF/LEEF attributes have no fixed order; use a CEF/LEEF parser (e.g. Logstash cef codec) instead"
                    .into(),
            );
        }
        (
            ParserSpec::Text {
                boundary,
                columns,
                extras_after,
                trailing,
            },
            _,
        ) => text(&mut b, *boundary, columns, *extras_after, trailing),
        (
            ParserSpec::Csv {
                delimiter,
                names,
                header,
            },
            _,
        ) => csv(&mut b, *delimiter, names, header.as_deref()),
        (_, Format::Syslog5424) => {
            b.note("nil values (-) are captured as \"-\" instead of being missing");
            b.note("a UTF-8 BOM before the message is part of the message");
            // Printable ASCII excluding space, '"', '=' and ']'.
            let name = r"[\x21\x23-\x3c\x3e-\x5c\x5e-\x7e]{1,32}";
            let value = r#"[^"\\\]]|\\."#;
            let data = format!(r#"-|(?:\[{name}(?: {name}="(?:{value})*")*\])+"#);
            format!(
                r"^<{}>1 {} {} {} {} {} {}(?: {})?$",
                b.group("priority", r"\d{1,3}"),
                b.group("timestamp", r"\S+"),
                b.group("hostname", r"\S+"),
                b.group("app_name", r"\S+"),
                b.group("procid", r"\S+"),
                b.group("msgid", r"\S+"),
                b.group("structured_data", &data),
                b.group("message", ".*"),
            )
        }
        (_, Format::Syslog3164) => {
            b.note("timestamps of several words are captured only in the common shapes");
            format!(
            r"^{}{} (?:{} )?(?:{}(?:\[{}\])?: )?{}$",
            // The file layout has no `<PRI>` (#335); a mixed sample has it optional.
            match schema.fields.iter().find(|f| f.name == "priority") {
                None => String::new(),
                Some(f) => {
                    let pri = format!("<{}>", b.group("priority", r"\d{1,3}"));
                    if f.optional {
                        format!("(?:{pri})?")
                    } else {
                        pri
                    }
                }
            },
            // The months of [`crate::tokens::month`]; every single-token timestamp starts with a
            // digit, so an unknown month name does not match instead of being captured (#361).
            b.group(
                "timestamp",
                r"(?:Jan|Feb|Mar|Mär|Apr|May|Mai|Jun|Jul|Aug|Sep|Oct|Okt|Nov|Dec|Dez) +\d{1,2} +\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?: \d{4})?|\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?: (?:Z|UTC|GMT|CET|CEST|EET|EEST|[+-]\d{2}:?\d{2}))?|\d{1,2}/\d{1,2}/\d{4}, \d{1,2}:\d{2}:\d{2} [AP]M(?: (?:UTC|GMT(?:[+-]\d[\d:]*)?))?|\d\S*",
            ),
            b.group("hostname", r"[^ \[\]:]+"),
            b.group("app_name", r"[^ \[\]:]{1,48}"),
            b.group("procid", r"[0-9A-Za-z]+"),
            b.group("message", ".*"),
            )
        }
        (_, Format::AccessLog) => {
            b.note("missing values (-) are captured as \"-\"");
            b.note("escapes in quoted fields stay escaped");
            // Fields appended to Combined (#186) are positional, even if a slot was
            // always the missing-value marker and never appeared in the schema.
            let first = COMBINED_PARTS + 1;
            let last = schema
                .fields
                .iter()
                .flat_map(|field| match &field.source {
                    None => std::slice::from_ref(&field.name),
                    Some(FieldSource::Key(key) | FieldSource::Part { key, .. }) => {
                        std::slice::from_ref(key)
                    }
                    Some(FieldSource::Join { keys, .. }) => keys.as_slice(),
                })
                .filter_map(|name| name.strip_prefix("field_")?.parse::<usize>().ok())
                .filter(|position| (first..=MAX_PARTS).contains(position))
                .max()
                .unwrap_or(COMBINED_PARTS);
            let appended: String = (first..=last)
                .map(|position| {
                    let name = format!("field_{position}");
                    let value = format!(r#""{QUOTED_BODY}"|\[[^\]]*\]|\S+"#);
                    format!("(?: {})?", b.group(&name, &value))
                })
                .collect();
            if !appended.is_empty() {
                b.note("appended quoted and bracketed fields keep their delimiters");
            }
            format!(
                r#"^{} {} {} \[{}\] "{}" {} {}(?: "{}" "{}"{appended})?$"#,
                b.group("remote_host", r"\S+"),
                b.group("ident", r"\S+"),
                b.group("user", r"\S+"),
                b.group("time", r"[^\]]+"),
                b.group(
                    "request",
                    &format!(
                        r"{} {} {}|{QUOTED_BODY}",
                        b.group("method", r#"[^ "\\]+"#),
                        b.group("path", r#"[^ "\\]+"#),
                        b.group("protocol", r#"[^ "\\]+"#),
                    )
                ),
                b.group("status", r"\d{3}"),
                b.group("bytes", r"\d+|-"),
                b.group("referer", QUOTED_BODY),
                b.group("user_agent", QUOTED_BODY),
            )
        }
        (spec, format) => {
            return Err(format!(
                "no pattern for format {format:?} with parser {spec:?}"
            ));
        }
    };
    Ok(Export {
        pattern,
        limitations: b.limitations,
    })
}

/// VRL: JSON Lines and logfmt have parse functions; every other format is the exported regex.
fn vrl(schema: &Schema) -> Result<Export, String> {
    // What else must hold before the parsed object is merged.
    let mut guard = String::new();
    let (call, mut limitations) = match schema.format {
        Format::JsonLines => (
            "parse_json(.message)".to_string(),
            vec![
                "parse_json uses VRL numeric handling. loglens emits JSON integers outside the signed 64-bit range as exact decimal strings"
                    .to_string(),
            ],
        ),
        Format::Logfmt => {
            // VRL also reads bare words and keys with blanks; loglens keeps such lines raw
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
                "parse_xml nests the root element and names text `text`; loglens drops the root, \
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
            let e = export(schema, Dialect::Regex)?;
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
    program += &format!(
        "parsed, err = {call}\nif err == null && is_object(parsed) {guard}{{\n  . = merge(., object!(parsed))\n}}"
    );
    Ok(Export {
        pattern: program,
        limitations,
    })
}

fn csv(b: &mut Builder, delimiter: char, names: &[String], header: Option<&str>) -> String {
    let declared = header.and_then(directive).is_some();
    let whitespace = delimiter == ' ' && declared;
    let d = escape(delimiter);
    let cell = if whitespace {
        r#""(?:[^"]|"")*"|[^ \t"]+"#.to_string()
    } else {
        format!(r#""(?:[^"]|"")*"|[^{d}"]*"#)
    };
    let bases: Vec<_> = names.iter().map(|name| group_name(name)).collect();
    let reserved: HashSet<_> = bases.iter().map(String::as_str).collect();
    // Give existing valid names priority, regardless of where they occur in the header.
    let mut used: HashSet<_> = names
        .iter()
        .zip(&bases)
        .filter(|(name, base)| name == base)
        .map(|(name, _)| name.clone())
        .collect();
    let mut suffixes = HashMap::new();
    let cells: Vec<String> = names
        .iter()
        .zip(&bases)
        .map(|(name, base)| {
            let group = if name == base || used.insert(base.clone()) {
                base.clone()
            } else {
                let suffix = suffixes.entry(base).or_insert(2);
                loop {
                    let candidate = format!("{base}_{suffix}");
                    *suffix += 1;
                    if !reserved.contains(candidate.as_str()) && used.insert(candidate.clone()) {
                        break candidate;
                    }
                }
            };
            if group != *name {
                b.note(format!("field {name:?} is the group {group:?}"));
            }
            b.group(&group, &cell)
        })
        .collect();
    b.note("quoted values keep their quotes and doubled quotes");
    b.note("empty cells are captured as empty instead of being missing");
    match header {
        Some(_) if declared => {
            b.note("the missing-value marker `-` is captured");
        }
        Some(_) => b.note("the header row matches too; skip the first line"),
        None => {}
    }
    if whitespace {
        format!(r"^[ \t]*{}[ \t]*$", cells.join(r"[ \t]+"))
    } else {
        format!("^{}$", cells.join(&format!(r"[ ]*{d}[ ]*")))
    }
}

fn separator(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::Dash => "-",
        TokenKind::Pipe => r"\|",
        _ => ":",
    }
}

/// One element of a text header: its pattern, whether it may be missing, whether it is a `|`.
struct Atom {
    pattern: String,
    optional: bool,
    pipe: bool,
    /// A bracket column without separators before it.
    bracket: bool,
    /// Python's `LEVEL:logger:` (#163): what follows may come without a blank.
    glued: bool,
}

fn text(
    b: &mut Builder,
    boundary: TextBoundary,
    columns: &[TextColumn],
    extras_after: usize,
    trailing: &[TokenKind],
) -> String {
    b.note("describes the most common header layout; loglens also aligns other header lengths");
    b.note("ANSI color codes in the header, which loglens skips, are not handled");
    if let TextBoundary::After { .. } = boundary {
        b.note("the header boundary is fixed to this layout, not searched per line");
    }
    let mut atoms = Vec::new();
    let mut slot = 0;
    let field = |slot: usize| format!("field_{}", slot + 1);
    let extra = |b: &Builder, atoms: &mut Vec<Atom>, n: usize, slot: &mut usize| {
        for _ in 0..n {
            atoms.push(Atom {
                pattern: b.group(&field(*slot), WORD),
                optional: true,
                pipe: false,
                bracket: false,
                glued: false,
            });
            *slot += 1;
        }
    };
    let python = |c: &TextColumn| c.token == TokenKind::Colon && c.separators.is_empty();
    let python = columns
        .first()
        .is_some_and(|c| python(c) && c.value == DataType::Level)
        && columns.get(1).is_none_or(python);
    // A last bracket may touch a message starting with `[` (`[info][main] x`, #156), so its
    // content has to be balanced for the pattern to end where the token does.
    let mut closing_bracket = false;
    for (i, c) in columns.iter().enumerate() {
        let glued = python && i < 2;
        closing_bracket = i + 1 == columns.len()
            && c.token == TokenKind::Bracket
            && !c.split
            && extras_after == 0
            && trailing.is_empty();
        extra(b, &mut atoms, c.extras_before, &mut slot);
        let mut parts: Vec<Atom> = c
            .separators
            .iter()
            .map(|&k| Atom {
                pattern: separator(k).into(),
                optional: false,
                pipe: k == TokenKind::Pipe,
                bracket: false,
                glued: false,
            })
            .collect();
        let name = field(slot);
        let value = if c.split {
            b.note("name[x] / name@n / time #n / time level suffixes are matched approximately");
            // Only a bracket can hold a blank before its suffix (`[time LVL]`).
            let blank = match c.token {
                TokenKind::Bracket => r"| ",
                _ => "",
            };
            let suffix = format!(
                r"(?:(?:[\[@]| \#{blank}){}\]?)?",
                b.group(&field(slot + 1), r"[0-9A-Za-z_.:-]*")
            );
            match c.token {
                TokenKind::Bracket => format!(r"\[[ \t]*{}{suffix}[ \t]*\]", b.group(&name, ".*?")),
                TokenKind::Colon => format!(r"{}{suffix}:", b.group(&name, r"[^ \t|]*?")),
                _ => format!(r"{}{suffix}", b.group(&name, r"[^ \t|]+?")),
            }
        } else if glued {
            format!("{}:", b.group(&name, r"[0-9A-Za-z_.-]*"))
        } else {
            match c.token {
                TokenKind::Word => {
                    let more = format!(r"(?:[ \t]+{WORD}){{{}}}", c.words.saturating_sub(1));
                    let more = if c.words > 1 { more } else { String::new() };
                    match c.value {
                        // A comma after a timestamp is not part of it (#176).
                        DataType::Timestamp => {
                            let head =
                                format!(r"(?:{WORD}[ \t]+){{{}}}", c.words.saturating_sub(1));
                            let last = r"[^ \t|]*[^ \t|:,]";
                            format!("{},?", b.group(&name, &format!("{head}{last}")))
                        }
                        _ => b.group(&name, &format!("{WORD}{more}")),
                    }
                }
                TokenKind::Bracket => {
                    let content = if closing_bracket { BALANCED } else { ".*?" };
                    format!(r"\[[ \t]*{}[ \t]*\]", b.group(&name, content))
                }
                TokenKind::Angle => format!("<{}>", b.group(&name, r"\d+")),
                TokenKind::Location => {
                    format!(r"{}\]", b.group(&name, r"[^ \t|\[]+\.[^ \t|\[]*:\d+"))
                }
                TokenKind::Quoted => format!(r#""{}""#, b.group(&name, QUOTED_BODY)),
                TokenKind::Colon => format!("{}:", b.group(&name, r"[^ \t|]*")),
                // Mostly `-`, but a header of the same length aligns whatever is there.
                TokenKind::Dash => b.group(&name, WORD),
                TokenKind::Pipe => b.group(&name, r"\|"),
            }
        };
        slot += 1 + usize::from(c.split);
        if c.optional {
            b.note("optional columns may be matched by a neighbouring token of the same shape");
        }
        // Separators belong to their column: an optional column takes them along.
        let mut joined = String::new();
        let mut prev_pipe = None;
        for p in parts.drain(..).chain([Atom {
            pattern: value,
            optional: false,
            pipe: false,
            bracket: false,
            glued: false,
        }]) {
            if let Some(prev) = prev_pipe {
                joined += if prev || p.pipe { r"[ \t]*" } else { r"[ \t]+" };
            }
            prev_pipe = Some(p.pipe);
            joined += &p.pattern;
        }
        atoms.push(Atom {
            pattern: joined,
            optional: c.optional,
            pipe: c.separators.first() == Some(&TokenKind::Pipe),
            bracket: c.separators.is_empty() && c.token == TokenKind::Bracket,
            glued,
        });
    }
    extra(b, &mut atoms, extras_after, &mut slot);
    for &k in trailing {
        atoms.push(Atom {
            pattern: separator(k).into(),
            optional: false,
            pipe: k == TokenKind::Pipe,
            bracket: false,
            glued: false,
        });
    }
    let mut out = String::from(r"^[ \t]*");
    let mut glue = false;
    for (i, a) in atoms.iter().enumerate() {
        // `[a][b]` (#156): no blank needed between brackets.
        let after_bracket = i > 0 && atoms[i - 1].bracket && !atoms[i - 1].optional;
        let g = if a.pipe || (a.bracket && after_bracket) || (i > 0 && atoms[i - 1].glued) {
            r"[ \t]*"
        } else {
            r"[ \t]+"
        };
        match (a.optional, glue) {
            (true, true) => out += &format!("(?:{g}{})?", a.pattern),
            (true, false) => out += &format!(r"(?:{}[ \t]+)?", a.pattern),
            (false, true) => out += &format!("{g}{}", a.pattern),
            (false, false) => {
                out += &a.pattern;
                glue = true;
            }
        }
    }
    // A header token ends at a blank (or a `|`), so the message cannot start right after it.
    let glue = match atoms.last() {
        Some(a) if a.pipe || a.glued || closing_bracket => r"[ \t]*",
        _ => r"(?:[ \t]+|$)",
    };
    out += &format!("{glue}{}$", b.group("message", ".*"));
    out
}
