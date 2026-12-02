//! XML event logs (#137): one complete XML element per record, e.g. Windows events exported as
//! XML or Java `XMLLayout`; elements over several lines are joined by [`crate::records`] (#149).
//!
//! The root element's attributes and children become the record: attributes as `@name`,
//! children by element name (repeated ones as an array), text next to attributes or children
//! as `#text`. An element with only text is that text. Children that are all
//! `<X Name="n">v</X>` (Windows `EventData`) become an object `{n: v}`. Values are text; types
//! are inferred from them like for any format. Namespace prefixes stay part of the name.

use std::collections::{HashMap, HashSet};

use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::{NsReader, Reader, XmlVersion};

use super::{FormatParser, Record};
use crate::model::{Format, Value};

pub struct Xml;

impl FormatParser for Xml {
    fn format(&self) -> Format {
        Format::Xml
    }

    fn parse(&self, line: &str) -> Option<Record> {
        let line = line.trim();
        if !line.starts_with('<') || !line.ends_with('>') {
            return None;
        }
        match value(element(line)?) {
            Value::Object(entries) => Some(entries),
            text => Some(vec![("#text".into(), text)]),
        }
    }
}

pub(crate) const WINDOWS_EVENT_NAMESPACE: &str =
    "http://schemas.microsoft.com/win/2004/08/events/event";

/// A complete export wrapper can have an arbitrary root name. Its direct children
/// identify it, and each event must start and finish at the edges of physical lines.
pub(crate) fn windows_event_wrapper(text: &str) -> bool {
    let line_start = |offset| {
        text.get(..offset)
            .and_then(|prefix| prefix.rsplit('\n').next())
            .is_some_and(|line| line.trim().is_empty())
    };
    let line_end = |offset| {
        text.get(offset..)
            .and_then(|suffix| suffix.split('\n').next())
            .is_some_and(|line| line.trim().is_empty())
    };
    let mut reader = NsReader::from_str(text);
    let mut depth = 0usize;
    let mut has_event = false;
    loop {
        let start = reader.buffer_position() as usize;
        let Ok((namespace, event)) = reader.read_resolved_event() else {
            return false;
        };
        match &event {
            Event::Start(node) | Event::Empty(node) => {
                let empty = matches!(event, Event::Empty(_));
                if depth == 1 {
                    let is_event = node.local_name().as_ref() == "Event"
                        && matches!(namespace, ResolveResult::Bound(ns)
                            if ns.0 == WINDOWS_EVENT_NAMESPACE);
                    if !is_event
                        || !line_start(start)
                        || (empty && !line_end(reader.buffer_position() as usize))
                    {
                        return false;
                    }
                    has_event = true;
                }
                depth += usize::from(!empty);
            }
            Event::End(_) if depth == 1 => return has_event,
            Event::End(_) if depth > 1 => {
                if depth == 2 && !line_end(reader.buffer_position() as usize) {
                    return false;
                }
                depth -= 1;
            }
            Event::Text(content) if depth == 1 => {
                if !content
                    .as_ref()
                    .bytes()
                    .all(|byte| byte.is_ascii_whitespace())
                {
                    return false;
                }
            }
            Event::CData(_) | Event::GeneralRef(_) if depth == 1 => return false,
            Event::DocType(_) | Event::Eof => return false,
            _ => {}
        }
    }
}

/// Deepest accepted nesting (as in serde_json): the tree is walked recursively, so a crafted line
/// must not exhaust the stack. Deeper lines are not parsed.
const MAX_DEPTH: usize = 128;

#[derive(Default)]
struct Node {
    name: String,
    attributes: Vec<(String, String)>,
    children: Vec<Node>,
    text: String,
}

/// The single root element of `line`; `None` if the line is not exactly one well-formed element
/// (an XML declaration or comments before it are allowed).
fn element(line: &str) -> Option<Node> {
    let mut reader = Reader::from_str(line);
    let mut stack: Vec<Node> = Vec::new();
    let mut root = None;
    let text = |t: &str, stack: &mut Vec<Node>| match stack.last_mut() {
        Some(node) => {
            node.text.push_str(t);
            Some(())
        }
        // Text outside the root: only whitespace.
        None => t.trim().is_empty().then_some(()),
    };
    loop {
        match reader.read_event().ok()? {
            Event::Start(_) | Event::Empty(_) if root.is_some() => return None,
            Event::Start(_) if stack.len() >= MAX_DEPTH => return None,
            Event::Start(e) => stack.push(open(&e)?),
            Event::Empty(e) => {
                let node = open(&e)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => root = Some(node),
                }
            }
            Event::End(_) => {
                let node = stack.pop()?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => root = Some(node),
                }
            }
            Event::Text(t) => text(&t.xml_content(XmlVersion::Implicit1_0), &mut stack)?,
            Event::CData(t) => text(&t.xml_content(XmlVersion::Implicit1_0), &mut stack)?,
            Event::GeneralRef(r) => {
                let resolved = match r.resolve_char_ref().ok()? {
                    Some(c) => c.to_string(),
                    None => quick_xml::escape::resolve_predefined_entity(&r)?.to_string(),
                };
                text(&resolved, &mut stack)?
            }
            Event::Decl(_) | Event::Comment(_) | Event::PI(_) if stack.is_empty() => {}
            Event::Comment(_) | Event::PI(_) => {}
            Event::Eof => return root.filter(|_| stack.is_empty()),
            Event::Decl(_) | Event::DocType(_) => return None,
        }
    }
}

fn open(e: &quick_xml::events::BytesStart) -> Option<Node> {
    let mut node = Node {
        name: e.name().as_ref().to_string(),
        ..Node::default()
    };
    for a in e.attributes() {
        let a = a.ok()?;
        let key = a.key.as_ref().to_string();
        let value = a
            .normalized_value(XmlVersion::Implicit1_0)
            .ok()?
            .into_owned();
        node.attributes.push((key, value));
    }
    Some(node)
}

fn value(node: Node) -> Value {
    if node.attributes.is_empty() && node.children.is_empty() {
        return Value::Str(node.text);
    }
    if let Some(named) = named_values(&node) {
        return named;
    }
    let mut entries: Vec<(String, Value)> = node
        .attributes
        .into_iter()
        .map(|(k, v)| (format!("@{k}"), Value::Str(v)))
        .collect();
    let mut index: HashMap<String, usize> = HashMap::new();
    for child in node.children {
        let name = child.name.clone();
        let v = value(child);
        match index.get(&name) {
            Some(&i) => match &mut entries[i].1 {
                Value::Array(items) => items.push(v),
                first => *first = Value::Array(vec![std::mem::replace(first, Value::Null), v]),
            },
            None => {
                index.insert(name.clone(), entries.len());
                entries.push((name, v));
            }
        }
    }
    if !node.text.trim().is_empty() {
        entries.push(("#text".into(), Value::Str(node.text)));
    }
    Value::Object(entries)
}

/// `<EventData><Data Name="a">1</Data><Data Name="b">2</Data></EventData>` → `{a: 1, b: 2}`:
/// children of one name, each with only a distinct `Name` attribute and text.
fn named_values(node: &Node) -> Option<Value> {
    let first = node.children.first()?;
    let mut entries: Vec<(String, Value)> = Vec::new();
    let mut names: HashSet<&str> = HashSet::new();
    for child in &node.children {
        let [(key, name)] = child.attributes.as_slice() else {
            return None;
        };
        let distinct = names.insert(name);
        let ok = child.name == first.name
            && key.eq_ignore_ascii_case("name")
            && child.children.is_empty()
            && distinct;
        if !ok {
            return None;
        }
        entries.push((name.clone(), Value::Str(child.text.clone())));
    }
    (node.attributes.is_empty() && node.text.trim().is_empty()).then_some(Value::Object(entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Value {
        Value::Str(v.into())
    }

    #[test]
    fn windows_event() {
        let line = r#"<Event xmlns="http://schemas.microsoft.com/win/2004/08/events/event"><System><Provider Name="Microsoft-Windows-Security-Auditing"/><EventID>4624</EventID><TimeCreated SystemTime="2026-11-24T10:00:00.123Z"/></System><EventData><Data Name="TargetUserName">bob</Data><Data Name="IpAddress">10.0.0.7</Data></EventData></Event>"#;
        let r = Xml.parse(line).unwrap();
        assert_eq!(
            r,
            [
                (
                    "@xmlns".into(),
                    s("http://schemas.microsoft.com/win/2004/08/events/event")
                ),
                (
                    "System".into(),
                    Value::Object(vec![
                        (
                            "Provider".into(),
                            Value::Object(vec![(
                                "@Name".into(),
                                s("Microsoft-Windows-Security-Auditing")
                            )])
                        ),
                        ("EventID".into(), s("4624")),
                        (
                            "TimeCreated".into(),
                            Value::Object(vec![(
                                "@SystemTime".into(),
                                s("2026-11-24T10:00:00.123Z")
                            )])
                        ),
                    ])
                ),
                (
                    "EventData".into(),
                    Value::Object(vec![
                        ("TargetUserName".into(), s("bob")),
                        ("IpAddress".into(), s("10.0.0.7")),
                    ])
                ),
            ]
        );
    }

    #[test]
    fn log4j_layout_with_cdata_entities_and_repeats() {
        let line = r#"<log4j:event logger="app.Db" level="WARN"><log4j:message><![CDATA[slow <query>]]> &amp; &#33;</log4j:message><tag>a</tag><tag>b</tag></log4j:event>"#;
        let r = Xml.parse(line).unwrap();
        assert_eq!(
            r,
            [
                ("@logger".into(), s("app.Db")),
                ("@level".into(), s("WARN")),
                ("log4j:message".into(), s("slow <query> & !")),
                ("tag".into(), Value::Array(vec![s("a"), s("b")])),
            ]
        );
    }

    #[test]
    fn only_one_well_formed_element_per_line() {
        for line in [
            "",
            "<134>Nov 24 10:00:00 host app: msg",
            "<a>",
            "<a></b>",
            "<a/><b/>",
            "<a>x</a> trailing",
            "<a>&unknown;</a>",
            "text <a/>",
            r#"{"a":1}"#,
        ] {
            assert_eq!(Xml.parse(line), None, "{line}");
        }
        assert_eq!(
            Xml.parse("<?xml version=\"1.0\"?><a/>"),
            Some(vec![("#text".into(), s(""))])
        );
    }

    #[test]
    fn nesting_is_bounded() {
        let nested = |n| format!("{}x{}", "<a>".repeat(n), "</a>".repeat(n));
        assert!(Xml.parse(&nested(MAX_DEPTH)).is_some());
        assert_eq!(Xml.parse(&nested(MAX_DEPTH + 1)), None);
        assert_eq!(Xml.parse(&nested(100_000)), None);
    }
}
