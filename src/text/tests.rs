use super::*;

/// Message of each line, as the parser for the discovered boundary sees it.
fn messages(lines: &[&str]) -> Vec<Option<String>> {
    let parser = TextParser::discover(lines).expect("boundary");
    lines
        .iter()
        .map(|l| {
            let r = parser.parse(l)?;
            match &r.last()?.1 {
                Value::Str(s) => Some(s.clone()),
                _ => None,
            }
        })
        .collect()
}

#[test]
fn boundary_by_markers() {
    let syslog = [
        "Jun 14 15:16:01 combo sshd(pam_unix)[19939]: check pass; user unknown",
        "Jun 14 15:16:02 combo su(pam_unix)[1]: session opened: for root",
        "Jun 14 15:16:03 combo kernel: eth0: link up",
    ];
    assert_eq!(
        find_boundary(&syslog),
        Some(Boundary::Marker {
            kind: Kind::Colon,
            k: 1,
            then: 0
        })
    );
    assert_eq!(
        messages(&syslog)[1].as_deref(),
        Some("session opened: for root")
    );

    // The latest consistent marker wins: second ` - `, not the first.
    let zk = [
        "2015-07-29 17:41:44,747 - INFO  [QuorumPeer[myid=1]/0:2181:F@774] - Notification time out: 3200",
        "2015-07-29 17:41:45,001 - WARN  [RecvWorker:1:Q@765] - Interrupting SendWorker",
    ];
    assert_eq!(messages(&zk)[1].as_deref(), Some("Interrupting SendWorker"));

    let apache = [
        "[Sun Dec 04 04:47:44 2005] [notice] workerEnv.init() ok",
        "[Sun Dec 04 04:47:45 2005] [error] [client 1.2.3.4] Directory index forbidden",
    ];
    assert_eq!(
        messages(&apache)[1].as_deref(),
        Some("[client 1.2.3.4] Directory index forbidden")
    );

    // A later colon after lowercase words is in the message, even in every line (#161).
    let pgbouncer = [
        "2018-09-12 16:09:05.505 3394 LOG C-0x5623: db/u@127.0.0.1:44090 login attempt: db=x",
        "2018-09-12 16:09:05.506 3394 LOG C-0x5624: db/u@127.0.0.1:44091 closing because: ok",
    ];
    assert_eq!(
        messages(&pgbouncer)[0].as_deref(),
        Some("db/u@127.0.0.1:44090 login attempt: db=x")
    );
    let postgres = [
        "2017-09-06 08:41:42 UTC [36]: [253-1] LOG:  duration: 0.168 ms  statement: BEGIN;",
        "2017-09-06 08:41:43 UTC [37]: [254-1] LOG:  duration: 2.280 ms  statement: END;",
    ];
    assert_eq!(
        messages(&postgres)[1].as_deref(),
        Some("duration: 2.280 ms  statement: END;")
    );
}

#[test]
fn level_and_thread_after_a_marker() {
    // Veeam (#334): thread id and mixed-case level belong to the header.
    let veeam = [
        "[01.12.2026 09:47:07] <07> Info     Starting job session 'Backup Job 1'",
        "[01.12.2026 09:47:09] <12> Warning  Retry 2 of 5 for disk 'a.vmdk'",
        "[01.12.2026 09:47:11] <12> Error    Failed to connect to host '10.0.0.5'",
    ];
    assert_eq!(
        messages(&veeam)[1].as_deref(),
        Some("Retry 2 of 5 for disk 'a.vmdk'")
    );
    // The thread is a number without its brackets (#341).
    assert_eq!(
        fields(&veeam)[0].as_ref().unwrap()[1],
        ("field_2".into(), "07".into())
    );
    let level_only = ["[t1] Info Started", "[t2] Error Failed hard"];
    assert_eq!(messages(&level_only)[1].as_deref(), Some("Failed hard"));
    // A number without a level after it stays in the message.
    let counts = ["[t1] 12 files copied", "[t2] 3 files copied"];
    assert_eq!(messages(&counts)[1].as_deref(), Some("3 files copied"));
}

#[test]
fn header_fields() {
    let line = "2015-10-18 18:01:47,978 INFO [IPC Server handler 19] org.Foo: Progress 0.29";
    let parser = TextParser::discover(&[line]).unwrap();
    let record = parser.parse(line).unwrap();
    let s = |v: &str| Value::Str(v.into());
    assert_eq!(
        record,
        [
            ("field_1".into(), s("2015-10-18 18:01:47,978")),
            ("field_2".into(), s("INFO")),
            ("field_3".into(), s("IPC Server handler 19")),
            ("field_4".into(), s("org.Foo")),
            ("message".into(), s("Progress 0.29")),
        ]
    );
}

#[test]
fn boundary_by_columns() {
    // BGL-like: no markers; typed and low-cardinality columns, then message words.
    let words = [
        "instruction cache parity error",
        "generating core.1",
        "ciod: failed",
        "data TLB error",
    ];
    let lines: Vec<String> = (0..200)
        .map(|i| {
            format!(
                "- 11178{i:05} R{:02}-M1 RAS KERNEL INFO {}",
                i % 64,
                words[i % 4]
            )
        })
        .collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert_eq!(find_boundary(&lines), Some(Boundary::Count(6)));
    assert_eq!(messages(&lines)[2].as_deref(), Some("ciod: failed"));

    // zap console (#178): few distinct messages; only the caller follows the typed columns.
    let zap: Vec<String> = (0..200)
        .map(|i| {
            let message = ["request served", "cache miss", "worker started"][i % 3];
            format!(
                "2026-12-02T08:00:{:02}.000+0100\tINFO\tsrv/http.go:{}\t{message}",
                i % 60,
                i % 2
            )
        })
        .collect();
    let zap: Vec<&str> = zap.iter().map(String::as_str).collect();
    assert_eq!(find_boundary(&zap), Some(Boundary::Count(3)));
    // Windows CBS: a column of `Info` is a level, the component after it is header.
    let cbs: Vec<String> = (0..200)
        .map(|i| {
            let level = ["Info", "Info", "Error"][i % 3];
            let message = ["Ending txn", "Loaded 3 packages from store", "Cache miss"][i % 3];
            format!("2026-12-02 08:00:{:02}, {level}  CSI  {message}", i % 60)
        })
        .collect();
    let cbs: Vec<&str> = cbs.iter().map(String::as_str).collect();
    assert_eq!(find_boundary(&cbs), Some(Boundary::Count(3)));
}

#[test]
fn no_boundary_without_evidence() {
    // Free text: no markers, no typed header column.
    let prose = [
        "the quick brown fox",
        "jumps over the lazy dog",
        "and runs away again",
    ];
    assert_eq!(find_boundary(&prose), None);
    // Markers in fewer than 90 % of the lines.
    let mixed = ["a b: c", "d e: f", "g h i", "j k l"];
    assert_eq!(find_boundary(&mixed), None);
    assert_eq!(find_boundary(&[]), None);
}

/// Header fields of each line as `(name, value)`, without the message; `None` = raw.
fn fields(lines: &[&str]) -> Vec<Option<Vec<(String, String)>>> {
    let parser = TextParser::discover(lines).expect("boundary");
    lines
        .iter()
        .map(|l| {
            let r = parser.parse(l)?;
            Some(
                r.into_iter()
                    .filter(|(k, _)| k != MESSAGE)
                    .map(|(k, v)| match v {
                        Value::Str(s) => (k, s),
                        v => panic!("{v:?}"),
                    })
                    .collect(),
            )
        })
        .collect()
}

fn f(pairs: &[(&str, &str)]) -> Option<Vec<(String, String)>> {
    Some(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

#[test]
fn optional_middle_column() {
    // Proxifier: `*64` only in some lines, before the separator.
    let lines = [
        "[10.30 16:49:06] chrome.exe - proxy:5070 open",
        "[10.30 16:49:07] chrome.exe *64 - proxy:5070 close",
        "[10.30 16:49:08] Dropbox.exe - proxy:5070 open",
    ];
    assert_eq!(
        fields(&lines),
        [
            f(&[("field_1", "10.30 16:49:06"), ("field_2", "chrome.exe")]),
            f(&[
                ("field_1", "10.30 16:49:07"),
                ("field_2", "chrome.exe"),
                ("field_3", "*64")
            ]),
            f(&[("field_1", "10.30 16:49:08"), ("field_2", "Dropbox.exe")]),
        ]
    );
}

#[test]
fn extra_token_after_split_column() {
    // `([31211]):` carries the colon, but `sandboxd[129]` is still the component (#144).
    let lines = [
        "Jul 1 09:00:55 host-a kernel[0]: one",
        "Jul 1 09:00:56 host-a sandboxd[129] ([31211]): two",
        "Jul 1 09:00:57 host-a sandboxd[129] ([31212]): three",
        "Jul 1 09:00:58 host-a configd[53]: four",
    ];
    assert_eq!(
        fields(&lines)[1],
        f(&[
            ("field_1", "Jul 1 09:00:56"),
            ("field_2", "host-a"),
            ("field_3", "sandboxd"),
            ("field_4", "129"),
            ("field_5", "([31211])"),
        ])
    );
}

#[test]
fn variable_header_length_is_aligned() {
    let lines = [
        "Jul 1 09:00:55 host-a kernel[0]: one",
        "Jul 1 09:00:56 host-b Google Chrome Helper[37]: two",
        "Jul 1 09:00:57 locationd[82]: three",
        "Jul 1 09:00:58 host-a kernel: four",
        "Jul 1 09:00:59 syslogd[9]: five",
    ];
    assert_eq!(
        fields(&lines),
        [
            // Base columns: time, host, component; `[x]` split off as an optional field.
            f(&[
                ("field_1", "Jul 1 09:00:55"),
                ("field_2", "host-a"),
                ("field_5", "kernel"),
                ("field_6", "0")
            ]),
            // Extra words before the component get optional columns of their own.
            f(&[
                ("field_1", "Jul 1 09:00:56"),
                ("field_2", "host-b"),
                ("field_3", "Google"),
                ("field_4", "Chrome"),
                ("field_5", "Helper"),
                ("field_6", "37"),
            ]),
            // Missing host: prefix and suffix are anchored, the gap stays empty.
            f(&[
                ("field_1", "Jul 1 09:00:57"),
                ("field_5", "locationd"),
                ("field_6", "82")
            ]),
            f(&[
                ("field_1", "Jul 1 09:00:58"),
                ("field_2", "host-a"),
                ("field_5", "kernel")
            ]),
            f(&[
                ("field_1", "Jul 1 09:00:59"),
                ("field_5", "syslogd"),
                ("field_6", "9")
            ]),
        ]
    );
}

#[test]
fn message_words_before_a_later_marker_are_no_header_columns() {
    let mut lines: Vec<String> = (0..20)
        .map(|i| format!("[2026-10-11 12:00:{i:02}] UpdatesJob: finished {i}"))
        .collect();
    lines.push("[2026-10-11 12:01:00] Change number 1->2, apps: 0/1".into());
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let parsed = fields(&lines);
    assert!(parsed[..20].iter().all(Option::is_some));
    assert_eq!(parsed[20], None);
}

#[test]
fn a_sentence_before_a_colon_is_message() {
    let lines = [
        "[2026-10-11 12:00:07] Client version: 1",
        "[2026-10-11 12:00:08] Change number 1->2, apps: 0",
        "[2026-10-11 12:00:09] Client version: 3",
    ];
    assert_eq!(messages(&lines)[0].as_deref(), Some("Client version: 1"));
    // Lowercase host and program are columns, as before.
    let lines = [
        "Jul 1 09:00:55 combo kernel: one",
        "Jul 1 09:00:56 combo kernel: two",
    ];
    assert_eq!(messages(&lines)[0].as_deref(), Some("one"));
}

#[test]
fn indented_line_without_a_time_is_no_header() {
    let lines = [
        "2026-12-07 12:00:00 [s=1]",
        "2026-12-07 12:00:01 [s=2]",
        "    MESSAGE=Started [x-run] task",
    ];
    assert_eq!(fields(&lines)[2], None);
}

#[test]
fn single_line_without_base_columns_is_raw() {
    let mut lines: Vec<String> = (0..9)
        .map(|i| format!("2026-11-24 10:00:0{i} INFO app: tick {i}"))
        .collect();
    lines.insert(4, "Error: odd".into());
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let parser = TextParser::discover(&lines).unwrap();
    assert!(parser.parse(lines[4]).is_none());
    assert!(parser.parse(lines[5]).is_some());
}

#[test]
fn rare_layouts_are_raw() {
    // One line in 200 has an extra token: below 1 %, so that line is not interpreted.
    let mut lines: Vec<String> = (0..199)
        .map(|i| format!("2026-11-24 10:00:{:02} INFO comp: msg {i}", i % 60))
        .collect();
    lines.push("2026-11-24 10:00:00 INFO extra comp: odd".into());
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let parsed = fields(&lines);
    assert!(parsed[..199].iter().all(Option::is_some));
    assert_eq!(parsed[199], None);
}

#[test]
fn split_id_suffix() {
    assert_eq!(split_suffix("sshd[42]"), Some(("sshd", "42")));
    assert_eq!(split_suffix("su(pam_unix)[1]"), Some(("su(pam_unix)", "1")));
    assert_eq!(split_suffix("[42]"), None);
    assert_eq!(split_suffix("sshd"), None);
    assert_eq!(
        split_suffix("RecvWorker:1:Q$R@762"),
        Some(("RecvWorker:1:Q$R", "762"))
    );
    assert_eq!(
        split_suffix("2026-12-07T19:00:00.123456 #1234"),
        Some(("2026-12-07T19:00:00.123456", "1234"))
    );
    assert_eq!(split_suffix("issue #12"), None);
    assert_eq!(split_suffix("10:00:00 INF"), Some(("10:00:00", "INF")));
    assert_eq!(split_suffix("Sun Dec 04 04:47:44 2005"), None);
    assert_eq!(split_suffix("upload error"), None);
    assert_eq!(split_suffix("user@example.com"), None);
    assert_eq!(split_suffix("@762"), None);
}

#[test]
fn ties_resolve_to_the_first_value() {
    assert_eq!(mode([3, 4, 4, 3].into_iter()), Some((3, 2)));
    assert_eq!(mode([4, 3, 3, 4].into_iter()), Some((4, 2)));
    assert_eq!(mode([1, 2, 2].into_iter()), Some((2, 2)));
    // Same input, same structure: header lengths tie 10:10.
    let lines: Vec<String> = (0..10)
        .flat_map(|i| {
            [
                format!("2026-11-24 20:01:{i:02} INFO a: msg {i}"),
                format!("2026-11-24 20:01:{i:02} INFO b c: msg {i}"),
            ]
        })
        .collect();
    let sample: Vec<&str> = lines.iter().map(String::as_str).collect();
    let first = TextParser::discover(&sample).unwrap().spec();
    for _ in 0..50 {
        assert_eq!(TextParser::discover(&sample).unwrap().spec(), first);
    }
}

/// A bracketed component in 90 % of the lines is no header column: the other 10 % would not
/// parse, and the score would sit exactly on the detection threshold, so that one line more
/// or less turns the whole file raw.
#[test]
fn optional_bracket_component_stays_in_the_message() {
    let lines: Vec<String> = (0..100)
        .map(|i| {
            let ts = format!(
                "[03.12.2026 22:17:{:02}.437]    <{:02}>    Info (3)",
                i % 60,
                i % 7
            );
            match i % 10 {
                0 => format!("{ts}    CertificateValidation Remote certificate is trusted"),
                _ => format!("{ts}    [CSafeCommandWrapper] Execute command {i}"),
            }
        })
        .collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert!(messages(&lines).iter().all(Option::is_some));
}

/// A sentence repeated by many events, with long exception dumps between them, makes its first
/// words look like constant columns: a run of untyped columns is a logger or component, not those
/// words (#435, #451).
#[test]
fn a_repeated_sentence_is_not_a_header_column_run() {
    let mut lines = Vec::new();
    for i in 0..200 {
        lines.push(format!(
            "[2026-11-07 00:49:{:02} UTC] DNS Server failed to resolve the request 'h{i}.example. A IN' using forwarders: x",
            i % 60
        ));
        lines.push("System.Net.Http.HttpRequestException: The response ended prematurely".into());
        lines.extend(
            (0..14).map(|j| format!("   at Foo.Bar.Baz{j}(String arg) in File.cs:line {i}")),
        );
    }
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    // No header at all is fine; one that swallows the sentence is not.
    if let Some(parser) = TextParser::discover(&lines) {
        let record = parser.parse(lines[0]).expect("first line parses");
        let message = match &record.last().unwrap().1 {
            Value::Str(s) => s.clone(),
            other => panic!("{other:?}"),
        };
        assert!(
            message.starts_with("DNS Server failed to resolve"),
            "{message}"
        );
    }
}

#[test]
fn bracketed_levels_can_precede_a_process_triple() {
    let lines = [
        "[info] <0.123.0> started service",
        "[warning] <2.17.1> retrying",
        "[error] <0.456.0> failed to start",
    ];
    assert_eq!(messages(&lines)[1].as_deref(), Some("retrying"));
    assert_eq!(fields(&lines)[0].as_ref().unwrap()[1].1, "<0.123.0>");
    assert_eq!(
        messages(&lines[..2])[0].as_deref(),
        Some("<0.123.0> started service")
    );
    let mut mixed = lines.repeat(4);
    mixed.push("[info] ready");
    assert_eq!(
        messages(&mixed)[0].as_deref(),
        Some("<0.123.0> started service")
    );
    for prefix in ["<1.2>", "<1.2.3.4>", "<1..3>", "1.2.3", "<1.2.x>"] {
        let line = format!("[info] {prefix} ready");
        assert_eq!(
            messages(&[line.as_str(); 3])[0],
            Some(format!("{prefix} ready"))
        );
    }
}
