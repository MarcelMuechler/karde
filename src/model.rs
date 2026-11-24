//! Datenmodell: [`Source`], [`Event`], [`Schema`], [`Template`] und [`Confidence`].
//!
//! Events speichern nur ihre Werte und Verweise. Feldnamen, Typen und Template-Texte stehen
//! einmal in [`Structure`] und werden nicht pro Event wiederholt.

use std::fmt;

/// Sicherheit einer Erkennung im Bereich `0.0..=1.0`.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Confidence(f32);

impl Confidence {
    pub const CERTAIN: Self = Self(1.0);

    /// `None` bei Werten außerhalb von `0.0..=1.0` oder NaN.
    pub fn new(value: f32) -> Option<Self> {
        (0.0..=1.0).contains(&value).then_some(Self(value))
    }

    pub fn get(self) -> f32 {
        self.0
    }
}

/// Herkunft der Daten.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub name: String,
    /// Erkannter Zeichensatz, z. B. `"UTF-8"` oder `"UTF-16LE"`.
    pub encoding: String,
    pub compression: Compression,
    pub capabilities: Capabilities,
}

/// Was mit einer Quelle möglich ist. Stichprobe und Zugriff auf Originaldaten richten sich danach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Wahlfreier Zugriff per Byte-Offset (reguläre, unkomprimierte Datei).
    pub seekable: bool,
    /// Die Quelle kann ein zweites Mal gelesen werden. `false` bei stdin/Pipes: Originaldaten
    /// sind dann nur während des einen Durchlaufs verfügbar.
    pub rereadable: bool,
    /// Größe in Bytes, falls im Voraus bekannt.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
}

/// Position eines Events in den Originaldaten.
///
/// `offset`/`len` beziehen sich auf die Originalbytes (bei komprimierten Quellen auf den
/// dekomprimierten Stream, siehe #34), nie auf dekodierten Text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub offset: u64,
    pub len: u64,
    /// Erste Zeile des Events, 1-basiert.
    pub line: u64,
}

/// Index in [`Structure::schemas`].
pub type SchemaId = usize;
/// Index in [`Structure::templates`]. Nur innerhalb einer [`Structure`] gültig; stabil über
/// Läufe hinweg ist erst [`Template::fingerprint`].
pub type TemplateId = usize;

/// Ergebnis der Strukturerkennung einer Quelle: alles, was Events gemeinsam haben.
#[derive(Debug, Clone, PartialEq)]
pub struct Structure {
    pub source: Source,
    /// Mehrere Schemas pro Quelle sind erlaubt (z. B. vermischte Formate).
    pub schemas: Vec<Schema>,
    pub templates: Vec<Template>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    JsonLines,
    Logfmt,
    Csv,
    Syslog3164,
    Syslog5424,
    /// Unbekanntes Textformat, Struktur statistisch erkannt.
    Text,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    pub format: Format,
    pub fields: Vec<FieldDef>,
    /// Index des Feldes, das die Freitext-Nachricht enthält (Eingabe für Template-Mining).
    pub message: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldDef {
    /// Bei unbekannter Bedeutung ein neutraler Name wie `field_1`, nie ein geratener.
    pub name: String,
    pub data_type: DataType,
    /// Feld fehlt in manchen Events.
    pub optional: bool,
    /// Wie sicher sind die Feldgrenzen?
    pub extraction: Confidence,
    /// Wie sicher ist [`FieldDef::data_type`]?
    pub type_confidence: Confidence,
    /// Bedeutung des Feldes. `None` heißt ausdrücklich: unbekannt.
    pub semantic: Option<Semantic>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Semantic {
    /// z. B. `"source_ip"`, `"process_id"`.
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
    /// Verschiedene Typen in verschiedenen Events (z. B. JSON-Feld mal Zahl, mal Text).
    Mixed,
    Object(Vec<FieldDef>),
    Array(Box<DataType>),
}

/// Wert eines Feldes.
///
/// Erkannte Texttypen (IP, Zeitstempel, …) bleiben als [`Value::Str`] im Originalwortlaut;
/// die Interpretation steht in [`DataType`]. Normalisierte Werte kommen mit #14/#15.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Value>),
    /// Verschachtelte Objekte behalten ihre Schlüssel, weil JSON-Schlüssel oft dynamisch sind.
    Object(Vec<(String, Value)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// `None`: Raw-Event ohne erkannte Struktur; Inhalt nur über [`Event::span`].
    pub schema: Option<SchemaId>,
    /// Positional zu [`Schema::fields`]. `None` = Feld fehlt, `Some(Value::Null)` = Feld ist null.
    pub values: Vec<Option<Value>>,
    pub span: Span,
    pub template: Option<TemplateId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub tokens: Vec<TemplateToken>,
    /// Stabile Identifikation über Läufe hinweg; `None` solange das Mining nicht abgeschlossen ist.
    pub fingerprint: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TemplateToken {
    Literal(String),
    Param(DataType),
}

/// Ein Event passt nicht zu seiner [`Structure`].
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
            Self::UnknownSchema(id) => write!(f, "unbekanntes Schema {id}"),
            Self::UnknownTemplate(id) => write!(f, "unbekanntes Template {id}"),
            Self::RawEventWithValues => write!(f, "Raw-Event darf keine Werte haben"),
            Self::FieldCount { expected, found } => {
                write!(f, "{found} Werte, Schema hat {expected} Felder")
            }
            Self::MissingRequired(name) => write!(f, "Pflichtfeld {name} fehlt"),
            Self::TypeMismatch(name) => write!(f, "Wert passt nicht zum Typ von {name}"),
        }
    }
}

impl std::error::Error for ModelError {}

impl Structure {
    /// Prüft, ob ein Event zu dieser Struktur passt. Für Parser-Tests und Debug-Prüfungen.
    pub fn check(&self, event: &Event) -> Result<(), ModelError> {
        if let Some(t) = event.template
            && t >= self.templates.len()
        {
            return Err(ModelError::UnknownTemplate(t));
        }
        let Some(id) = event.schema else {
            return match event.values.is_empty() {
                true => Ok(()),
                false => Err(ModelError::RawEventWithValues),
            };
        };
        let schema = self.schemas.get(id).ok_or(ModelError::UnknownSchema(id))?;
        if event.values.len() != schema.fields.len() {
            return Err(ModelError::FieldCount {
                expected: schema.fields.len(),
                found: event.values.len(),
            });
        }
        for (field, value) in schema.fields.iter().zip(&event.values) {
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
            for field in fields {
                let v = entries
                    .iter()
                    .find(|(k, _)| *k == field.name)
                    .map(|(_, v)| v);
                check_field(field, v)?;
            }
            true
        }
        // Texttypen werden im Originalwortlaut gespeichert, auch Zahlen aus Textlogs.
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

    /// Vermischte Formate aus #62: zwei Textschemas, ein JSON-Schema, Templates.
    fn mixed() -> Structure {
        let text_a = Schema {
            format: Format::Text,
            fields: vec![
                field("timestamp", DataType::Timestamp, false),
                field("level", DataType::Level, false),
                field("message", DataType::String, false),
            ],
            message: Some(2),
        };
        let text_b = Schema {
            format: Format::Text,
            fields: vec![
                field("field_1", DataType::String, false),
                field("timestamp", DataType::Timestamp, false),
                field("message", DataType::String, false),
            ],
            message: Some(2),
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
        };
        Structure {
            source: Source {
                name: "mixed.log".into(),
                encoding: "UTF-8".into(),
                compression: Compression::None,
                capabilities: Capabilities {
                    seekable: true,
                    rereadable: true,
                    size: None,
                },
            },
            schemas: vec![text_a, text_b, json],
            templates: vec![Template {
                tokens: vec![
                    TemplateToken::Literal("Query completed in".into()),
                    TemplateToken::Param(DataType::Duration),
                ],
                fingerprint: None,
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
                span: span(1),
                template: None,
            },
            Event {
                schema: Some(1),
                values: vec![s("database"), s("20:01:03"), s("Query completed in 40ms")],
                span: span(3),
                template: Some(0),
            },
            Event {
                schema: Some(2),
                values: vec![s("health"), s("ok"), None],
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
            span: span(1),
            template: None,
        };
        assert_eq!(st.check(&e), Ok(()));

        // Pflichtfeld im verschachtelten Objekt fehlt.
        e.values[2] = details(vec![("retry".into(), Value::Int(3))]);
        assert_eq!(
            st.check(&e),
            Err(ModelError::MissingRequired("tags".into()))
        );

        // Falscher Typ im Array.
        e.values[2] = details(vec![("tags".into(), Value::Array(vec![Value::Int(1)]))]);
        assert_eq!(st.check(&e), Err(ModelError::TypeMismatch("tags".into())));
    }

    #[test]
    fn raw_event_for_unparseable_bytes() {
        // z. B. ungültiges UTF-8: kein Schema, Inhalt nur über die Byte-Position.
        let st = mixed();
        let mut e = Event {
            schema: None,
            values: vec![],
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
