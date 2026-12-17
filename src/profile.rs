//! A schema document ([`crate::output::schema`]) read back as a profile (#13): parse new input
//! of the same format without discovery.
//!
//! Only what parsing needs is read: format, fields, message field and the declarative parser
//! description (#56). Templates, validation and the source are run results and ignored.

use std::collections::HashSet;

use serde_json::Value as J;

use crate::model::{
    Confidence, DataType, FieldDef, FieldSource, Format, ParserSpec, Schema, Semantic,
    TextBoundary, TextColumn, TokenKind,
};
use crate::output::{CONTRACT_VERSION, format_name, token_kind_name};

type Result<T> = std::result::Result<T, String>;

/// The schema of a profile document with exactly one. Errors name what is missing or invalid.
pub fn read(doc: &J) -> Result<Schema> {
    let mut schemas = read_all(doc)?;
    match schemas.len() {
        1 => Ok(schemas.remove(0)),
        n => Err(format!("a profile needs exactly one schema, found {n}")),
    }
}

/// All schemas of a profile document, in schema id order (#62). An empty list keeps events raw.
pub fn read_all(doc: &J) -> Result<Vec<Schema>> {
    match doc.get("version").and_then(J::as_u64) {
        Some(CONTRACT_VERSION) => {}
        Some(v) => {
            return Err(format!(
                "unsupported profile version {v}, expected {CONTRACT_VERSION}"
            ));
        }
        None => return Err("not a profile: missing \"version\"".into()),
    }
    let schemas = doc
        .get("schemas")
        .and_then(J::as_array)
        .ok_or("missing \"schemas\"")?;
    schemas.iter().map(schema).collect()
}

fn schema(schema: &J) -> Result<Schema> {
    let format = str_of(schema, "format")?;
    let format = [
        Format::JsonLines,
        Format::JsonArray,
        Format::Xml,
        Format::Logfmt,
        Format::Csv,
        Format::FixedWidth,
        Format::Syslog3164,
        Format::Syslog5424,
        Format::AccessLog,
        Format::Cef,
        Format::Leef,
        Format::MysqlSlow,
        Format::Text,
    ]
    .into_iter()
    .find(|f| format_name(*f) == format)
    .ok_or_else(|| format!("unknown format {format:?}"))?;
    let fields = fields(schema.get("fields"))?;
    let message = match schema.get("message") {
        None | Some(J::Null) => None,
        Some(m) => {
            let m = m.as_str().ok_or("\"message\" must be a field name")?;
            Some(
                fields
                    .iter()
                    .position(|f| f.name == m)
                    .ok_or_else(|| format!("message field {m:?} is not a field"))?,
            )
        }
    };
    let parser = parser(format, schema.get("parser").unwrap_or(&J::Null))?;
    crate::format::parser(format, &parser)
        .ok_or("the profile's parser description does not fit its format")?;
    Ok(Schema {
        format,
        fields,
        message,
        confidence: confidence(schema, "confidence")?,
        validation: None,
        parser,
    })
}

fn str_of<'a>(j: &'a J, key: &str) -> Result<&'a str> {
    j.get(key)
        .and_then(J::as_str)
        .ok_or_else(|| format!("missing string {key:?}"))
}

fn usize_of(j: &J, key: &str) -> Result<usize> {
    j.get(key)
        .and_then(J::as_u64)
        .ok_or_else(|| format!("missing number {key:?}"))?
        .try_into()
        .map_err(|_| format!("number {key:?} is out of range"))
}

fn bool_of(j: &J, key: &str) -> Result<bool> {
    j.get(key)
        .and_then(J::as_bool)
        .ok_or_else(|| format!("missing bool {key:?}"))
}

fn confidence(j: &J, key: &str) -> Result<Confidence> {
    j.get(key)
        .and_then(J::as_f64)
        .and_then(|c| Confidence::new(c as f32))
        .ok_or_else(|| format!("{key:?} must be a number in 0..=1"))
}

fn fields(j: Option<&J>) -> Result<Vec<FieldDef>> {
    let list = j.and_then(J::as_array).ok_or("missing \"fields\"")?;
    let fields = list.iter().map(field).collect::<Result<Vec<_>>>()?;
    let mut names = HashSet::with_capacity(fields.len());
    if let Some(duplicate) = fields
        .iter()
        .find(|field| !names.insert(field.name.as_str()))
    {
        return Err(format!("duplicate field {:?}", duplicate.name));
    }
    Ok(fields)
}

fn field(j: &J) -> Result<FieldDef> {
    let name = str_of(j, "name")?;
    let semantic = match j.get("semantic") {
        None | Some(J::Null) => None,
        Some(s) => Some(Semantic {
            meaning: str_of(s, "meaning")?.into(),
            confidence: confidence(s, "confidence")?,
        }),
    };
    Ok(FieldDef {
        name: name.into(),
        data_type: data_type(j).map_err(|e| format!("field {name:?}: {e}"))?,
        optional: bool_of(j, "optional")?,
        extraction: confidence(j, "extraction")?,
        type_confidence: confidence(j, "type_confidence")?,
        semantic,
        source: source(j).map_err(|e| format!("field {name:?}: {e}"))?,
    })
}

/// A correction (#50): `"source": "key"` renames, `"source": ["a", "b"], "join": " "` merges,
/// `"source": "key", "split": " ", "part": 1` splits.
fn source(j: &J) -> Result<Option<FieldSource>> {
    let text = |key: &str, default: &str| match j.get(key) {
        None => Ok(default.to_string()),
        Some(v) => v
            .as_str()
            .map(String::from)
            .ok_or(format!("{key:?} must be a string")),
    };
    match j.get("source") {
        None | Some(J::Null) => Ok(None),
        Some(J::String(key)) if j.get("split").is_some() => Ok(Some(FieldSource::Part {
            key: key.clone(),
            separator: text("split", " ")?,
            index: j.get("part").map_or(Ok(0), |_| usize_of(j, "part"))?,
        })),
        Some(J::String(key)) => Ok(Some(FieldSource::Key(key.clone()))),
        Some(J::Array(keys)) => {
            let keys: Option<Vec<String>> =
                keys.iter().map(|k| k.as_str().map(String::from)).collect();
            Ok(Some(FieldSource::Join {
                keys: keys
                    .filter(|k| !k.is_empty())
                    .ok_or("\"source\" must list key names")?,
                separator: text("join", " ")?,
            }))
        }
        Some(_) => Err("\"source\" must be a key name or a list of key names".into()),
    }
}

fn data_type(j: &J) -> Result<DataType> {
    match str_of(j, "type")? {
        "object" => Ok(DataType::Object(fields(j.get("fields"))?)),
        "array" => Ok(DataType::Array(Box::new(data_type(
            j.get("items").ok_or("missing \"items\"")?,
        )?))),
        name => simple_type(name),
    }
}

fn simple_type(name: &str) -> Result<DataType> {
    DataType::SIMPLE
        .into_iter()
        .find(|t| t.name() == name)
        .ok_or_else(|| format!("unknown type {name:?}"))
}

fn token_kind(name: &str) -> Result<TokenKind> {
    use TokenKind::*;
    [Word, Bracket, Angle, Quoted, Colon, Location, Dash, Pipe]
        .into_iter()
        .find(|k| token_kind_name(*k) == name)
        .ok_or_else(|| format!("unknown token kind {name:?}"))
}

fn parser(format: Format, j: &J) -> Result<ParserSpec> {
    if j.is_null() {
        return Ok(ParserSpec::Fixed);
    }
    if format == Format::FixedWidth {
        let starts = j
            .get("starts")
            .and_then(J::as_array)
            .and_then(|values| values.iter().map(|n| n.as_u64()?.try_into().ok()).collect())
            .ok_or("fixed-width starts must be an array of nonnegative integers")?;
        let names = j
            .get("names")
            .and_then(J::as_array)
            .and_then(|n| n.iter().map(|v| v.as_str().map(String::from)).collect())
            .ok_or("fixed-width names must be an array of strings")?;
        return Ok(ParserSpec::FixedWidth { starts, names });
    }
    if let Some(d) = j.get("delimiter") {
        let mut chars = d.as_str().unwrap_or_default().chars();
        let (Some(delimiter), None) = (chars.next(), chars.next()) else {
            return Err("\"delimiter\" must be one character".into());
        };
        let names = j
            .get("names")
            .and_then(J::as_array)
            .and_then(|n| n.iter().map(|v| v.as_str().map(String::from)).collect())
            .ok_or("missing \"names\"")?;
        let header = j.get("header").and_then(J::as_str).map(String::from);
        return Ok(ParserSpec::Csv {
            delimiter,
            names,
            header,
        });
    }
    let b = j.get("boundary").ok_or("missing parser \"boundary\"")?;
    let boundary = match b.get("count") {
        Some(_) => TextBoundary::Count(usize_of(b, "count")?),
        None => TextBoundary::After {
            kind: token_kind(str_of(b, "after")?)?,
            k: usize_of(b, "k")?,
            then: match b.get("then") {
                Some(_) => usize_of(b, "then")?,
                None => 0,
            },
        },
    };
    let columns = j
        .get("columns")
        .and_then(J::as_array)
        .ok_or("missing \"columns\"")?
        .iter()
        .map(|c| {
            Ok(TextColumn {
                token: token_kind(str_of(c, "token")?)?,
                value: simple_type(str_of(c, "type")?)?,
                optional: bool_of(c, "optional")?,
                split: bool_of(c, "split")?,
                extras_before: usize_of(c, "extras_before")?,
                separators: kinds(c.get("separators"))?,
                words: c.get("words").map_or(Ok(1), |_| usize_of(c, "words"))?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(ParserSpec::Text {
        boundary,
        columns,
        extras_after: usize_of(j, "extras_after")?,
        trailing: kinds(j.get("trailing"))?,
    })
}

/// Token kinds; absent means none (profiles from before #131).
fn kinds(j: Option<&J>) -> Result<Vec<TokenKind>> {
    let Some(j) = j else { return Ok(Vec::new()) };
    j.as_array()
        .ok_or("separators must be a list")?
        .iter()
        .map(|k| token_kind(k.as_str().ok_or("separator must be a string")?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(schema: J) -> J {
        json!({"version": CONTRACT_VERSION, "schemas": [schema]})
    }

    fn field(name: &str, ty: &str) -> J {
        json!({"name": name, "type": ty, "optional": false, "extraction": 1.0, "type_confidence": 1.0})
    }

    #[test]
    fn reads_nested_fields_and_fixed_parser() {
        let mut obj = field("client", "object");
        obj["fields"] = json!([field("ip", "ipv4")]);
        let mut arr = field("tags", "array");
        arr["items"] = json!({"type": "string"});
        let schema = read(&doc(json!({
            "format": "jsonl", "confidence": 0.5, "message": "msg",
            "fields": [field("msg", "string"), obj, arr], "parser": null,
        })))
        .unwrap();
        assert_eq!(schema.format, Format::JsonLines);
        assert_eq!(schema.message, Some(0));
        assert_eq!(schema.parser, ParserSpec::Fixed);
        assert_eq!(schema.confidence.get(), 0.5);
        assert!(
            matches!(&schema.fields[1].data_type, DataType::Object(f) if f[0].data_type == DataType::Ipv4)
        );
        assert_eq!(
            schema.fields[2].data_type,
            DataType::Array(Box::new(DataType::String))
        );
    }

    #[test]
    fn rejects_what_it_cannot_parse_with() {
        let ok = json!({"format": "logfmt", "confidence": 1.0, "fields": [field("a", "int")]});
        assert!(read(&doc(ok.clone())).is_ok());
        let cases = [
            (json!({"schemas": [ok.clone()]}), "missing \"version\""),
            (
                json!({"version": 2, "schemas": [ok.clone()]}),
                "unsupported profile version 2",
            ),
            (json!({"version": 1, "schemas": []}), "found 0"),
            (
                doc(json!({"format": "evtx", "confidence": 1.0, "fields": []})),
                "unknown format",
            ),
            (
                doc(
                    json!({"format": "logfmt", "confidence": 1.0, "fields": [field("a", "int"), field("a", "int")]}),
                ),
                "duplicate field",
            ),
            (
                doc(json!({"format": "logfmt", "confidence": 1.0, "fields": [field("a", "nope")]})),
                "unknown type",
            ),
            (
                doc(
                    json!({"format": "logfmt", "confidence": 1.0, "message": "b", "fields": [field("a", "int")]}),
                ),
                "not a field",
            ),
            (
                doc(
                    json!({"format": "text", "confidence": 1.0, "fields": [], "parser": {"boundary": {"after": "comma", "k": 1}, "columns": [], "extras_after": 0}}),
                ),
                "unknown token kind",
            ),
        ];
        let text = |boundary, extras_after| {
            doc(json!({
                "format": "text", "confidence": 1.0, "fields": [],
                "parser": {"boundary": boundary, "columns": [], "extras_after": extras_after}
            }))
        };
        let limit = crate::text::MAX_HEADER_TOKENS;
        for invalid in [
            text(json!({"count": limit + 1}), 0),
            text(json!({"after": "colon", "k": limit, "then": 1}), 0),
            text(json!({"count": 1}), limit + 1),
        ] {
            assert!(read(&invalid).unwrap_err().contains("parser description"));
        }
        for (d, expected) in cases {
            let err = read(&d).unwrap_err();
            assert!(err.contains(expected), "{err} / {expected}");
        }
    }
}
