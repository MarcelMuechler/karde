use super::*;
use crate::model::{Event, FieldDef, FieldSource, Schema, Span};

#[test]
fn a_second_layout_of_equal_width_does_not_decide_column_types() {
    let record = |a: &str, b: &str| -> Record {
        [("field_1", a), ("field_2", b), ("message", "m")]
            .map(|(k, v)| (k.into(), Value::Str(v.into())))
            .into()
    };
    let mut records = vec![record("2026-11-24 20:01:01", "INFO"); 4];
    records.push(record("database", "20:01:03"));
    let schema = infer_schema(Format::Text, Confidence::CERTAIN, &records);
    let types: Vec<_> = schema.fields.iter().map(|f| &f.data_type).collect();
    assert_eq!(
        types,
        [&DataType::Timestamp, &DataType::Level, &DataType::String]
    );
    assert_eq!(schema.fields[1].type_confidence.get(), 0.8);
    let span = Span {
        offset: 0,
        len: 0,
        line: 1,
    };
    assert_eq!(
        to_event(&schema, 0, records.pop(), span).schema,
        Some(0),
        "the other layout stays structured"
    );
}

#[test]
fn cached_wide_field_positions_keep_reordered_values_and_last_duplicate() {
    let record: Record = (0..WIDE)
        .map(|i| (format!("f{i}"), Value::Int(i as i64)))
        .collect();
    let schema = infer_schema(
        Format::JsonLines,
        Confidence::CERTAIN,
        std::slice::from_ref(&record),
    );
    let index = FieldIndex::new();
    let span = Span {
        offset: 0,
        len: 0,
        line: 1,
    };
    let event = to_event_with_index(&schema, 0, Some(record.clone()), span, Some(&index));
    assert_eq!(event.values[0], Some(Value::Int(0)));
    let mut reordered: Record = record.into_iter().rev().collect();
    reordered.push(("f0".into(), Value::Int(-1)));
    let expected = to_event(&schema, 0, Some(reordered.clone()), span);
    let event = to_event_with_index(&schema, 0, Some(reordered), span, Some(&index));
    assert_eq!(event, expected);
    assert_eq!(event.values[0], Some(Value::Int(-1)));
    assert!(index.get().is_some());
}

#[test]
fn wide_corrections_keep_the_last_source_and_retain_entry_order() {
    let mut schema = infer_schema(
        Format::JsonLines,
        Confidence::CERTAIN,
        &[vec![("renamed".into(), Value::Int(0))]],
    );
    schema.fields[0].source = Some(FieldSource::Key("source".into()));
    let mut entries: Record = (0..WIDE)
        .map(|i| (format!("kept_{i}"), Value::Int(i as i64)))
        .collect();
    let mut with_duplicates = entries.clone();
    with_duplicates.insert(0, ("source".into(), Value::Int(1)));
    with_duplicates.push(("source".into(), Value::Int(2)));
    entries.push(("renamed".into(), Value::Int(2)));
    assert_eq!(correct(&schema, with_duplicates), entries);
}

#[test]
fn a_few_byte_arrays_do_not_hide_the_message() {
    let text: Record = vec![("MESSAGE".into(), Value::Str("a".into()))];
    let bytes: Record = vec![(
        "MESSAGE".into(),
        Value::Array(vec![Value::Int(27), Value::Int(91)]),
    )];
    let found = |records: &[Record]| {
        let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, records);
        message_by_name(&schema.fields, records)
    };
    let mut records = vec![text.clone(); 19];
    records.push(bytes.clone());
    assert_eq!(found(&records), Some(0));
    // Mostly bytes, or other types, are no message.
    assert_eq!(found(&[text.clone(), bytes]), None);
    records[19] = vec![("MESSAGE".into(), Value::Int(1))];
    assert_eq!(found(&records), None);
}

#[test]
fn message_by_name_is_conservative() {
    let schema = |records: &[Record]| infer_schema(Format::JsonLines, Confidence::CERTAIN, records);
    let msg = |r: &[Record]| message_by_name(&schema(r).fields, r);
    // A single text field named like a message, in every record.
    assert_eq!(
        msg(&[rec(&[("level", s("info")), ("Msg", s("started"))])]),
        Some(1)
    );
    // Missing in a record, not text, or ambiguous: none.
    assert_eq!(msg(&[rec(&[("msg", s("a"))]), rec(&[("x", s("b"))])]), None);
    assert_eq!(msg(&[rec(&[("msg", Value::Int(1))])]), None);
    assert_eq!(msg(&[rec(&[("msg", s("a")), ("log", s("b"))])]), None);
    assert_eq!(msg(&[rec(&[("text", s("a"))])]), None);
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

fn rec(entries: &[(&str, Value)]) -> Record {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn types(schema: &Schema) -> Vec<(&str, &DataType, bool, f32)> {
    schema
        .fields
        .iter()
        .map(|f| {
            (
                f.name.as_str(),
                &f.data_type,
                f.optional,
                f.type_confidence.get(),
            )
        })
        .collect()
}

const SPAN: Span = Span {
    offset: 0,
    len: 1,
    line: 1,
};

#[test]
fn fields_in_first_seen_order_with_optionality() {
    let records = [
        rec(&[("ts", s("2026-11-24T20:01:01Z")), ("n", Value::Int(1))]),
        rec(&[
            ("n", Value::Float(1.5)),
            ("extra", Value::Null),
            ("ts", s("20:01:02")),
        ]),
    ];
    let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, &records);
    assert_eq!(
        types(&schema),
        [
            ("ts", &DataType::Timestamp, false, 1.0),
            ("n", &DataType::Float, false, 1.0),
            ("extra", &DataType::Mixed, true, 0.0),
        ]
    );
    assert_eq!(schema.message, None);
}

/// Wide records (#150) go through the hash index; same result as narrow ones. Cubic code
/// would not finish here.
#[test]
fn wide_records() {
    let wide: Record = (0..20_000)
        .map(|i| (format!("k{i}"), Value::Int(i)))
        .chain([("k5".into(), Value::Int(-5))])
        .collect();
    let nested: Record = vec![("o".into(), Value::Object(wide[..20_000].to_vec()))];
    let records = [wide.clone(), wide.clone()];
    let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, &records);
    assert!(
        schema
            .fields
            .iter()
            .enumerate()
            .all(|(i, f)| f.name == format!("k{i}") && !f.optional)
    );
    assert_eq!(evidence(&schema, &records)[5].examples, ["-5"]);
    let event = to_event(&schema, 0, Some(wide), SPAN);
    assert_eq!(event.values[5], Some(Value::Int(-5)));
    let schema = infer_schema(
        Format::JsonLines,
        Confidence::CERTAIN,
        std::slice::from_ref(&nested),
    );
    assert!(to_event(&schema, 0, Some(nested), SPAN).schema.is_some());
}

#[test]
fn optional_fields_keep_their_place() {
    let records = [
        rec(&[("a", Value::Int(1)), ("c", Value::Int(1))]),
        rec(&[
            ("a", Value::Int(1)),
            ("b", Value::Int(1)),
            ("c", Value::Int(1)),
        ]),
        rec(&[("z", Value::Int(1)), ("a", Value::Int(1))]),
    ];
    let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, &records);
    let names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["z", "a", "b", "c"]);
}

#[test]
fn text_types_need_a_clear_majority() {
    let ips = |n: usize, other: &str| -> Vec<Record> {
        (0..n)
            .map(|i| rec(&[("ip", s(&format!("10.0.0.{i}")))]))
            .chain([rec(&[("ip", s(other))])])
            .collect()
    };
    // 9 of 10 → Ipv4 with confidence 0.9.
    let schema = infer_schema(Format::Logfmt, Confidence::CERTAIN, &ips(9, "-"));
    assert_eq!(types(&schema), [("ip", &DataType::Ipv4, false, 0.9)]);
    // 1 of 2 → String.
    let schema = infer_schema(Format::Logfmt, Confidence::CERTAIN, &ips(1, "-"));
    assert_eq!(types(&schema), [("ip", &DataType::String, false, 1.0)]);
}

#[test]
fn a_column_of_capitalized_levels_is_a_level() {
    let records: Vec<Record> = ["Info", "Warning", "Error", "Info"]
        .iter()
        .map(|l| rec(&[("l", s(l))]))
        .collect();
    let schema = infer_schema(Format::Logfmt, Confidence::CERTAIN, &records);
    assert_eq!(types(&schema), [("l", &DataType::Level, false, 1.0)]);
}

#[test]
fn nested_and_mixed() {
    let records = [
        rec(&[
            ("tags", Value::Array(vec![s("a"), Value::Null])),
            ("obj", Value::Object(vec![("x".into(), Value::Int(1))])),
            ("v", Value::Bool(true)),
        ]),
        rec(&[
            ("tags", Value::Array(vec![])),
            ("obj", Value::Object(vec![("y".into(), s("info"))])),
            ("v", s("yes")),
        ]),
    ];
    let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, &records);
    let obj = DataType::Object(vec![
        FieldDef {
            name: "x".into(),
            data_type: DataType::Int,
            optional: true,
            extraction: Confidence::CERTAIN,
            type_confidence: Confidence::CERTAIN,
            semantic: None,
            source: None,
        },
        FieldDef {
            name: "y".into(),
            data_type: DataType::Level,
            optional: true,
            extraction: Confidence::CERTAIN,
            type_confidence: Confidence::CERTAIN,
            semantic: None,
            source: None,
        },
    ]);
    assert_eq!(
        types(&schema),
        [
            (
                "tags",
                &DataType::Array(Box::new(DataType::String)),
                false,
                1.0
            ),
            ("obj", &obj, false, 1.0),
            ("v", &DataType::Mixed, false, 1.0),
        ]
    );
}

#[test]
fn event_time_and_level() {
    let records = [rec(&[
        ("created", s("2026-11-24T20:01:01Z")),
        ("lvl", s("WARN")),
        ("ts", s("2026-11-24T20:01:02Z")),
    ])];
    let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, &records);
    let semantic: Vec<_> = schema
        .fields
        .iter()
        .map(|f| {
            f.semantic
                .as_ref()
                .map(|s| (s.meaning.as_str(), s.confidence.get()))
        })
        .collect();
    assert_eq!(
        semantic,
        [Some(("timestamp", 0.5)), Some(("level", 1.0)), None]
    );
}

#[test]
fn correlation_ids_by_name() {
    let records = [rec(&[
        ("traceId", s("4bf92f3577b34da6a3ce929d0e0e4736")),
        ("X-Request-ID", s("a1")),
        (
            "ctx",
            Value::Object(vec![("session_id".into(), Value::Int(7))]),
        ),
        ("request", s("GET /")),
        ("span_id", Value::Bool(true)),
    ])];
    let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, &records);
    fn marked(f: &FieldDef) -> Option<&str> {
        f.semantic.as_ref().map(|s| s.meaning.as_str())
    }
    let top: Vec<_> = schema.fields.iter().map(marked).collect();
    let id = Some("correlation_id");
    assert_eq!(top, [id, id, None, None, None]);
    let DataType::Object(inner) = &schema.fields[2].data_type else {
        panic!()
    };
    assert_eq!(marked(&inner[0]), id);
}

#[test]
fn duplicate_keys_last_wins() {
    let records = [rec(&[("a", s("x")), ("a", Value::Int(1))])];
    let schema = infer_schema(Format::Logfmt, Confidence::CERTAIN, &records);
    assert_eq!(types(&schema), [("a", &DataType::Int, false, 1.0)]);
    let e = to_event(&schema, 0, Some(records[0].clone()), SPAN);
    assert_eq!(e.values, [Some(Value::Int(1))]);
}

#[test]
fn events_fit_or_become_raw() {
    let records = [
        rec(&[("a", Value::Int(1)), ("b", s("x"))]),
        rec(&[("a", Value::Int(2))]),
    ];
    let schema = infer_schema(Format::JsonLines, Confidence::CERTAIN, &records);

    let e = to_event(&schema, 3, Some(records[1].clone()), SPAN);
    assert_eq!(
        (e.schema, e.values),
        (Some(3), vec![Some(Value::Int(2)), None])
    );
    assert_eq!(
        schema.check(&to_event(&schema, 0, Some(records[0].clone()), SPAN).values),
        Ok(())
    );

    // A key not in the schema (#91).
    let unknown = rec(&[("new", Value::Null), ("a", Value::Int(3))]);
    let e = to_event(&schema, 0, Some(unknown.clone()), SPAN);
    assert_eq!(e.values, [Some(Value::Int(3)), None]);
    assert_eq!(e.extra, [("new".into(), Value::Null)]);
    let csv = infer_schema(Format::Csv, Confidence::CERTAIN, &records);
    assert_eq!(to_event(&csv, 0, Some(unknown), SPAN).schema, None);

    for record in [
        None,                                                    // line did not parse
        Some(rec(&[("unknown", Value::Int(1))])),                // no known key
        Some(rec(&[("unknown", Value::Int(1)), ("b", s("x"))])), // required field missing
        Some(rec(&[("b", s("x"))])),                             // required field missing
        Some(rec(&[("a", Value::Bool(true))])),                  // wrong type
    ] {
        let e = to_event(&schema, 0, record.clone(), SPAN);
        assert!(e.schema.is_none() && e.values.is_empty(), "{record:?}");
        assert_eq!(e.span, SPAN);
    }
}

fn detected(sample: &[&str]) -> Option<(Format, f32)> {
    detect(sample).map(|d| (d.parser.format(), d.confidence.get()))
}

#[test]
fn detects_json_and_logfmt_by_content() {
    let json = [r#"{"a":1}"#, "", r#"{"a":2,"b":"x"}"#, "  "];
    assert_eq!(detected(&json), Some((Format::JsonLines, 1.0)));
    let logfmt = [
        "level=info msg=started",
        "level=warn msg=\"disk full\" pct=97",
    ];
    assert_eq!(detected(&logfmt), Some((Format::Logfmt, 1.0)));
}

#[test]
fn minimum_score() {
    let mut sample = vec![r#"{"a":1}"#; 9];
    sample.push("garbage");
    assert_eq!(detected(&sample), Some((Format::JsonLines, 0.9)));
    sample.push("garbage");
    assert_eq!(detected(&sample), None);
}

#[test]
fn text_logs_fall_back_to_structure_discovery() {
    assert_eq!(detected(&[]), None);
    assert_eq!(detected(&["", " "]), None);
    // Embedded pairs are not logfmt; the header structure is discovered instead.
    let text = [
        "2026-11-24 20:01:01 INFO user=bob action=login",
        "2026-11-24 20:01:02 WARN retry=3 cause=timeout",
    ];
    assert_eq!(detected(&text), Some((Format::Text, 1.0)));
    assert_eq!(detected(&["just words", "nothing else here"]), None);
}

fn validated(sample: &[&str]) -> Schema {
    let d = detect(sample).unwrap();
    let records: Vec<Record> = sample.iter().filter_map(|l| d.parser.parse(l)).collect();
    let mut schema = infer_schema(d.parser.format(), d.confidence, &records);
    validate(sample, &mut schema);
    schema
}

#[test]
fn validation_on_held_out_lines() {
    // Blocks of one line: even lines derive, odd lines validate.
    let mut sample = vec![r#"{"n":1,"ip":"10.0.0.1"}"#; 10];
    let schema = validated(&sample);
    let v = schema.validation.unwrap();
    assert_eq!(
        (v.lines, v.fit.get(), schema.confidence.get()),
        (5, 1.0, 1.0)
    );

    // A key only in validation lines is unknown to the derived half: 3 of 5 fit.
    sample[1] = r#"{"n":1,"ip":"10.0.0.1","rare":true}"#;
    sample[3] = sample[1];
    // A value of another type in a validation line: the ip type fits 4 of 5.
    sample[5] = r#"{"n":1,"ip":"localhost"}"#;
    let schema = validated(&sample);
    assert_eq!(schema.validation.unwrap().fit.get(), 0.6);
    assert_eq!(schema.confidence.get(), 0.6);
    let ip = &schema.fields[1];
    assert_eq!((ip.name.as_str(), &ip.data_type), ("ip", &DataType::Ipv4));
    assert_eq!(ip.type_confidence.get(), 0.8);
    // Derived from all lines, the rare key is part of the schema.
    assert!(schema.fields.iter().any(|f| f.name == "rare" && f.optional));

    // One line cannot be split.
    assert_eq!(validated(&sample[..1]).validation, None);
}

#[test]
fn explained_detection_lists_all_formats() {
    let text = [
        "2026-11-24 20:01:01 INFO app: started x=1",
        "2026-11-24 20:01:02 WARN app: retry 1",
    ];
    let (d, scores) = detect_explained(&text);
    assert_eq!(d.map(|d| d.parser.format()), Some(Format::Text));
    assert_eq!(scores[0], (Format::Text, 1.0));
    assert!(
        scores
            .iter()
            .any(|(f, s)| *f == Format::JsonLines && *s == 0.0)
    );
    let records: Vec<Record> = text
        .iter()
        .filter_map(|l| logfmt::Logfmt.parse(l))
        .collect();
    assert!(records.is_empty());
    let records = [
        rec(&[("ip", s("10.0.0.1"))]),
        rec(&[("ip", s("x"))]),
        rec(&[]),
    ];
    let mut schema = infer_schema(Format::Logfmt, Confidence::CERTAIN, &records);
    schema.fields[0].data_type = DataType::Ipv4;
    let e = &evidence(&schema, &records)[0];
    assert_eq!((e.present, e.records), (2, 3));
    assert_eq!(
        (e.examples.as_slice(), e.counter_examples.as_slice()),
        (&["10.0.0.1".to_string()][..], &["x".to_string()][..])
    );
}

/// The whole path: detect, parse, infer the schema, build events that fit it.
#[test]
fn sample_to_events() {
    let lines = ["a=1 b=x", "a=2 b=y c=10.0.0.1", "not logfmt"];
    let parser = detect(&lines).map(|d| d.parser);
    assert!(parser.is_none(), "2 of 3 lines are below the minimum score");
    let parser = &logfmt::Logfmt;
    let records: Vec<Option<Record>> = lines.iter().map(|l| parser.parse(l)).collect();
    let parsed: Vec<Record> = records.iter().flatten().cloned().collect();
    let schema = infer_schema(parser.format(), Confidence::CERTAIN, &parsed);
    assert_eq!(
        types(&schema),
        [
            ("a", &DataType::Int, false, 1.0),
            ("b", &DataType::String, false, 1.0),
            ("c", &DataType::Ipv4, true, 1.0),
        ]
    );
    let events: Vec<Event> = records
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let span = Span {
                line: i as u64 + 1,
                ..SPAN
            };
            to_event(&schema, 0, r, span)
        })
        .collect();
    assert_eq!(
        events.iter().map(|e| e.schema).collect::<Vec<_>>(),
        [Some(0), Some(0), None]
    );
    assert_eq!(events[1].values[2], Some(s("10.0.0.1")));
}

#[test]
fn sparse_evidence_preserves_last_values_presence_and_distinct_examples() {
    let records = [
        rec(&[("ip", s("bad")), ("ip", s("10.0.0.1"))]),
        rec(&[("ip", s("10.0.0.1"))]),
        rec(&[("ip", Value::Null)]),
        rec(&[("other", s("ok"))]),
        rec(&[("ip", s("10.0.0.2"))]),
        rec(&[("ip", s("10.0.0.3"))]),
        rec(&[("ip", s("10.0.0.4"))]),
        rec(&[("ip", s("late"))]),
    ];
    let mut schema = infer_schema(Format::Logfmt, Confidence::CERTAIN, &records[..1]);
    schema.fields[0].data_type = DataType::Ipv4;
    let fields = evidence(&schema, &records);
    assert_eq!(fields.len(), 1);
    let ip = &fields[0];
    assert_eq!((ip.present, ip.records), (7, 8));
    assert_eq!(ip.examples, ["10.0.0.1", "10.0.0.2", "10.0.0.3"]);
    assert_eq!(ip.counter_examples, ["late"]);
}
