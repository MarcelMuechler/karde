//! Data model: [`Source`], [`Event`], [`Schema`], [`Template`] and [`Confidence`].
//!
//! Events store only their values and references. Field names, types and template texts live
//! once in [`Structure`] and are not repeated per event.

use std::collections::HashMap;
use std::fmt;

/// Certainty of a detection in the range `0.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Confidence(f32);

impl Confidence {
    pub const CERTAIN: Self = Self(1.0);

    /// `None` for values outside `0.0..=1.0` or NaN.
    pub fn new(value: f32) -> Option<Self> {
        (0.0..=1.0).contains(&value).then_some(Self(value))
    }

    pub fn get(self) -> f32 {
        self.0
    }

    pub fn min(self, other: Self) -> Self {
        Self(self.0.min(other.0))
    }
}

/// Origin of the data.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub name: String,
    /// Detected character encoding, e.g. `"UTF-8"` or `"UTF-16LE"`.
    pub encoding: String,
    pub compression: Compression,
    pub capabilities: Capabilities,
    /// Last modification of a regular file; completes partial timestamps (#128).
    pub modified: Option<std::time::SystemTime>,
    /// Declared offset of local times in the source (`Z` or `±HH:MM`), never guessed (#128).
    pub time_zone: Option<String>,
}

/// What a source allows. Sampling and access to original data depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Random access by byte offset (regular, uncompressed file).
    pub seekable: bool,
    /// The source can be read a second time. `false` for stdin/pipes: original data is then only
    /// available during the single pass.
    pub rereadable: bool,
    /// Size in bytes, if known in advance.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
}

/// Position of an event in the original data.
///
/// `offset`/`len` refer to the original bytes (for compressed sources to the decompressed
/// stream, see #34), never to decoded text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub offset: u64,
    pub len: u64,
    /// First line of the event, 1-based.
    pub line: u64,
}

/// Index into [`Structure::schemas`].
pub type SchemaId = usize;
/// Index into [`Structure::templates`]. Only valid within one [`Structure`]; only
/// [`Template::fingerprint`] is stable across runs.
pub type TemplateId = usize;

/// Result of structure discovery for one source: everything events have in common.
#[derive(Debug, Clone, PartialEq)]
pub struct Structure {
    pub source: Source,
    /// Several schemas per source are allowed (e.g. mixed formats).
    pub schemas: Vec<Schema>,
    pub templates: Vec<Template>,
    /// No format fits most of the sample (#336): the schemas each cover a group of its lines.
    pub mixed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    JsonLines,
    /// A complete JSON array on one physical line.
    JsonArray,
    /// One XML element per line (#137).
    Xml,
    Logfmt,
    Csv,
    /// User-declared byte columns in the decoded line.
    FixedWidth,
    Syslog3164,
    Syslog5424,
    /// Common / Combined Log Format of web servers.
    AccessLog,
    /// ArcSight Common Event Format.
    Cef,
    /// QRadar Log Event Extended Format.
    Leef,
    /// A MySQL file slow-query record.
    MysqlSlow,
    /// Unknown text format, structure discovered statistically.
    Text,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    pub format: Format,
    pub fields: Vec<FieldDef>,
    /// Index of the field holding the free-text message (input for template mining).
    pub message: Option<usize>,
    /// How certain is it that the lines follow this schema: the format detection score, lowered
    /// by [`Schema::validation`].
    pub confidence: Confidence,
    /// Check on sample lines the schema was not derived from; `None` if the sample was too small.
    pub validation: Option<Validation>,
    /// How lines are split into the fields; with it, the schema parses new input without
    /// discovery (#13).
    pub parser: ParserSpec,
}

/// Declarative description of a format parser (#56): what a line looks like, not how it was
/// found. Saved profiles and exports (regex, Grok) are built from it.
#[derive(Debug, Clone, PartialEq)]
pub enum ParserSpec {
    /// The format's syntax defines the fields (JSON Lines, logfmt, syslog).
    Fixed,
    /// Zero-based UTF-8 byte starts, beginning at zero. The last field extends to EOL.
    FixedWidth {
        starts: Vec<usize>,
        names: Vec<String>,
    },
    Csv {
        delimiter: char,
        /// Column names, in column order.
        names: Vec<String>,
        /// The header row, which is not a record.
        header: Option<String>,
    },
    /// Unknown text format: header tokens, then the free-text message.
    Text {
        boundary: TextBoundary,
        columns: Vec<TextColumn>,
        /// Optional extra tokens allowed after the last column.
        extras_after: usize,
        /// Separator tokens after the last column, before the message (#131).
        trailing: Vec<TokenKind>,
    },
}

/// Kind of a header token in a text log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Whitespace-delimited word; a compound timestamp (`Jun 14 15:16:01`) counts as one.
    Word,
    /// `[...]`, possibly nested.
    Bracket,
    /// `<digits>`, e.g. Veeam's thread `<07>` (#341).
    Angle,
    /// `"..."` with `\"` escapes.
    Quoted,
    /// Word ending with `:`, or a lone `:`.
    Colon,
    /// Source location closing a header, `file.go:12]` (klog/glog, #395).
    Location,
    /// Lone `-`.
    Dash,
    /// `|`, also without blanks around it.
    Pipe,
}

/// Where the header of a text log ends and the message begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextBoundary {
    /// After the `k`-th token (1-based) of this kind and `then` more tokens (#175).
    After {
        kind: TokenKind,
        k: usize,
        then: usize,
    },
    /// After a fixed number of tokens.
    Count(usize),
}

/// A base header column of a text log.
#[derive(Debug, Clone, PartialEq)]
pub struct TextColumn {
    pub token: TokenKind,
    /// Type of the token's value; a header matches the column only with this type.
    pub value: DataType,
    /// The column may be missing from a header.
    pub optional: bool,
    /// `name[x]` / `name@n` values are split into two fields.
    pub split: bool,
    /// Optional extra tokens allowed before this column.
    pub extras_before: usize,
    /// Separator tokens (`Dash`, `Pipe`, lone `Colon`) right before the value (#131).
    pub separators: Vec<TokenKind>,
    /// Whitespace-separated words of the value, e.g. 3 for `Jun 14 15:16:01`.
    pub words: usize,
}

/// How a format and schema derived from one part of the sample fit the other part (#59).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Validation {
    /// Non-blank validation lines.
    pub lines: usize,
    /// Share of them that parse and fit the schema derived from the other part.
    pub fit: Confidence,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldDef {
    /// For unknown meaning a neutral name like `field_1`, never a guessed one.
    pub name: String,
    pub data_type: DataType,
    /// The field is missing in some events.
    pub optional: bool,
    /// How certain are the field boundaries?
    pub extraction: Confidence,
    /// How certain is [`FieldDef::data_type`]?
    pub type_confidence: Confidence,
    /// Meaning of the field. `None` explicitly means: unknown.
    pub semantic: Option<Semantic>,
    /// Where the value comes from, if a profile corrected the field (#50); `None`: the parsed
    /// value of the same name.
    pub source: Option<FieldSource>,
}

/// A field corrected in a profile (#50): its value is taken from the parsed record differently.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldSource {
    /// The value of another key: a renamed field.
    Key(String),
    /// Text values of several keys joined by a separator, missing ones skipped: merged fields.
    Join {
        keys: Vec<String>,
        separator: String,
    },
    /// One part of a text value split by a separator: a split field.
    Part {
        key: String,
        separator: String,
        index: usize,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Semantic {
    /// e.g. `"source_ip"`, `"process_id"`.
    pub meaning: String,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DataType {
    Bool,
    Int,
    Float,
    String,
    Timestamp,
    Level,
    Duration,
    Size,
    Ipv4,
    Ipv6,
    Mac,
    Uuid,
    Hex,
    Url,
    Path,
    Email,
    /// Different types in different events (e.g. a JSON field that is sometimes a number, sometimes text).
    Mixed,
    Object(Vec<FieldDef>),
    Array(Box<DataType>),
}

impl DataType {
    /// All types without content, i.e. all but `Object` and `Array`.
    pub const SIMPLE: [DataType; 17] = [
        Self::Bool,
        Self::Int,
        Self::Float,
        Self::String,
        Self::Timestamp,
        Self::Level,
        Self::Duration,
        Self::Size,
        Self::Ipv4,
        Self::Ipv6,
        Self::Mac,
        Self::Uuid,
        Self::Hex,
        Self::Url,
        Self::Path,
        Self::Email,
        Self::Mixed,
    ];

    /// Lower-case name, part of the output contract and of template fingerprints (#46).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
            Self::String => "string",
            Self::Timestamp => "timestamp",
            Self::Level => "level",
            Self::Duration => "duration",
            Self::Size => "size",
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
            Self::Mac => "mac",
            Self::Uuid => "uuid",
            Self::Hex => "hex",
            Self::Url => "url",
            Self::Path => "path",
            Self::Email => "email",
            Self::Mixed => "mixed",
            Self::Object(_) => "object",
            Self::Array(_) => "array",
        }
    }
}

/// Value of a field.
///
/// Detected text types (IP, timestamp, …) stay verbatim as [`Value::Str`]; the interpretation
/// lives in [`DataType`]. Normalized values come with #14/#15.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Value>),
    /// Nested objects keep their keys because JSON keys are often dynamic.
    Object(Vec<(String, Value)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// `None`: raw event without detected structure; content only via [`Event::span`].
    pub schema: Option<SchemaId>,
    /// Positional to [`Schema::fields`]. `None` = field missing, `Some(Value::Null)` = field is null.
    pub values: Vec<Option<Value>>,
    /// Values whose keys the schema does not know (#91), in line order; e.g. a field that never
    /// occurred in the discovery sample. Only for formats that name their fields in every line.
    pub extra: Vec<(String, Value)>,
    pub span: Span,
    pub template: Option<TemplateId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub tokens: Vec<TemplateToken>,
    /// Number of events with this template.
    pub events: u64,
    /// Stable identification across runs; `None` until mining is finished.
    pub fingerprint: Option<u64>,
}

/// Part of a [`Template`]. Literals include their whitespace, so the template text is the
/// concatenation of the tokens (parameters can sit inside a word, e.g. `uid=<*>`).
#[derive(Debug, Clone, PartialEq)]
pub enum TemplateToken {
    Literal(String),
    Param(DataType),
}

/// An event does not fit its [`Structure`].
#[derive(Debug, Clone, PartialEq)]
pub enum ModelError {
    UnknownSchema(SchemaId),
    UnknownTemplate(TemplateId),
    RawEventWithValues,
    FieldCount { expected: usize, found: usize },
    MissingRequired(String),
    TypeMismatch(String),
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSchema(id) => write!(f, "unknown schema {id}"),
            Self::UnknownTemplate(id) => write!(f, "unknown template {id}"),
            Self::RawEventWithValues => write!(f, "raw event must not have values"),
            Self::FieldCount { expected, found } => {
                write!(f, "{found} values, schema has {expected} fields")
            }
            Self::MissingRequired(name) => write!(f, "required field {name} is missing"),
            Self::TypeMismatch(name) => write!(f, "value does not match the type of {name}"),
        }
    }
}

impl std::error::Error for ModelError {}

impl Structure {
    /// Checks whether an event fits this structure. For parser tests and debug checks.
    pub fn check(&self, event: &Event) -> Result<(), ModelError> {
        if let Some(t) = event.template
            && t >= self.templates.len()
        {
            return Err(ModelError::UnknownTemplate(t));
        }
        let Some(id) = event.schema else {
            return match event.values.is_empty() && event.extra.is_empty() {
                true => Ok(()),
                false => Err(ModelError::RawEventWithValues),
            };
        };
        let schema = self.schemas.get(id).ok_or(ModelError::UnknownSchema(id))?;
        schema.check(&event.values)
    }
}

impl Schema {
    /// Checks whether positional values fit this schema.
    pub fn check(&self, values: &[Option<Value>]) -> Result<(), ModelError> {
        if values.len() != self.fields.len() {
            return Err(ModelError::FieldCount {
                expected: self.fields.len(),
                found: values.len(),
            });
        }
        for (field, value) in self.fields.iter().zip(values) {
            check_field(field, value.as_ref())?;
        }
        Ok(())
    }
}

fn check_field(field: &FieldDef, value: Option<&Value>) -> Result<(), ModelError> {
    match value {
        None if field.optional => Ok(()),
        None => Err(ModelError::MissingRequired(field.name.clone())),
        Some(v) => check_value(&field.name, &field.data_type, v),
    }
}

fn check_value(name: &str, ty: &DataType, value: &Value) -> Result<(), ModelError> {
    let ok = match (ty, value) {
        (_, Value::Null) | (DataType::Mixed, _) => true,
        (DataType::Bool, Value::Bool(_)) | (DataType::Int, Value::Int(_)) => true,
        (DataType::Float, Value::Float(_) | Value::Int(_)) => true,
        (DataType::Array(inner), Value::Array(items)) => {
            for item in items {
                check_value(name, inner, item)?;
            }
            true
        }
        (DataType::Object(fields), Value::Object(entries)) => {
            // Wide objects are searched through an index (#150).
            let index: Option<HashMap<&str, &Value>> = (entries.len() >= 64).then(|| {
                let entries = entries.iter().rev();
                entries.map(|(k, v)| (k.as_str(), v)).collect()
            });
            for field in fields {
                let v = match &index {
                    Some(index) => index.get(field.name.as_str()).copied(),
                    None => entries
                        .iter()
                        .find(|(k, _)| *k == field.name)
                        .map(|(_, v)| v),
                };
                check_field(field, v)?;
            }
            true
        }
        // Text types are stored verbatim, including numbers from text logs.
        (DataType::Object(_) | DataType::Array(_) | DataType::Bool, _) => false,
        (_, Value::Str(_)) => true,
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(ModelError::TypeMismatch(name.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(v: f32) -> Confidence {
        Confidence::new(v).unwrap()
    }

    fn field(name: &str, data_type: DataType, optional: bool) -> FieldDef {
        FieldDef {
            name: name.into(),
            data_type,
            optional,
            extraction: Confidence::CERTAIN,
            type_confidence: c(0.9),
            semantic: None,
            source: None,
        }
    }

    fn span(line: u64) -> Span {
        Span {
            offset: 0,
            len: 10,
            line,
        }
    }

    fn s(v: &str) -> Option<Value> {
        Some(Value::Str(v.into()))
    }

    /// Mixed formats from #62: two text schemas, one JSON schema, templates.
    fn mixed() -> Structure {
        let text_a = Schema {
            format: Format::Text,
            fields: vec![
                field("timestamp", DataType::Timestamp, false),
                field("level", DataType::Level, false),
                field("message", DataType::String, false),
            ],
            message: Some(2),
            confidence: Confidence::CERTAIN,
            validation: None,
            parser: ParserSpec::Fixed,
        };
        let text_b = Schema {
            format: Format::Text,
            fields: vec![
                field("field_1", DataType::String, false),
                field("timestamp", DataType::Timestamp, false),
                field("message", DataType::String, false),
            ],
            message: Some(2),
            confidence: Confidence::CERTAIN,
            validation: None,
            parser: ParserSpec::Fixed,
        };
        let json = Schema {
            format: Format::JsonLines,
            fields: vec![
                field("event", DataType::String, false),
                field("status", DataType::String, false),
                field(
                    "details",
                    DataType::Object(vec![
                        field("tags", DataType::Array(Box::new(DataType::String)), false),
                        field("retry", DataType::Int, true),
                    ]),
                    true,
                ),
            ],
            message: None,
            confidence: Confidence::CERTAIN,
            validation: None,
            parser: ParserSpec::Fixed,
        };
        Structure {
            mixed: true,
            source: Source {
                name: "mixed.log".into(),
                encoding: "UTF-8".into(),
                compression: Compression::None,
                capabilities: Capabilities {
                    seekable: true,
                    rereadable: true,
                    size: None,
                },
                modified: None,
                time_zone: None,
            },
            schemas: vec![text_a, text_b, json],
            templates: vec![Template {
                tokens: vec![
                    TemplateToken::Literal("Query completed in".into()),
                    TemplateToken::Param(DataType::Duration),
                ],
                fingerprint: None,
                events: 1,
            }],
        }
    }

    #[test]
    fn mixed_formats_fit_one_structure() {
        let st = mixed();
        let events = [
            Event {
                schema: Some(0),
                values: vec![
                    s("2026-11-24 20:01:01"),
                    s("INFO"),
                    s("Application started"),
                ],
                extra: Vec::new(),
                span: span(1),
                template: None,
            },
            Event {
                schema: Some(1),
                values: vec![s("database"), s("20:01:03"), s("Query completed in 40ms")],
                extra: Vec::new(),
                span: span(3),
                template: Some(0),
            },
            Event {
                schema: Some(2),
                values: vec![s("health"), s("ok"), None],
                extra: Vec::new(),
                span: span(6),
                template: None,
            },
        ];
        for e in &events {
            assert_eq!(st.check(e), Ok(()), "{e:?}");
        }
    }

    #[test]
    fn nested_json_with_null_and_missing() {
        let st = mixed();
        let details = |entries| Some(Value::Object(entries));
        let tags = Value::Array(vec![Value::Str("a".into()), Value::Null]);
        let mut e = Event {
            schema: Some(2),
            values: vec![
                s("health"),
                Some(Value::Null),
                details(vec![("tags".into(), tags)]),
            ],
            extra: Vec::new(),
            span: span(1),
            template: None,
        };
        assert_eq!(st.check(&e), Ok(()));

        // Required field missing in the nested object.
        e.values[2] = details(vec![("retry".into(), Value::Int(3))]);
        assert_eq!(
            st.check(&e),
            Err(ModelError::MissingRequired("tags".into()))
        );

        // Wrong type inside the array.
        e.values[2] = details(vec![("tags".into(), Value::Array(vec![Value::Int(1)]))]);
        assert_eq!(st.check(&e), Err(ModelError::TypeMismatch("tags".into())));
    }

    #[test]
    fn raw_event_for_unparseable_bytes() {
        // e.g. invalid UTF-8: no schema, content only via the byte position.
        let st = mixed();
        let mut e = Event {
            schema: None,
            values: vec![],
            extra: Vec::new(),
            span: span(4),
            template: None,
        };
        assert_eq!(st.check(&e), Ok(()));
        e.values.push(s("x"));
        assert_eq!(st.check(&e), Err(ModelError::RawEventWithValues));
    }

    #[test]
    fn invalid_references_and_counts() {
        let st = mixed();
        let e = |schema, values, template| Event {
            schema,
            values,
            extra: Vec::new(),
            span: span(1),
            template,
        };
        assert_eq!(
            st.check(&e(Some(9), vec![], None)),
            Err(ModelError::UnknownSchema(9))
        );
        assert_eq!(
            st.check(&e(None, vec![], Some(5))),
            Err(ModelError::UnknownTemplate(5))
        );
        assert_eq!(
            st.check(&e(Some(0), vec![s("x")], None)),
            Err(ModelError::FieldCount {
                expected: 3,
                found: 1
            })
        );
        assert_eq!(
            st.check(&e(Some(0), vec![s("t"), None, s("m")], None)),
            Err(ModelError::MissingRequired("level".into()))
        );
        assert_eq!(
            st.check(&e(Some(0), vec![s("t"), Some(Value::Int(1)), s("m")], None)),
            Err(ModelError::TypeMismatch("level".into()))
        );
    }

    #[test]
    fn confidence_range() {
        assert!(Confidence::new(0.0).is_some());
        assert!(Confidence::new(1.0).is_some());
        assert!(Confidence::new(-0.1).is_none());
        assert!(Confidence::new(1.1).is_none());
        assert!(Confidence::new(f32::NAN).is_none());
    }
}
