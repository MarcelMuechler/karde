//! The exported pattern (#52) splits lines like karde does: for every structured event, the
//! pattern matches its line and each field value is the capture of the same name.

use std::fs::{self, File};
use std::io::Cursor;
use std::path::Path;

use karde::discover::discover;
use karde::export::{Dialect, export};
use karde::input::Input;
use karde::model::{FieldSource, ParserSpec, Value};
use regex::Regex;

/// Share of structured events whose line the pattern splits into the same field values.
fn agreement(data: Vec<u8>) -> Option<(f64, usize)> {
    let (structure, events) =
        discover(Input::from_reader("x", Cursor::new(data)).unwrap()).unwrap();
    let schema = structure.schemas.first()?;
    let pattern = export(schema, Dialect::Regex).ok()?.pattern;
    let re = Regex::new(&pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"));
    let (mut same, mut all) = (0, 0);
    for item in events {
        let (lines, e) = item.unwrap();
        if e.schema.is_none() {
            continue;
        }
        all += 1;
        let Some(text) = lines[0].text() else {
            continue;
        };
        let Some(caps) = re.captures(text) else {
            continue;
        };
        let fits = schema.fields.iter().zip(&e.values).all(|(f, v)| match v {
            Some(Value::Str(s)) => caps.name(&f.name).is_some_and(|c| c.as_str() == s),
            _ => true,
        });
        same += usize::from(fits);
    }
    (all > 0).then(|| (same as f64 / all as f64, all))
}

#[test]
fn exported_regex_agrees_with_the_parser() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    for name in [
        "text",
        "multiline",
        "utf16",
        "latin1",
        "syslog3164",
        "syslog5424",
        "access",
        "brackets",
        "python",
        "compose",
        "syslog-file",
        "veeam",
        "klog",
        "cri",
        "ruby",
        "serilog",
        "envoy",
    ] {
        let path = dir.join(format!("{name}.log"));
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut File::open(&path).unwrap(), &mut data).unwrap();
        let (share, n) = agreement(data).unwrap();
        assert_eq!(share, 1.0, "{name}: {n} events");
    }
}

#[test]
fn syslog_export_captures_localized_and_single_token_timestamps() {
    for time in [
        "Mar  4 20:01:01",
        "Mär  4 20:01:01",
        "Dez 24 20:01:01",
        "2026-12-04T20:01:01Z",
    ] {
        let data = format!("{time} mailhost postfix[123]: first\n").repeat(3);
        assert_eq!(agreement(data.into_bytes()), Some((1.0, 3)), "{time}");
    }
    // Behind a `<PRI>` the parser also takes a date and a time as one timestamp.
    for time in [
        "2026-12-04 20:01:01",
        "2026-12-04 20:01:01 CET",
        "2026-12-04 20:01:01 +0100",
        "4/30/2026, 7:21:49 PM GMT+2",
    ] {
        let data = format!("<13>{time} mailhost postfix[123]: first\n").repeat(3);
        assert_eq!(agreement(data.into_bytes()), Some((1.0, 3)), "{time}");
    }
}

/// Agreement on the Loghub-2.0 files, if downloaded: `cargo test --release --test export -- --ignored --nocapture`.
#[test]
#[ignore]
fn loghub_agreement() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/data/loghub-2k");
    let mut names: Vec<_> = fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    for name in names {
        let name = name.to_string_lossy();
        let bytes = fs::read(data.join(&*name).join(format!("{name}_2k.log"))).unwrap();
        match agreement(bytes) {
            Some((share, n)) => println!("{name:<12} {share:.4} of {n}"),
            None => println!("{name:<12} no pattern"),
        }
    }
}

#[test]
fn grok_and_refused_formats() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let schema_of = |name: &str| {
        let input = Input::from_reader("x", File::open(dir.join(name)).unwrap()).unwrap();
        discover(input).unwrap().0.schemas.remove(0)
    };
    let grok = export(&schema_of("text.log"), Dialect::Grok)
        .unwrap()
        .pattern;
    assert!(grok.starts_with(r"^[ \t]*(?<field_1>"), "{grok}");
    assert!(grok.ends_with("%{GREEDYDATA:message}$"), "{grok}");
    assert!(!grok.contains("(?P<"));
    for name in ["jsonl.log", "logfmt.log"] {
        assert!(export(&schema_of(name), Dialect::Regex).is_err(), "{name}");
    }
    let csv = export(&schema_of("csv.log"), Dialect::Regex).unwrap();
    assert!(csv.limitations.iter().any(|l| l.contains("header row")));
}

#[test]
fn syslog_export_matches_structured_data_boundaries() {
    let data = r#"[meta escaped="a\]b\"c\\d" unknown="\q"][timeQuality]"#;
    let line = format!("<13>1 - - - - - {data} message");
    let sample = format!("{line}\n{line}\n{line}\n");
    let input = Input::from_reader("x", Cursor::new(sample.into_bytes())).unwrap();
    let schema = discover(input).unwrap().0.schemas.remove(0);
    let export = export(&schema, Dialect::Regex).unwrap();
    let regex = Regex::new(&export.pattern).unwrap();
    assert_eq!(&regex.captures(&line).unwrap()["structured_data"], data);
    for data in ["[]", "[meta key=unquoted]", r#"[meta a="bad]bracket"]"#] {
        assert!(!regex.is_match(&format!("<13>1 - - - - - {data} message")));
    }
}

#[test]
fn access_export_keeps_missing_appended_positions() {
    let line = r#"127.0.0.1 - user [10/Oct/2000:13:55:36 -0700] "GET /log HTTP/1.1" 200 3 "-" "agent" - [edge internal]"#;
    let data = format!("{line}\n{line}\n");
    let input = Input::from_reader("x", Cursor::new(data)).unwrap();
    let mut schema = discover(input).unwrap().0.schemas.remove(0);
    assert!(schema.fields.iter().all(|field| field.name != "field_10"));

    let check = |schema: &karde::model::Schema| {
        let pattern = export(schema, Dialect::Regex).unwrap().pattern;
        let re = Regex::new(&pattern).unwrap();
        let captures = re.captures(line).unwrap();
        assert_eq!(&captures["field_10"], "-");
        assert_eq!(&captures["field_11"], "[edge internal]");
    };
    check(&schema);
    let appended = schema
        .fields
        .iter_mut()
        .find(|field| field.name == "field_11")
        .unwrap();
    appended.name = "upstream".into();
    appended.source = Some(FieldSource::Key("field_11".into()));
    check(&schema);
}

#[test]
fn export_reports_profile_source_corrections() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    for name in ["text.log", "jsonl.log"] {
        let input = Input::open(&dir.join(name)).unwrap();
        let mut schema = discover(input).unwrap().0.schemas.remove(0);
        let field = &mut schema.fields[0];
        field.source = Some(FieldSource::Key(field.name.clone()));
        field.name = "renamed".into();
        let dialects: &[Dialect] = if name == "text.log" {
            &[Dialect::Regex, Dialect::Grok, Dialect::Vrl]
        } else {
            &[Dialect::Vrl]
        };
        for &dialect in dialects {
            let result = export(&schema, dialect).unwrap();
            let notes: Vec<_> = result
                .limitations
                .iter()
                .filter(|note| note.contains("Apply profile source corrections"))
                .collect();
            assert_eq!(notes.len(), 1);
            if dialect == Dialect::Vrl {
                assert!(result.pattern.contains(notes[0]));
            }
        }
    }
}

#[test]
fn w3c_export_matches_whitespace_delimited_records() {
    let source = b"#Fields: date request status\n2026-03-04  \t\"GET /some path\" \t 200\n2026-03-05 \"GET /next\" 404\n";
    let input = Input::from_reader("x", &source[..]).unwrap();
    let schema = discover(input).unwrap().0.schemas.remove(0);
    let output = export(&schema, Dialect::Regex).unwrap();
    let re = Regex::new(&output.pattern).unwrap();
    let row = re
        .captures(" \t2026-03-04  \t\"GET /some path\" \t 200  ")
        .unwrap();
    assert_eq!(&row["request"], "\"GET /some path\"");
    assert_eq!(&row["status"], "200");
}

#[test]
fn ordinary_csv_header_can_start_with_hash() {
    let data = b"#id,status,message\n1,-,connected\n2,200,closed\n3,404,missing\n";
    let input = Input::from_reader("x", &data[..]).unwrap();
    let (structure, mut events) = discover(input).unwrap();
    assert_eq!(events.next().unwrap().unwrap().1.schema, None);
    let (lines, event) = events.next().unwrap().unwrap();
    assert_eq!(
        karde::output::event(&structure, &lines, &event)["fields"]["status"],
        "-"
    );
    let exported = export(&structure.schemas[0], Dialect::Regex).unwrap();
    assert!(
        exported
            .limitations
            .iter()
            .any(|note| note.contains("header row matches"))
    );
    assert!(
        !exported
            .limitations
            .iter()
            .any(|note| note.contains("missing-value marker"))
    );
}

#[test]
fn csv_capture_names_remain_unique_after_normalization() {
    let data = b"user-id,user_id,user_id_2\n1,2,3\n4,5,6\n";
    let input = Input::from_reader("x", &data[..]).unwrap();
    let schema = discover(input).unwrap().0.schemas.remove(0);
    let output = export(&schema, Dialect::Regex).unwrap();
    let re = Regex::new(&output.pattern).unwrap();
    let captures = re.captures("1,2,3").unwrap();
    assert_eq!(&captures["user_id_3"], "1");
    assert_eq!(&captures["user_id"], "2");
    assert_eq!(&captures["user_id_2"], "3");
    assert!(
        output
            .limitations
            .iter()
            .any(|note| note == "field \"user-id\" is the group \"user_id_3\"")
    );
    let grok = export(&schema, Dialect::Grok).unwrap();
    assert!(grok.pattern.contains("(?<user_id_3>"));
    let vrl = export(&schema, Dialect::Vrl).unwrap();
    assert!(vrl.pattern.contains(&output.pattern));
}

/// VRL (#54): parse functions for key-value formats, the exported regex for the others.
/// [`vrl_programs_run_in_vector`] executes them.
#[test]
fn vrl_programs() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let schema_of = |name: &str| {
        let input = Input::from_reader("x", File::open(dir.join(name)).unwrap()).unwrap();
        discover(input).unwrap().0.schemas.remove(0)
    };
    let json = export(&schema_of("jsonl.log"), Dialect::Vrl).unwrap();
    assert!(
        json.pattern
            .contains("parsed, err = parse_json(.message)\n")
    );
    assert!(
        json.limitations
            .iter()
            .any(|note| note.contains("exact decimal strings") && json.pattern.contains(note)),
        "{}",
        json.pattern
    );
    let logfmt = export(&schema_of("logfmt.log"), Dialect::Vrl)
        .unwrap()
        .pattern;
    assert!(logfmt.contains("parse_key_value(.message"), "{logfmt}");

    let schema = schema_of("text.log");
    let regex = export(&schema, Dialect::Regex).unwrap();
    let vrl = export(&schema, Dialect::Vrl).unwrap();
    assert!(
        vrl.pattern
            .contains(&format!("parse_regex(.message, r'{}')", regex.pattern))
    );
    assert!(vrl.pattern.starts_with("# note: "), "{}", vrl.pattern);
    assert!(vrl.pattern.ends_with("  . = merge(., object!(parsed))\n}"));
    assert_eq!(vrl.limitations, regex.limitations);
}

#[test]
fn every_dialect_rejects_an_invalid_parser_description() {
    let input = Input::from_reader("x", &include_bytes!("golden/text.log")[..]).unwrap();
    let mut schema = discover(input).unwrap().0.schemas.remove(0);
    schema.parser = ParserSpec::Fixed;
    for dialect in [Dialect::Regex, Dialect::Grok, Dialect::Vrl] {
        assert_eq!(
            export(&schema, dialect).unwrap_err(),
            "the profile's parser description does not fit its format"
        );
    }
}

/// Exported programs in a real Vector (#401). Opt-in, CI runs it with a pinned release:
/// `VECTOR=/path/to/vector cargo test --test export -- --ignored`
#[test]
#[ignore = "needs a Vector binary in $VECTOR"]
fn vrl_programs_run_in_vector() {
    let vector = std::env::var("VECTOR").expect("$VECTOR names the Vector binary");
    let dir = std::env::temp_dir().join(format!("karde-vrl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |log: &str, lines: &[&str]| -> Vec<serde_json::Value> {
        let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
        let input = Input::from_reader("x", File::open(golden.join(log)).unwrap()).unwrap();
        let schema = discover(input).unwrap().0.schemas.remove(0);
        let program = dir.join(format!("{log}.vrl"));
        let events = dir.join(format!("{log}.in"));
        std::fs::write(&program, export(&schema, Dialect::Vrl).unwrap().pattern).unwrap();
        let input: String = lines
            .iter()
            .map(|line| format!("{}\n", serde_json::json!({ "message": line })))
            .collect();
        std::fs::write(&events, input).unwrap();
        let output = std::process::Command::new(&vector)
            .args(["vrl", "--quiet", "--print-object", "--program"])
            .arg(&program)
            .arg("--input")
            .arg(&events)
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(output.status.success(), "{log}: {stdout}");
        // Vector logs its own start-up line to stdout.
        let events: Vec<serde_json::Value> = stdout
            .lines()
            .filter(|line| line.starts_with('{'))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), lines.len(), "{log}: {stdout}");
        events
    };
    let unchanged = |event: &serde_json::Value, line: &str| {
        assert_eq!(*event, serde_json::json!({ "message": line }));
    };

    let line = r#"{"level":"info","msg":"server started","port":8080}"#;
    let events = run("jsonl.log", &[line, "@@ nonsense"]);
    assert_eq!(events[0]["msg"], "server started");
    assert_eq!(events[0]["port"], 8080);
    unchanged(&events[1], "@@ nonsense");

    let events = run("jsonarray.log", &[r#"[{"id":1},2,null]"#, "{}", "[broken"]);
    assert_eq!(events[0]["items"], serde_json::json!([{"id":1}, 2, null]));
    unchanged(&events[1], "{}");
    unchanged(&events[2], "[broken");

    let line = r#"level=warn msg="slow \"GET /api\"" user= port=8080"#;
    let raw = [
        "@@ nonsense",
        "INFO user=bob action=login",
        "a=1 b=2 trailing",
        "a=1",
    ];
    let events = run("logfmt.log", &[&[line][..], &raw].concat());
    assert_eq!(events[0]["msg"], r#"slow "GET /api""#);
    assert_eq!(events[0]["user"], "");
    assert_eq!(events[0]["port"], "8080");
    for (event, line) in events[1..].iter().zip(raw) {
        unchanged(event, line);
    }

    let line = "2026-11-24 20:01:01 host sshd[123]: Accepted publickey for bob";
    let events = run("text.log", &[line, "@@ nonsense"]);
    assert_eq!(events[0]["field_1"], "2026-11-24 20:01:01");
    assert_eq!(events[0]["field_3"], "sshd");
    assert_eq!(events[0]["field_4"], "123");
    assert_eq!(events[0]["message"], "Accepted publickey for bob");
    unchanged(&events[1], "@@ nonsense");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A hyphenated Python logger name is one column in the parser and in the pattern (#397).
#[test]
fn hyphenated_logger_names_export() {
    let data = b"INFO:my-app:started now\nERROR:root:failed\nINFO:my-app:done\n";
    let input = Input::from_reader("x", &data[..]).unwrap();
    let schema = discover(input).unwrap().0.schemas.remove(0);
    let exported = export(&schema, Dialect::Regex).unwrap();
    let re = Regex::new(&exported.pattern).unwrap();
    let captures = re.captures("INFO:my-app:started now").unwrap();
    assert_eq!(&captures["field_2"], "my-app");
}

/// The last header bracket may touch a message that starts with `[` (#156): the pattern must
/// end the field where the parser does.
#[test]
fn closing_bracket_before_a_bracketed_message() {
    let data = b"[10:00:00][9][info][main] started now\n[10:00:01][9][warning][net] closed\n";
    let input = Input::from_reader("x", &data[..]).unwrap();
    let (structure, mut events) = discover(input).unwrap();
    let event = events.next().unwrap().unwrap().1;
    let schema = &structure.schemas[0];
    let re = Regex::new(&export(schema, Dialect::Regex).unwrap().pattern).unwrap();
    let captures = re
        .captures("[10:00:00][9][info][main] started now")
        .unwrap();
    for (field, value) in schema.fields.iter().zip(&event.values) {
        let Some(Value::Str(value)) = value else {
            panic!("{} is not text", field.name);
        };
        assert_eq!(&captures[field.name.as_str()], value, "{}", field.name);
    }
}

#[test]
fn a_bracket_group_before_a_colon_exports() {
    // Adjacent `[..][..]:` and `[main/INFO]:` with blanks or a `|` inside (#372).
    for header in [
        "[09:03:{s:02}][no_date][ideas.cpp:{s}]:",
        "[09:03:{s:02}] [Render thread #{s}/INFO]:",
        "[09:03:{s:02}] [main/INFO] [Mixin|Service/]:",
    ] {
        let data: String = (10..40)
            .map(|s| {
                let header = header
                    .replace("{s:02}", &s.to_string())
                    .replace("{s}", &s.to_string());
                format!("{header} loaded entry number {s}\n")
            })
            .collect();
        let (share, n) = agreement(data.into_bytes()).unwrap();
        assert_eq!((share, n), (1.0, 30), "{header}");
    }
}

#[test]
fn exported_regex_agrees_on_the_corpus() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/corpus");
    let mut checked = 0;
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        // `mixed.log` holds two layouts; a pattern describes one schema.
        if path.extension().is_none_or(|e| e != "log") || path.ends_with("mixed.log") {
            continue;
        }
        if let Some((share, n)) = agreement(fs::read(&path).unwrap()) {
            assert_eq!(share, 1.0, "{}: {n} events", path.display());
            checked += 1;
        }
    }
    assert!(
        checked >= 17,
        "only {checked} files have an exportable schema"
    );
}
