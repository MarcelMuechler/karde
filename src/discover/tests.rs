
use super::*;
use crate::model::{DataType, Format};

fn run(data: &'static [u8]) -> (Structure, Vec<Event>) {
    let (structure, events) = discover(Input::from_reader("t", data).unwrap()).unwrap();
    let events = events.map(|r| r.unwrap().1).collect();
    (structure, events)
}

#[test]
fn logfmt_end_to_end_with_raw_fallback() {
    let (st, events) = run(b"a=1 b=x\na=2 b=y\n\xff\xfe\nfree text\na=3 b=z\n");
    // 3 of 5 lines parse: below the minimum score for the file, but enough for a group of
    // logfmt lines (#62); the others stay raw.
    assert_eq!(st.schemas.len(), 1);
    let raw: Vec<bool> = events.iter().map(|e| e.schema.is_none()).collect();
    assert_eq!(raw, [false, false, true, true, false]);
    let (st, _) = run(b"a=1 b=x\na=2 b=y\nfree text\nmore text\n");
    assert!(st.schemas.is_empty(), "2 lines are too few for a group");

    let (st, events) = run(b"a=1 b=x\na=2 b=y\na=3 b=z\na=4 b=z\na=5 b=z\na=6 b=z\na=7 b=z\na=8 b=z\na=9 b=z\nfree text\n");
    assert_eq!(st.schemas[0].format, Format::Logfmt);
    assert_eq!(st.schemas[0].fields[0].data_type, DataType::Int);
    // Detection 9/10; held-out half (lines 2, 4, …, 10) fits 4/5.
    assert_eq!(st.schemas[0].confidence.get(), 0.8);
    assert_eq!(events.len(), 10);
    assert!(events[..9].iter().all(|e| e.schema == Some(0)));
    assert_eq!(events[9].schema, None);
    for e in &events {
        assert_eq!(st.check(e), Ok(()));
    }
}

#[test]
fn declared_csv_layouts_do_not_relabel_changed_columns() {
    let data = b"#Fields: source destination\nalpha beta\ngamma delta\n#Fields: destination source\n7 3\n8 4\n#Fields: source   destination\neta theta\n";
    let (structure, events) = run(data);
    assert_eq!(structure.schemas[0].format, Format::Csv);
    assert!(
        structure.schemas[0]
            .fields
            .iter()
            .all(|field| field.data_type == DataType::String)
    );
    assert_eq!(
        lines_of(&events),
        [
            (1, false),
            (2, true),
            (3, true),
            (4, false),
            (5, false),
            (6, false),
            (7, false),
            (8, true),
        ]
    );
    let input = Input::from_reader("t", &data[..]).unwrap();
    let (_, replay) = with_schemas(input, structure.schemas).unwrap();
    assert_eq!(
        replay.map(|item| item.unwrap().1).collect::<Vec<_>>(),
        events
    );
}

#[test]
fn w3c_discovers_a_primary_layout_with_indented_rows() {
    let data = b"#Fields: source destination\n  alpha beta\n  gamma delta\n";
    let (structure, events) = run(data);
    assert_eq!(structure.schemas.len(), 1);
    assert_eq!(structure.schemas[0].format, Format::Csv);
    assert_eq!(
        events.iter().map(|event| event.schema).collect::<Vec<_>>(),
        [None, Some(0), Some(0)]
    );
}

#[test]
fn rows_after_an_unreadable_declaration_do_not_shape_the_schema() {
    let mut data = b"\xef\xbb\xbf#Fields: source status\nalpha 200\nbeta 201\n\
            #Fields: status source \xff\n"
        .to_vec();
    data.extend_from_slice(&b"500 overloaded\n".repeat(30));
    data.extend_from_slice(b"#Fields: source status\ngamma 202\n");
    let input = Input::from_reader("t", io::Cursor::new(data)).unwrap();
    let (structure, events) = discover(input).unwrap();
    let events: Vec<_> = events.map(|event| event.unwrap().1).collect();
    let fields = &structure.schemas[0].fields;
    assert_eq!(fields[0].data_type, DataType::String);
    assert_eq!(fields[1].data_type, DataType::Int);
    assert!(events[3..35].iter().all(|event| event.schema.is_none()));
    assert_eq!(
        events[35].values,
        [
            Some(Value::Str("gamma".into())),
            Some(Value::Str("202".into()))
        ]
    );
}

#[test]
fn w3c_discovers_additional_layouts_in_declaration_order() {
    let data = b"#Fields: source destination\nalpha beta\n\
            #Fields: destination source\nleft right\n  left right\nleft right\n\
            left right\nleft right\nleft right\nleft right\nleft right\nleft right\n  broken\n\
            #Fields: unseen source\nignored row\n\
            #Fields: destination   source\nother value\n\
            #Fields: source destination\nnext row\n";
    let (structure, events) = run(data);
    assert_eq!(structure.schemas.len(), 2);
    assert_eq!(
        events.iter().map(|event| event.schema).collect::<Vec<_>>(),
        [
            None,
            Some(0),
            None,
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            None,
            None,
            None,
            None,
            Some(1),
            None,
            Some(0)
        ]
    );
    assert_eq!(structure.schemas[1].fields[0].name, "destination");
    assert_eq!(structure.schemas[1].fields[1].name, "source");
    assert_eq!(
        events[4].values,
        [
            Some(Value::Str("left".into())),
            Some(Value::Str("right".into()))
        ]
    );
    let (_, replay) = with_schemas(
        Input::from_reader("t", &data[..]).unwrap(),
        structure.schemas,
    )
    .unwrap();
    assert_eq!(
        replay.map(|item| item.unwrap().1).collect::<Vec<_>>(),
        events
    );
}

#[test]
fn a_secondary_w3c_layout_requires_its_declaration() {
    let data = b"metadata words here\n#Fields: source destination\n\
            alpha beta\nalpha beta\nalpha beta\nalpha beta\nalpha beta\n\
            alpha beta\nalpha beta\nalpha beta\nalpha beta\n\
            #Fields: destination source status\nleft right 200\nleft right 201\nleft right 202\n";
    let (structure, events) = run(data);
    assert_eq!(structure.schemas.len(), 2);
    assert_eq!(events[0].schema, None);
    assert!(events[12..].iter().all(|event| event.schema == Some(1)));
    let (_, replay) = with_schemas(
        Input::from_reader("t", &data[..]).unwrap(),
        structure.schemas,
    )
    .unwrap();
    assert_eq!(
        replay.map(|item| item.unwrap().1).collect::<Vec<_>>(),
        events
    );
}

#[test]
fn unreadable_csv_declarations_clear_the_previous_layout() {
    let header = "#Fields: source destination\n";
    let good = "alpha beta\n";
    let (structure, _) = run(b"#Fields: source destination\nalpha beta\ngamma delta\n");
    let oversized = format!("#Fields: {}\n", "x".repeat(DEFAULT_MAX_LINE_LEN));
    let broken = "#Fields: destination source \u{fffd}\n";
    let data = format!(
        "\u{feff}{broken}delta gamma\n{header}{good}{oversized}delta gamma\n{header}{good}"
    );
    let invalid = |unit| if unit == 0xfffd { 0xd800 } else { unit };
    for data in [
        data.replace('\u{fffd}', "\0")
            .bytes()
            .map(|b| if b == 0 { 0xff } else { b })
            .collect::<Vec<_>>(),
        data.encode_utf16()
            .map(invalid)
            .flat_map(u16::to_le_bytes)
            .collect(),
        data.encode_utf16()
            .map(invalid)
            .flat_map(u16::to_be_bytes)
            .collect(),
    ] {
        let input = Input::from_reader("t", io::Cursor::new(data)).unwrap();
        let (_, events) = with_schemas(input, structure.schemas.clone()).unwrap();
        assert_eq!(
            events
                .map(|item| item.unwrap().1.schema)
                .collect::<Vec<_>>(),
            [None, None, None, Some(0), None, None, None, Some(0)]
        );
    }
}

#[test]
fn a_profile_can_supply_two_declared_csv_layouts() {
    let left = b"#fields\tsource\tdestination\nalpha\tbeta\ngamma\tdelta\n";
    let right = b"#fields\tdestination\tsource\ntheta\tepsilon\nomega\tsigma\n";
    let mut schemas = run(left).0.schemas;
    schemas.extend(run(right).0.schemas);
    assert_eq!(schemas.len(), 2);
    let data = [left.as_slice(), right.as_slice(), left.as_slice()].concat();
    let input = Input::from_reader("t", io::Cursor::new(data)).unwrap();
    let (_, events) = with_schemas(input, schemas).unwrap();
    let ids: Vec<_> = events.map(|item| item.unwrap().1.schema).collect();
    assert_eq!(
        ids,
        [
            None,
            Some(0),
            Some(0),
            None,
            Some(1),
            Some(1),
            None,
            Some(0),
            Some(0)
        ]
    );
}

#[test]
fn a_secondary_declared_csv_layout_accepts_indented_rows() {
    let left = b"#Fields: source destination\nalpha beta\n";
    let right = b"#Fields: destination source\ngamma delta\n  epsilon zeta\n";
    let mut schemas = run(left).0.schemas;
    schemas.extend(run(right).0.schemas);
    assert_eq!(schemas.len(), 2);
    let data = [left.as_slice(), right.as_slice()].concat();
    let (_, events) = with_schemas(
        Input::from_reader("t", io::Cursor::new(data)).unwrap(),
        schemas,
    )
    .unwrap();
    assert_eq!(
        events
            .map(|item| item.unwrap().1.schema)
            .collect::<Vec<_>>(),
        [None, Some(0), None, Some(1), Some(1)]
    );
}

#[test]
fn mysql_timing_lines_can_delimit_records_without_user_headers() {
    let sample = concat!(
        "# Query_time: 0.1  Lock_time: 0  Rows_sent: 1  Rows_examined: 12\n",
        "# QC_Hit: No  Full_scan: Yes\n",
        "SELECT id\nFROM items;\n",
        "# Query_time: 0.2  Lock_time: 0  Rows_sent: 2  Rows_examined: 12\n",
        "# QC_Hit: No  Full_scan: Yes\n",
        "SELECT state FROM items;\n",
    );
    let (structure, events) = run(sample.as_bytes());
    assert_eq!(structure.schemas[0].format, Format::MysqlSlow);
    assert!(
        structure.schemas[0]
            .fields
            .iter()
            .all(|field| field.name != "user_host")
    );
    assert_eq!(lines_of(&events), [(1, true), (5, true)]);
    let input = Input::from_reader("t", sample.as_bytes()).unwrap();
    let (_, replayed) = with_schemas(input, structure.schemas).unwrap();
    let replayed: Vec<_> = replayed.map(|item| item.unwrap().1).collect();
    assert_eq!(replayed, events);
}

#[test]
fn mysql_query_with_commas_is_a_single_event() {
    let data = concat!(
        "# Time: 081127  8:51:20\n",
        "# User: reader[reader] @ localhost []\n",
        "# Query_time: 2  Lock_time: 0  Rows_sent: 1  Rows_examined: 5\n",
        "INSERT INTO items VALUES (1, 2, 3),(4, 5, 6);\n",
    );
    let (structure, events) = run(data.as_bytes());
    assert_eq!(structure.schemas[0].format, Format::MysqlSlow);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].schema, Some(0));
    assert_eq!(events[0].span.len, data.trim_end().len() as u64);
}

#[test]
fn mysql_slow_profile_recovers_after_an_oversized_record() {
    let header = concat!(
        "# Time: 2026-03-04T11:28:10.008011Z\n",
        "# User@Host: reader[reader] @ localhost [127.0.0.1]  Id:     4\n",
        "# Query_time: 0.100000  Lock_time: 0.000003 Rows_sent: 1  Rows_examined: 26\n",
        "SET timestamp=1772623690;\n",
    );
    let seed = std::io::Cursor::new(format!("{header}SELECT 0;\n"));
    let (structure, _) = discover(Input::from_reader("t", seed).unwrap()).unwrap();
    assert_eq!(structure.schemas[0].format, Format::MysqlSlow);
    let data = format!(
        "{header}{}SELECT 1;\n{header}SELECT 2;\n",
        "\n".repeat(MAX_RECORD_LINES)
    );
    let input = Input::from_reader("t", std::io::Cursor::new(data.into_bytes())).unwrap();
    let (_, events) = with_schemas(input, structure.schemas).unwrap();
    let schemas: Vec<_> = events.map(|item| item.unwrap().1.schema).collect();
    let (last, first) = schemas.split_last().unwrap();
    assert_eq!(first.len(), MAX_RECORD_LINES + 5);
    assert!(first.iter().all(Option::is_none));
    assert_eq!(*last, Some(0));
}

#[test]
fn supplied_schema_with_unknown_message_index_is_rejected() {
    let (mut structure, _) = run(b"a=1 b=x\na=2 b=y\n");
    let schema = &mut structure.schemas[0];
    schema.message = Some(schema.fields.len());
    let input = Input::from_reader("t", &b"a=1 b=x\n"[..]).unwrap();
    let err = with_schemas(input, structure.schemas).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("message index"));
}

#[test]
fn line_oriented_profile_does_not_read_ahead() {
    use std::cell::Cell;
    use std::io::{Cursor, Read};
    use std::rc::Rc;

    struct End(Rc<Cell<bool>>);

    impl Read for End {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.set(true);
            Ok(0)
        }
    }

    let (structure, _) = run(b"a=1 b=x\na=2 b=y\n");
    assert_eq!(structure.schemas[0].format, Format::Logfmt);
    // Initial bytes satisfy input sniffing. Further reads are only needed after 512 lines.
    let eof = Rc::new(Cell::new(false));
    let reader = Cursor::new(b"a=1 b=x\n".repeat(512)).chain(End(eof.clone()));
    let input = Input::from_reader("t", reader).unwrap();
    let (_, events) = with_schemas(input, structure.schemas).unwrap();
    assert!(!eof.get());
    assert_eq!(events.map(Result::unwrap).count(), 512);
    assert!(eof.get());
}

#[test]
fn xml_end_tag_can_finish_on_the_next_line() {
    let first = "<event>\n  <value>1</value>\n</event\n>\n";
    let data = concat!(
        "<event>\n  <value>1</value>\n</event\n>\n",
        "<event>\n  <value>2</value>\n</event\n>\n",
    );
    let (structure, events) = run(data.as_bytes());
    assert_eq!(structure.schemas[0].format, Format::Xml);
    assert_eq!(lines_of(&events), [(1, true), (5, true)]);
    assert_eq!(events[0].span.len, first.trim_end().len() as u64);
    assert_eq!(events[1].span.offset, first.len() as u64);
}

#[test]
fn replay_uses_the_initial_grouping_after_the_first_pass_finishes() {
    let samples: &[&[u8]] = &[
            b"[\n{\n  \"a\":1\n},\n{\"a\":2}\n",
            b"<Event>\n  <id>1</id>\n</Event>\n<Event>\n  <id>2</id>\n</Event>\n",
            b"# User@Host: test[test] @ localhost []\n# Query_time: 2  Lock_time: 0  Rows_sent: 1  Rows_examined: 5\nSELECT 1;\n",
            b"a=1 b=x\n  continuation\na=2 b=y\n",
        ];
    for &data in samples {
        let input = || Input::from_reader("t", data).unwrap();
        let (structure, mut first) = discover(input()).unwrap();
        let expected: Vec<_> = first.by_ref().map(Result::unwrap).collect();
        let (replayed, second) = first.replay(input()).unwrap();
        assert_eq!(replayed.schemas, structure.schemas);
        assert_eq!(second.map(Result::unwrap).collect::<Vec<_>>(), expected);
    }
}

#[test]
fn small_windows_xml_exports_keep_one_event_per_child() {
    let data = b"<?xml version=\"1.0\"?>\n<Collected xmlns=\"http://schemas.microsoft.com/win/2004/08/events/event\">\n  <Event>\n    <System><EventID>1</EventID></System>\n  </Event>\n  <Event>\n    <System><EventID>2</EventID></System>\n  </Event>\n</Collected>\n";
    let input = || Input::from_reader("t", &data[..]).unwrap();
    let (structure, events) = discover(input()).unwrap();
    assert_eq!(structure.schemas[0].format, Format::Xml);
    let (_, profile_events) = with_schemas(input(), structure.schemas).unwrap();
    let collect = |events: Events| events.map(|item| item.unwrap().1).collect::<Vec<_>>();
    let events = collect(events);
    assert_eq!(events, collect(profile_events));
    assert_eq!(
        lines_of(&events),
        [(1, false), (2, false), (3, true), (6, true), (9, false)]
    );
}

#[test]
fn xml_markup_inside_a_comment_or_instruction_stays_raw() {
    let data = concat!(
        "<event>\n  <value>1</value>\n</event>\n",
        "<!-- sample\n<event><fake>9</fake></event>\n-->\n",
        "<?sample x > y\n<event><instruction>2</instruction></event>\n?>\n",
        "<event>\n  <value>2</value>\n</event>\n",
    );
    let (structure, events) = run(data.as_bytes());
    let schema = &structure.schemas[0];
    assert_eq!(schema.format, Format::Xml);
    assert_eq!(schema.fields.len(), 1);
    assert_eq!(schema.fields[0].name, "value");
    assert_eq!(
        lines_of(&events),
        [
            (1, true),
            (4, false),
            (5, false),
            (6, false),
            (7, false),
            (8, false),
            (9, false),
            (10, true)
        ]
    );
}

#[test]
fn multiline_json_can_start_with_a_field_after_the_opening_brace() {
    let data = b"{\"msg\":\"open } brace\",\n  \"a\":1\n}\n{\"msg\":\"next\",\n  \"a\":2\n}\n";
    let input = || Input::from_reader("t", &data[..]).unwrap();
    let (structure, events) = discover(input()).unwrap();
    assert_eq!(structure.schemas[0].format, Format::JsonLines);
    let (_, profile_events) = with_schemas(input(), structure.schemas).unwrap();
    let collect = |events: Events| events.map(|item| item.unwrap().1).collect::<Vec<_>>();
    let events = collect(events);
    assert_eq!(events, collect(profile_events));
    assert_eq!(lines_of(&events), [(1, true), (4, true)]);
    assert_eq!(events[0].values[1], Some(Value::Int(1)));
}

#[test]
fn json_array_lookahead_includes_a_full_size_first_record() {
    let padding = "\n".repeat(MAX_RECORD_LINES - 3);
    let data = format!("\n[\n{{\n  \"first\": 1\n{padding}}},\n{{\"last\": 2}}\n]\n");
    let input = || Input::from_reader("t", std::io::Cursor::new(data.clone())).unwrap();

    let (structure, events) = discover(input()).unwrap();
    assert_eq!(structure.schemas[0].format, Format::JsonLines);
    let names: Vec<_> = structure.schemas[0]
        .fields
        .iter()
        .map(|field| field.name.as_str())
        .collect();
    assert_eq!(names, ["first", "last"]);
    let (_, profile_events) = with_schemas(input(), structure.schemas).unwrap();
    for parsed in [events, profile_events] {
        let schemas: Vec<_> = parsed.map(|item| item.unwrap().1.schema).collect();
        assert_eq!(schemas, [None, None, Some(0), Some(0), None]);
    }
}

#[test]
fn grouped_lookahead_replays_the_line_that_crosses_the_byte_limit() {
    let row = format!("{}\n", " ".repeat(MAX_RECORD_BYTES));
    let data = format!("[\n{}{{\"after\": 1}}\n]\n", row.repeat(5));
    let mut lines = Lines::new(data.as_bytes(), DEFAULT_MAX_LINE_LEN).map(Result::unwrap);
    let (head, grouper) = peek_group(lines.by_ref(), |line| Some(line), false);
    assert!(grouper.is_none());
    assert_eq!(head.len(), 5);
    assert_eq!(head.last().unwrap().bytes.len(), MAX_RECORD_BYTES);
    assert_eq!(lines.next().unwrap().span.line, 6);
}

#[test]
fn continuation_lines_respect_the_full_byte_budget() {
    let (structure, _) = run(b"a=1 b=x\na=2 b=y\n");
    let first = "  detail";
    for extra in [0, 1] {
        let last = format!(
            "  {}",
            "x".repeat(MAX_RECORD_BYTES - first.len() - 2 + extra)
        );
        let data = format!("a=1 b=x\n{first}\n{last}\na=2 b=y\n");
        let input = Input::from_reader("t", std::io::Cursor::new(data.into_bytes())).unwrap();
        let (_, events) = with_schemas(input, structure.schemas.clone()).unwrap();
        let events: Vec<_> = events.map(Result::unwrap).collect();
        assert_eq!(events[0].0.len(), 3 - extra);
        assert_eq!(events[0].1.schema, Some(0));
        assert_eq!(events.len(), 2 + extra);
        if extra == 1 {
            assert_eq!(events[1].1.schema, None);
            assert_eq!(events[1].1.span.line, 3);
            assert_eq!(events[1].0[0].text(), Some(last.as_str()));
        }
        assert_eq!(events.last().unwrap().1.schema, Some(0));
    }
}

#[test]
fn closing_line_counts_toward_multiline_record_limits() {
    let start = "{\n  \"record_only\": 1\n";
    let closing_padding = MAX_RECORD_BYTES - (start.len() - 2) - 2;
    // The extra line or byte still fits in the pending record. Only the closing line
    // puts it over the limit.
    for (padding, closing, oversized) in [
        ("\n".repeat(MAX_RECORD_LINES - 3), "},".to_string(), false),
        ("\n".repeat(MAX_RECORD_LINES - 2), "},".to_string(), true),
        (
            String::new(),
            format!("{}}},", " ".repeat(closing_padding)),
            false,
        ),
        (
            String::new(),
            format!("{}}},", " ".repeat(closing_padding + 1)),
            true,
        ),
    ] {
        let data = format!("[\n{{\"a\": 0}},\n{start}{padding}{closing}\n{{\"a\": 2}}\n]\n");
        let input = Input::from_reader("t", std::io::Cursor::new(data.into_bytes())).unwrap();
        let (structure, events) = discover(input).unwrap();
        let schema = &structure.schemas[0];
        assert_eq!(schema.format, Format::JsonLines);
        assert_eq!(
            schema
                .fields
                .iter()
                .any(|field| field.name == "record_only"),
            !oversized
        );
        let events: Vec<_> = events.map(Result::unwrap).collect();
        let (record, rest) = events[2..].split_at(events.len() - 4);
        assert_eq!(events[1].1.schema, Some(0));
        assert_eq!(rest[0].1.schema, Some(0));
        if oversized {
            assert!(
                record
                    .iter()
                    .all(|(lines, e)| lines.len() == 1 && e.schema.is_none())
            );
            let replayed = record
                .iter()
                .map(|(lines, _)| lines[0].text().unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(replayed, format!("{start}{padding}{closing}"));
        } else {
            assert_eq!(record.len(), 1);
            assert_eq!(record[0].1.schema, Some(0));
        }
    }
}

#[test]
fn oversized_utf16_xml_record_does_not_shape_the_schema() {
    let start = "<event><oversized>value</oversized>";
    let end = "</event>";
    // The decoded text fits in a UTF-8 budget. The source bytes exceed it on the padding
    // line, leaving a nested element that must stay part of the rejected record.
    let padding = " ".repeat(MAX_RECORD_BYTES / 2 - start.len() + 1);
    let data = format!(
        "<event>\n<first>1</first>\n</event>\n{start}\n{padding}\n<nested>also rejected</nested>\n{end}\n<event><last>2</last></event>\n"
    );
    let bytes: Vec<_> = std::iter::once(0xfeff)
        .chain(data.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let input = Input::from_reader("t", std::io::Cursor::new(bytes)).unwrap();
    let (structure, events) = discover(input).unwrap();
    let schema = &structure.schemas[0];
    assert_eq!(schema.format, Format::Xml);
    let names: Vec<_> = schema
        .fields
        .iter()
        .map(|field| field.name.as_str())
        .collect();
    assert_eq!(names, ["first", "last"]);
    let events: Vec<_> = events.map(|event| event.unwrap().1.schema).collect();
    assert_eq!(events, [Some(0), None, None, None, None, Some(0)]);
}

/// Text log with `n` header lines, `extra` inserted after the first one.
fn text_log(extra: &str) -> Vec<u8> {
    let mut out = String::from("2026-11-24 10:00:00 ERROR app: failed\n");
    out += extra;
    for i in 1..10 {
        out += &format!("2026-11-24 10:00:0{i} INFO app: tick {i}\n");
    }
    out.into_bytes()
}

fn lines_of(events: &[Event]) -> Vec<(u64, bool)> {
    events
        .iter()
        .map(|e| (e.span.line, e.schema.is_some()))
        .collect()
}

#[test]
fn indentation_only_lines_join_with_indented_ones() {
    // journald (#159): blank lines of a multiline message keep the indentation.
    let extra = "      \n      Stack trace of thread 1:\n      #0  0x00007f f (libc.so.6)\n";
    let (_, events) = run(text_log(extra).leak());
    assert_eq!(events.len(), 10);
    assert!(events.iter().all(|e| e.schema.is_some()));
    assert_eq!(events[1].span.line, 5);
    // A dumped object (#169): its closing brackets are not indented.
    let extra = "  \"a\": {\n    \"b\": 1\n  }\n} event {\n  \"c\": 2\n}\n";
    let (_, events) = run(text_log(extra).leak());
    assert_eq!(events.len(), 10);
    assert_eq!(events[1].span.line, 8);
}

#[test]
fn stack_trace_joins_previous_event() {
    let extra = "java.lang.IllegalStateException: boom\n\tat a.B.c(B.java:1)\nCaused by: x.YError\n\t... 3 more\n";
    let data = text_log(extra);
    let (_, events) = run(data.clone().leak());
    assert_eq!(events.len(), 10);
    let first = events[0].span;
    assert_eq!((first.line, first.offset), (1, 0));
    assert!(data[..first.len as usize].ends_with(b"... 3 more"));
    assert!(events.iter().all(|e| e.schema.is_some()));
    assert_eq!(events[1].span.line, 6);

    let (_, events) = discover(Input::from_reader("t", data.leak() as &[u8]).unwrap()).unwrap();
    let first = events.map(|r| r.unwrap().0).next().unwrap();
    let texts: Vec<&str> = first.iter().map(|l| l.text().unwrap()).collect();
    assert_eq!(texts[0], "2026-11-24 10:00:00 ERROR app: failed");
    assert_eq!(texts[1..], extra.lines().collect::<Vec<_>>());
}

#[test]
fn continuation_without_strong_evidence_stays_raw() {
    // Exception name alone, unindented look-alikes, a blank line: no merge.
    for extra in [
        "java.lang.NullPointerException\n",
        "at least one worker is idle\n",
        "\n\tat a.B.c(B.java:1)\n",
        "   \n",
        "}\n",
    ] {
        let (_, events) = run(text_log(extra).leak());
        let n = extra.lines().count() as u64;
        let mut expected = vec![(1, true)];
        expected.extend((2..2 + n).map(|l| (l, false)));
        expected.extend((2 + n..11 + n).map(|l| (l, true)));
        // A blank line breaks the block, the indented line after it has no event to join.
        assert_eq!(lines_of(&events), expected, "{extra:?}");
        assert_eq!(events[0].span.len, 37, "{extra:?}");
    }
}

#[test]
fn evidence_levels() {
    assert_eq!(evidence("\tat a.B.c(B.java:1)"), Evidence::Strong);
    assert_eq!(evidence("Caused by: java.io.IOException"), Evidence::Strong);
    assert_eq!(
        evidence("Traceback (most recent call last):"),
        Evidence::Strong
    );
    assert_eq!(evidence("... 12 more"), Evidence::Strong);
    assert_eq!(
        evidence("ZeroDivisionError: division by zero"),
        Evidence::Weak
    );
    assert_eq!(evidence("System.InvalidOperationException"), Evidence::Weak);
    assert_eq!(evidence("Error: odd"), Evidence::None);
    assert_eq!(evidence("at least one"), Evidence::None);
    assert_eq!(evidence("   "), Evidence::Weak);
    assert_eq!(evidence(""), Evidence::None);
    assert_eq!(evidence("} event {"), Evidence::Weak);
    assert_eq!(evidence("]"), Evidence::Weak);
    assert_eq!(evidence("my Error: x"), Evidence::None);
}

#[test]
fn mixed_formats_get_one_schema_each() {
    let mut data = String::new();
    for i in 0..30 {
        data += &format!("2026-11-24 20:01:{i:02} INFO request {i} served\n");
        if i % 5 == 0 {
            data += &format!("{{\"event\":\"health\",\"n\":{i}}}\n");
        }
        if i % 10 == 0 {
            data += &format!("[db] {i} queries done\n");
        }
    }
    data += "\tat a.B.c(B.java:1)\n";
    let data: &'static [u8] = data.leak().as_bytes();
    let (st, events) = run(data);
    let formats: Vec<Format> = st.schemas.iter().map(|s| s.format).collect();
    assert_eq!(formats, [Format::Text, Format::JsonLines, Format::Text]);
    let ids = |line: &str| -> Vec<Option<usize>> {
        let starts: Vec<usize> = (0..data.len())
            .filter(|&i| i == 0 || data[i - 1] == b'\n')
            .filter(|&i| data[i..].starts_with(line.as_bytes()))
            .collect();
        events
            .iter()
            .filter(|e| starts.contains(&(e.span.offset as usize)))
            .map(|e| e.schema)
            .collect()
    };
    assert_eq!(ids("2026"), [Some(0); 30]);
    assert_eq!(ids("{"), [Some(1); 6]);
    assert_eq!(ids("[db]"), [Some(2); 3]);
    // The stack trace line still joins the event before it.
    assert_eq!(events.last().unwrap().span.line, 39);
}

/// Free text (#153): lines that begin alike are no text format, unless the beginning is
/// evidently a header.
#[test]
fn free_text_gets_no_schema_from_groups() {
    let mut data = String::new();
    for i in 0..40 {
        data += &format!("MTRR map: {i} entries\nBIOS-{i}: [mem 0x{i}000] usable\n");
        data += &format!("Secure boot {i} disabled\nregistered thing number {i}\n");
    }
    let (st, events) = run(data.leak().as_bytes());
    assert_eq!(st.schemas, []);
    assert!(events.iter().all(|e| e.schema.is_none()));
    // The lines are still grouped (#96).
    let ids: Vec<_> = events.iter().map(|e| e.template).collect();
    assert!(ids[0].is_some());
    assert_eq!(ids[..4], ids[156..]);
}

/// Sections of a configuration file are no bracket headers (#153).
#[test]
fn sections_are_no_headers() {
    let mut data = String::new();
    for i in 0..20 {
        data += &format!("[[package]]\nname = \"p{i}\"\nversion = \"1.{i}\"\n\n");
    }
    let (st, _) = run(data.leak().as_bytes());
    assert_eq!(st.schemas, []);
}

/// Keys first seen after the sample (#91): known fields stay, the new one is an extra; a
/// value of the wrong type still makes the line raw.
#[test]
fn rare_keys_outside_the_sample() {
    let mut data = String::new();
    for i in 0..crate::sample::SAMPLE_LINES {
        data += &format!("{{\"n\":{i},\"msg\":\"tick\"}}\n");
    }
    data += "{\"n\":1,\"msg\":\"tick\",\"panic\":{\"code\":7}}\n";
    data += "{\"n\":true,\"msg\":\"tick\",\"panic\":1}\n";
    let (st, events) = run(data.leak().as_bytes());
    let [.., rare, wrong] = events.as_slice() else {
        unreachable!()
    };
    assert_eq!(st.schemas[0].fields.len(), 2);
    assert_eq!(rare.schema, Some(0));
    assert_eq!(rare.template, Some(0));
    let panic = Value::Object(vec![("code".into(), Value::Int(7))]);
    assert_eq!(rare.extra, [("panic".into(), panic)]);
    assert_eq!((wrong.schema, wrong.extra.len()), (None, 0));
}

#[test]
fn lines_that_stay_raw_do_not_shape_the_schema() {
    let mut data = Vec::new();
    for i in 0..20 {
        data.extend(format!("2026-11-24 20:01:{i:02} INFO {} job {i}\n", 100 + i).bytes());
        if i % 2 == 0 {
            data.extend(format!("2026-11-24 20:02:{i:02} INFO 1").bytes());
            data.push(0xff);
            data.extend(format!("{i} job {i}\n").bytes());
        }
    }
    let (st, events) = discover(Input::from_reader("t", data.leak() as &[u8]).unwrap()).unwrap();
    assert_eq!(events.explanation().excluded, 10);
    assert_eq!(st.schemas[0].fields[2].data_type, DataType::Int);
    let raw = events
        .filter(|e| e.as_ref().unwrap().1.schema.is_none())
        .count();
    assert_eq!(raw, 10, "the invalid lines are still events");
}

#[test]
fn format_switch_within_a_file() {
    let mut data = String::new();
    for i in 0..40 {
        data += &format!("2026-11-24 20:01:{i:02} INFO job {i} done\n");
    }
    for i in 0..40 {
        data += &format!("{{\"level\":\"info\",\"job\":{i}}}\n");
    }
    let (st, events) = run(data.leak().as_bytes());
    assert_eq!(st.schemas.len(), 2);
    let ids: Vec<Option<usize>> = events.iter().map(|e| e.schema).collect();
    let (text, json) = (ids[0], ids[40]);
    assert!(text.is_some() && json.is_some() && text != json);
    assert!(ids[..40].iter().all(|&i| i == text));
    assert!(ids[40..].iter().all(|&i| i == json));
}

#[test]
fn read_error_follows_pending_events() {
    let (_, mut events) = discover(Input::from_reader("t", &b"a=1 b=x\n"[..]).unwrap()).unwrap();
    let prefix = Lines::new(
        &b"a=1 b=x\n    at app.Job.run(Job.java:17)\n"[..],
        DEFAULT_MAX_LINE_LEN,
    )
    .map(|line| line.map(InputItem::Line));
    events.lines = Box::new(prefix.chain(std::iter::once(Err(io::ErrorKind::InvalidData.into()))));

    let (lines, event) = events.next().unwrap().unwrap();
    assert_eq!(event.schema, Some(0));
    assert_eq!(lines.len(), 2);
    assert_eq!(
        events.next().unwrap().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(events.next().is_none());
}

#[test]
fn rotation_boundary_releases_incomplete_grouped_records() {
    let valid = b"{\n  \"id\": 1\n}\n{\n  \"id\": 2\n}\n";
    let (_, mut events) = discover(Input::from_reader("t", &valid[..]).unwrap()).unwrap();
    assert!(events.grouper.is_some());
    let line = |generation| {
        move |result: io::Result<RawLine>| {
            result.map(|mut line| {
                line.generation = Some(generation);
                InputItem::Line(line)
            })
        }
    };
    let incomplete = Lines::new(&b"{\n  \"id\": 3\n"[..], DEFAULT_MAX_LINE_LEN).map(line(0));
    let boundary = || std::iter::once(Ok(InputItem::Boundary));
    let array = Lines::new(
        &b"[\n  {\n    \"id\": 4\n  }\n]\n"[..],
        DEFAULT_MAX_LINE_LEN,
    )
    .map(line(1));
    let object = Lines::new(&b"{\n  \"id\": 5\n}\n"[..], DEFAULT_MAX_LINE_LEN).map(line(2));
    events.lines = Box::new(
        incomplete
            .chain(boundary())
            .chain(array)
            .chain(boundary())
            .chain(object),
    );
    let mut results: Vec<_> = events
        .by_ref()
        .take(5)
        .map(|event| event.unwrap())
        .collect();
    let (_, replay) = events
        .replay(Input::from_reader("t", &valid[..]).unwrap())
        .unwrap();
    let replayed: Vec<_> = replay.map(|event| event.unwrap().1.schema).collect();
    assert_eq!(replayed, [Some(0), Some(0)]);
    results.extend(events.map(|event| event.unwrap()));
    assert_eq!(results.len(), 6);
    assert_eq!(results[0].0[0].text(), Some("{"));
    assert_eq!(results[1].0[0].text(), Some("  \"id\": 3"));
    assert_eq!(results[0].1.schema, None);
    assert_eq!(results[1].1.schema, None);
    assert_eq!(results[2].0[0].text(), Some("["));
    assert_eq!(results[2].1.schema, None);
    assert_eq!(results[3].1.values, [Some(Value::Int(4))]);
    assert_eq!((results[3].1.span.line, results[3].1.span.offset), (2, 2));
    assert_eq!(results[4].0[0].text(), Some("]"));
    assert_eq!(results[4].1.schema, None);
    assert_eq!(results[5].1.values, [Some(Value::Int(5))]);
    assert_eq!((results[5].1.span.line, results[5].1.span.offset), (1, 0));
}

#[test]
fn read_ahead_preserves_text_events_and_templates_in_order() {
    let mut data = String::new();
    for i in 0..800 {
        use std::fmt::Write;
        writeln!(data, "[2026-12-04 10:00:00][INFO][app] job {i} completed").unwrap();
        if i % 23 == 0 {
            data.push_str("    at app.Job.run(Job.java:17)\n");
        }
    }
    let run = |read_ahead, limit| {
        let input = Input::from_reader("text", std::io::Cursor::new(data.clone())).unwrap();
        let (structure, mut events) = discover(input).unwrap();
        assert_eq!(structure.schemas[0].format, Format::Text);
        if read_ahead {
            events.lines = Box::new(
                parse_ahead::ParseAhead::start(events.lines, structure.schemas[0].clone()).unwrap(),
            );
        }
        let mut out = Vec::new();
        crate::output::write_events(&mut out, &structure, (&mut events).take(limit), None).unwrap();
        (out, events.templates())
    };
    assert_eq!(run(false, 1), run(true, 1));
    assert_eq!(run(false, usize::MAX), run(true, usize::MAX));
}

#[test]
fn follows_a_growing_file() {
    use std::io::Write;
    let path = std::env::temp_dir().join(format!("karde-follow-{}.log", std::process::id()));
    let line = |i: u32| format!("a={i} b=x\n");
    let mut file = std::fs::File::create(&path).unwrap();
    for i in 0..10 {
        file.write_all(line(i).as_bytes()).unwrap();
    }
    let (st, mut events) = follow(&path, None).unwrap();
    assert_eq!(st.schemas[0].format, Format::Logfmt);
    assert_eq!(st.source.capabilities.size, None);
    assert_eq!(st.source.modified, None);
    // The last line is released by the idle timeout, not by a following line.
    for i in 0..10 {
        assert_eq!(events.next().unwrap().unwrap().1.span.line, i + 1);
    }
    file.write_all(line(10).as_bytes()).unwrap();
    // An incomplete line waits for its newline.
    file.write_all(b"a=11").unwrap();
    let (lines, e) = events.next().unwrap().unwrap();
    assert_eq!((e.span.line, e.schema), (11, Some(0)));
    assert_eq!(lines[0].text(), Some("a=10 b=x"));
    file.write_all(b" b=y\n").unwrap();
    let (lines, _) = events.next().unwrap().unwrap();
    assert_eq!(lines[0].text(), Some("a=11 b=y"));
    drop(events);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn profiled_tail_groups_the_first_json_record_when_completed_after_startup() {
    use std::io::Write;

    let path = std::env::temp_dir().join(format!("karde-empty-tail-{}.log", std::process::id()));
    let (st, _) = run(b"{\"id\":1}\n");
    for (prefix, rest) in [("", "{\n  \"id\": 2\n}\n"), ("{\n", "  \"id\": 2\n}\n")] {
        std::fs::write(&path, prefix).unwrap();
        let (_, mut events) = follow(&path, Some(st.schemas.clone())).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(rest.as_bytes())
            .unwrap();
        let (_, event) = events.next().unwrap().unwrap();
        assert_eq!(event.schema, Some(0));
        assert_eq!(event.values, [Some(Value::Int(2))]);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn tail_of_an_empty_file_detects_utf16_from_the_first_bytes() {
    use std::io::Write;

    for (name, bom, bytes) in [
        ("le", [0xff, 0xfe], u16::to_le_bytes as fn(u16) -> [u8; 2]),
        ("be", [0xfe, 0xff], u16::to_be_bytes),
    ] {
        let path =
            std::env::temp_dir().join(format!("karde-tail-{name}-{}.log", std::process::id()));
        let mut file = std::fs::File::create(&path).unwrap();
        let (st, _) = run(b"{\"a\":1}\n");
        let (_, mut events) = follow(&path, Some(st.schemas)).unwrap();
        // The byte order mark arrives in pieces.
        file.write_all(&bom[..1]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        file.write_all(&bom[1..]).unwrap();
        let text = "{\"a\":2}\n{\"a\":3}\n";
        let text: Vec<u8> = text.encode_utf16().flat_map(bytes).collect();
        file.write_all(&text).unwrap();
        for (line, text, offset) in [(1, "{\"a\":2}", 0), (2, "{\"a\":3}", 18)] {
            let (lines, event) = events.next().unwrap().unwrap();
            assert_eq!(lines[0].text(), Some(text), "{name}");
            assert_eq!(event.schema, Some(0), "{name}");
            assert_eq!(
                (event.span.line, event.span.offset),
                (line, offset),
                "{name}"
            );
        }
        drop(events);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_live_source_with_a_broken_first_record_still_groups() {
    let (st, _) = run(b"{\"a\":1}\n");
    let data = format!("{{\n  oops\n}}\n{}", "{\n  \"a\": 2\n}\n".repeat(20));
    let input = Input::from_reader("live", std::io::Cursor::new(data.into_bytes())).unwrap();
    let (_, events) = with_schemas(input, st.schemas).unwrap();
    let structured = events.filter(|e| e.as_ref().unwrap().1.schema == Some(0));
    assert_eq!(structured.count(), 20);
}

#[test]
fn a_one_line_record_in_an_array_does_not_decide_live_grouping() {
    // Found by fuzzing: discovery and a profile replay of the same stream must agree.
    let data = b"[\n{}\n{\"c\"}\n{\n{\"\":\"-\"}";
    let (st, found) = run(data);
    let input = Input::from_reader("live", std::io::Cursor::new(data.to_vec())).unwrap();
    let (_, replay) = with_schemas(input, st.schemas).unwrap();
    let replay: Vec<_> = replay.map(|e| e.unwrap().1.schema).collect();
    assert_eq!(replay, found.iter().map(|e| e.schema).collect::<Vec<_>>());
}

#[test]
fn tail_emits_a_lone_blank_line() {
    let path = std::env::temp_dir().join(format!("karde-tail-blank-{}.log", std::process::id()));
    std::fs::write(&path, "").unwrap();
    let (_, mut events) = follow(&path, Some(Vec::new())).unwrap();
    std::fs::write(&path, "\n").unwrap();
    // Blocks until the line arrives, like the other follow tests.
    let (lines, _) = events.next().unwrap().unwrap();
    assert_eq!(lines[0].text(), Some(""));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn profiled_tail_of_an_empty_file_groups_multiline_xml() {
    let path = std::env::temp_dir().join(format!("karde-tail-xml-{}.log", std::process::id()));
    let data = br#"<Events>
  <Event xmlns="http://schemas.microsoft.com/win/2004/08/events/event">
    <System><EventID>1</EventID></System>
  </Event>
  <Event xmlns="http://schemas.microsoft.com/win/2004/08/events/event">
    <System><EventID>2</EventID></System>
  </Event>
</Events>
"#;
    let (st, _) = run(data);
    std::fs::write(&path, "").unwrap();
    let (_, events) = follow(&path, Some(st.schemas)).unwrap();
    std::fs::write(&path, data).unwrap();
    assert_eq!(
        events
            .take(4)
            .map(|item| item.unwrap().1.schema)
            .collect::<Vec<_>>(),
        [None, Some(0), Some(0), None]
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn follows_only_regular_uncompressed_files() {
    let path = std::env::temp_dir().join(format!("karde-follow-{}.gz", std::process::id()));
    std::fs::write(
        &path,
        [
            0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
    )
    .unwrap();
    let err = follow(&path, None).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    std::fs::remove_file(&path).unwrap();
}
