use super::*;
use crate::discover::{discover, with_schemas};
use crate::lines::{DEFAULT_MAX_LINE_LEN, Lines};

#[test]
fn simple_console_exception_stays_with_its_header() {
    let data = concat!(
        "fail: Example.Service[12]\n",
        "      => tenant=west\n",
        "      request failed\n",
        "      System.InvalidOperationException: request failed\n",
        "warn: Example.Service[-1]\n",
        "      upstream timed out\n",
    )
    .as_bytes();
    let (_, events) = discover(Input::from_reader("t", data).unwrap()).unwrap();
    let (_, replay) = events
        .replay(Input::from_reader("t", data).unwrap())
        .unwrap();
    for events in [
        events,
        replay.with_parse_ahead(Some(8 * 1024 * 1024)).unwrap(),
    ] {
        let rows: Vec<_> = events.map(Result::unwrap).collect();
        assert_eq!(rows.len(), 2);
        let (lines, first) = &rows[0];
        assert!(first.schema.is_some());
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[3].text(),
            Some("      System.InvalidOperationException: request failed")
        );
        assert_eq!(rows[1].1.span.line, 5);
    }
}

#[test]
fn simple_console_body_does_not_consume_a_different_schema() {
    let input = |data: &'static [u8]| Input::from_reader("t", data).unwrap();
    let (json, _) = discover(input(b"{\"message\":\"one\"}\n{\"message\":\"two\"}\n")).unwrap();
    let (text, _) = discover(input(
        b"fail: Example.Service[12]\nwarn: Example.Service[-1]\n",
    ))
    .unwrap();
    let schemas = json.schemas.into_iter().chain(text.schemas).collect();
    let (_, events) = with_schemas(
        input(b"fail: Example.Service[12]\n      {\"message\":\"second event\"}\n"),
        schemas,
    )
    .unwrap();
    let ids: Vec<_> = events.map(|row| row.unwrap().1.schema).collect();
    assert_eq!(ids, [Some(1), Some(0)]);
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
fn rotation_detects_xml_grouping_for_each_generation() {
    let wrapped = b"<Events>\n<Event xmlns=\"http://schemas.microsoft.com/win/2004/08/events/event\">\n<System><EventID>1</EventID></System>\n</Event>\n</Events>\n";
    let flat = b"<Event xmlns=\"http://schemas.microsoft.com/win/2004/08/events/event\"><System><EventID>2</EventID></System></Event>\n";
    let standalone = b"<Event xmlns=\"http://schemas.microsoft.com/win/2004/08/events/event\">\n<System><EventID>3</EventID></System>\n</Event>\n";
    let (_, mut events) = discover(Input::from_reader("xml", &wrapped[..]).unwrap()).unwrap();

    let segment = |data: &'static [u8], generation| {
        Lines::new(data, DEFAULT_MAX_LINE_LEN).map(move |line| {
            line.map(|mut line| {
                line.generation = Some(generation);
                InputItem::Line(line)
            })
        })
    };
    let boundary = || std::iter::once(Ok(InputItem::Boundary));
    let mut standalone = segment(standalone, 2);
    let opening = standalone.next().unwrap();
    let pauses = std::iter::repeat_with(|| Err(io::ErrorKind::WouldBlock.into())).take(2);
    events.lines = Box::new(
        segment(wrapped, 0)
            .chain(boundary())
            .chain(segment(flat, 1))
            .chain(boundary())
            .chain(std::iter::once(opening))
            .chain(pauses)
            .chain(standalone)
            .chain(boundary())
            .chain(segment(b"<Event>\n", 3))
            .chain(boundary())
            .chain(segment(flat, 4)),
    );

    let results: Vec<_> = events
        .by_ref()
        .map(|item| {
            let (lines, event) = item.unwrap();
            (lines[0].generation(), event.schema, event.span.line)
        })
        .collect();
    assert_eq!(
        results,
        [
            (Some(0), None, 1),
            (Some(0), Some(0), 2),
            (Some(0), None, 5),
            (Some(1), Some(0), 1),
            (Some(2), Some(0), 1),
            (Some(3), None, 1),
            (Some(4), Some(0), 1),
        ]
    );
    let (_, replay) = events
        .replay(Input::from_reader("xml", &wrapped[..]).unwrap())
        .unwrap();
    assert_eq!(
        replay
            .map(|item| item.unwrap().1.schema)
            .collect::<Vec<_>>(),
        [None, Some(0), None]
    );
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
