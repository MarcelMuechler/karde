//! The compiled `karde` binary as a process (#102): exit codes, stdin, usage errors, the schema
//! sidecar and a closed stdout. The library behind it is tested elsewhere.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn karde(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that fails early exits without reading its input.
    if let Err(e) = child.stdin.take().unwrap().write_all(stdin) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
    }
    child.wait_with_output().unwrap()
}

fn wait_for_test_child(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            // The process may have exited between the status check and the kill attempt.
            let _ = child.kill();
            child.wait().unwrap();
            panic!("karde did not exit within five seconds");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn parse_from_stdin_equals_parse_from_file() {
    let data = std::fs::read(golden("logfmt.log")).unwrap();
    let file = golden("logfmt.log");
    let from_file = karde(&["parse", file.to_str().unwrap()], b"");
    let from_stdin = karde(&["parse", "-"], &data);
    assert!(from_file.status.success() && from_stdin.status.success());
    let lines = |o: &Output| text(&o.stdout).lines().count();
    assert_eq!(lines(&from_file), lines(&from_stdin));
    assert!(lines(&from_file) > 0);
    // Only the source name differs, and it is not part of the events.
    assert_eq!(from_file.stdout, from_stdin.stdout);
}

#[test]
fn help_and_version_are_successful_commands() {
    for args in [&["--help"][..], &["parse", "-h"], &["export", "--help"]] {
        let output = karde(args, b"");
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(text(&output.stdout).starts_with("usage:"));
    }
    let output = karde(&["--version"], b"");
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        text(&output.stdout),
        format!("karde {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn usage_errors_exit_2_and_io_errors_exit_1() {
    for args in [
        &[][..],
        &["frobnicate", "x"],
        &["parse"],
        &["parse", "a", "b"],
        &["parse", "x", "--nope"],
        &["parse", "-", "--no-templates", "--params"],
        &["parse", "-", "--params", "--no-templates"],
        &["inspect", "-", "--no-templates"],
        &["parse", "x", "--follow-name"],
        &["parse", "-", "--schema", "--params"],
        &["parse", "-", "--profile", "--schema", "out.json"],
        &["parse", "-", "--timezone", "--params"],
        &["parse", "--"],
        &["parse", "--", "a", "b"],
        &["export", "profile.json", "--format", "--nope"],
    ] {
        let out = karde(args, b"");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(text(&out.stderr).starts_with("usage:"), "{args:?}");
    }
    let out = karde(&["inspect", "/does/not/exist.log"], b"");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("karde: "));
    let out = karde(&["parse", "-", "--timezone", "nowhere"], b"a=1\n");
    assert_eq!(out.status.code(), Some(1));
    let out = karde(&["parse", "-", "--timezone", "-01:30"], b"a=1\n");
    assert!(out.status.success());
}

#[test]
fn malformed_profiles_report_the_path_before_emitting_events() {
    let path =
        std::env::temp_dir().join(format!("karde-invalid-profile-{}.json", std::process::id()));
    let log = golden("w3c.log");
    let mut invalid: serde_json::Value =
        serde_json::from_slice(&std::fs::read(golden("w3c.schema.json")).unwrap()).unwrap();
    invalid["schemas"][0]["parser"]["delimiter"] = serde_json::json!("||");
    for (profile, diagnostic) in [
        ("{".to_string(), "EOF while parsing an object"),
        (invalid.to_string(), "delimiter"),
    ] {
        std::fs::write(&path, profile).unwrap();
        let out = karde(
            &[
                "parse",
                log.to_str().unwrap(),
                "--profile",
                path.to_str().unwrap(),
            ],
            b"",
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let message = text(&out.stderr);
        assert!(message.contains(path.file_name().unwrap().to_str().unwrap()));
        assert!(message.contains(diagnostic), "{message}");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn corrupt_compressed_input_fails_without_emitting_events() {
    let out = karde(&["parse", "-"], &[0x1f, 0x8b, 8, 0, 1, 2]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(text(&out.stderr).starts_with("karde: "));
}

#[test]
fn unsupported_mysql_export_explains_the_multiline_limitation() {
    let schema = golden("mysql-slow.schema.json");
    let export = karde(
        &["export", schema.to_str().unwrap(), "--format", "regex"],
        b"",
    );
    assert_eq!(export.status.code(), Some(1));
    assert!(export.stdout.is_empty());
    assert!(text(&export.stderr).contains("MySQL slow-query records span multiple lines"));
}

#[test]
fn end_of_options_allows_a_dash_prefixed_input_path() {
    let dir = std::env::temp_dir().join(format!("karde-dash-path-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(golden("logfmt.log"), dir.join("--service.log")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args([
            "parse",
            "--schema",
            "./--schema.json",
            "--",
            "--service.log",
        ])
        .current_dir(&dir)
        .output()
        .unwrap();
    let schema = std::fs::read(dir.join("--schema.json"));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!output.stdout.is_empty());
    assert!(schema.is_ok());
}

#[test]
fn tail_rejects_stdin_while_the_pipe_is_still_open() {
    let child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["tail", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = wait_for_test_child(child);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("only uncompressed regular files"));
}

#[test]
fn tail_by_name_marks_rotation_and_truncation() {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::channel;

    let dir = std::env::temp_dir().join(format!("karde-tail-name-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("app.log");
    let rotated = dir.join("app.log.1");
    std::fs::write(&path, "first generation line\nunfinished old line").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .arg("tail")
        .arg(&path)
        .arg("--follow-name")
        .arg("--profile")
        .arg(golden("logfmt.schema.json"))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (send, receive) = channel();
    let stdout = child.stdout.take().unwrap();
    let worker = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let changes = (|| -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error>> {
        let next = || -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let line = receive.recv_timeout(Duration::from_secs(8))??;
            Ok(serde_json::from_str(&line)?)
        };
        let first = next()?;
        std::fs::rename(&path, &rotated)?;
        std::fs::File::create(&path)?;
        let unfinished = next()?;
        std::fs::write(&path, "replacement generation line\n")?;
        let replacement = next()?;
        std::fs::write(&path, "short\n")?;
        Ok(vec![first, unfinished, replacement, next()?])
    })();
    let _ = child.kill();
    child.wait().unwrap();
    drop(receive);
    worker.join().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let events = changes.unwrap();
    for (event, (generation, line, offset, raw)) in events.iter().zip([
        (0, 1, 0, "first generation line"),
        (0, 2, 22, "unfinished old line"),
        (1, 1, 0, "replacement generation line"),
        (2, 1, 0, "short"),
    ]) {
        assert_eq!(event["generation"], generation);
        assert_eq!(event["line"], line);
        assert_eq!(event["offset"], offset);
        assert_eq!(event["raw"], raw);
    }
}

#[test]
fn live_profile_writes_a_pretty_json_record_before_stdin_closes() {
    pretty_json_before_stdin_closes("");
    pretty_json_before_stdin_closes("{\n  broken\n}\n");
}

fn pretty_json_before_stdin_closes(prefix: &str) {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc::channel;

    let mut child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["parse", "-", "--profile"])
        .arg(golden("jsonl.schema.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let (send, receive) = channel();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    // The first golden record, one key per line.
    let record = std::fs::read(golden("jsonl.log")).unwrap();
    let record = record.split(|&b| b == b'\n').next().unwrap();
    let record: serde_json::Value = serde_json::from_slice(record).unwrap();
    let record = serde_json::to_string_pretty(&record).unwrap();
    let read = || receive.recv_timeout(Duration::from_secs(8));
    let events = (|| {
        writeln!(stdin, "{prefix}{record}").unwrap();
        stdin.flush().unwrap();
        let raw = prefix
            .lines()
            .map(|_| read())
            .collect::<Result<Vec<_>, _>>()?;
        let first = read()?;
        writeln!(stdin, "{record}").unwrap();
        stdin.flush().unwrap();
        Ok::<_, std::sync::mpsc::RecvTimeoutError>((raw, [first, read()?]))
    })();
    let _ = child.kill();
    child.wait().unwrap();
    let (raw, events) = events.unwrap();
    let lines = record.lines().count();
    for (event, raw) in raw.into_iter().zip(prefix.lines()) {
        let event: serde_json::Value = serde_json::from_str(&event).unwrap();
        assert_eq!(event["raw"], raw);
    }
    let start = 1 + prefix.lines().count();
    for (event, line) in events.into_iter().zip([start, start + lines]) {
        let event: serde_json::Value = serde_json::from_str(&event).unwrap();
        assert_eq!(event["line"], line);
        assert!(event.get("raw").is_none(), "{event}");
    }
}

#[test]
fn live_profile_writes_events_before_stdin_closes() {
    let first = first_live_event(
        b"ts=2026-03-04T11:00:00Z level=info msg=first\nts=2026-03-04T11:01:00Z level=info msg=second\n",
    );
    let event: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(event["fields"]["msg"], "first");
}

#[test]
fn live_profile_writes_short_lines_before_stdin_closes() {
    for line in ["msg=x", "msg=é", " \t"] {
        let first = first_live_event(format!("{line}\n").as_bytes());
        let event: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(event["raw"], line);
    }
}

#[test]
fn short_non_utf8_lines_arrive_before_stdin_closes() {
    let latin: serde_json::Value = serde_json::from_str(&first_live_event(b"caf\xe9\n")).unwrap();
    assert_eq!(latin["raw"], "café");
    assert_eq!(latin["len"], 4);
    let invalid: serde_json::Value = serde_json::from_str(&first_live_event(b"\x80\n")).unwrap();
    assert_eq!(invalid["raw_hex"], "80");
    assert_eq!(invalid["len"], 1);
}

fn first_live_event(bytes: &[u8]) -> String {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::channel;

    let profile = golden("logfmt.schema.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["parse", "-", "--profile", profile.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (send, receive) = channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        send.send(line).unwrap();
    });
    input.write_all(bytes).unwrap();
    let first = receive.recv_timeout(Duration::from_secs(5));
    drop(input);
    let status = child.wait().unwrap();
    reader.join().unwrap();
    assert!(status.success());
    first.expect("the first event should arrive while stdin is open")
}

#[cfg(unix)]
#[test]
fn params_rejects_a_fifo_without_waiting_for_a_writer() {
    let path = std::env::temp_dir().join(format!("karde-params-{}.fifo", std::process::id()));
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .arg("parse")
        .arg(&path)
        .arg("--params")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = wait_for_test_child(child);
    std::fs::remove_file(path).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("--params needs a regular file"));
}

#[cfg(unix)]
#[test]
fn parameter_replay_reads_a_profile_pipe_once() {
    let dir = std::env::temp_dir().join(format!("karde-params-profile-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pipe = dir.join("profile");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let source = dir.join("data.log");
    std::fs::write(
        &source,
        concat!(
            "ts=2026-03-04T11:00:00Z level=info msg=\"received job 15\"\n",
            "ts=2026-03-04T11:01:00Z level=info msg=\"received job 16\"\n"
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .arg("parse")
        .arg(&source)
        .args(["--params", "--profile"])
        .arg(&pipe)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let writer = std::thread::spawn(move || {
        let profile = std::fs::read(golden("logfmt.schema.json")).unwrap();
        std::fs::write(pipe, profile).unwrap();
    });
    let output = wait_for_test_child(child);
    assert!(output.status.success(), "{}", text(&output.stderr));
    writer.join().unwrap();
    let first = text(&output.stdout).lines().next().unwrap();
    let event: serde_json::Value = serde_json::from_str(first).unwrap();
    assert_eq!(event["params"][0]["value"], "15");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_failed_schema_write_keeps_the_previous_profile() {
    let dir = std::env::temp_dir().join(format!("karde-schema-limit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("profile.json");
    let previous = "previous profile\n".repeat(200);
    std::fs::write(&schema, &previous).unwrap();
    // A file size limit of one block makes writing the schema fail.
    let output = Command::new("sh")
        .arg("-c")
        .arg("trap '' XFSZ; ulimit -f 1; exec \"$0\" parse \"$1\" --schema \"$2\" >/dev/null")
        .arg(env!("CARGO_BIN_EXE_karde"))
        .arg(golden("logfmt.log"))
        .arg(&schema)
        .output()
        .unwrap();
    let kept = std::fs::read_to_string(&schema).unwrap();
    let files = std::fs::read_dir(&dir).unwrap().count();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
    assert_eq!(kept, previous);
    assert_eq!(files, 1, "temporary file left behind");
}

#[test]
fn deeply_nested_profiles_round_trip_up_to_a_limit() {
    let dir = std::env::temp_dir().join(format!("karde-deep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("profile.json");
    let schema = schema.to_str().unwrap();
    // The deepest object serde_json reads by default.
    let log = format!("{}1{}\n", "{\"x\":".repeat(127), "}".repeat(127));
    let first = karde(&["parse", "-", "--schema", schema], log.as_bytes());
    let again = karde(&["parse", "-", "--profile", schema], log.as_bytes());
    // Just inside the limit: read without recursion limit, even on a small main thread stack.
    let inside = format!(
        "{{\"version\":1,\"schemas\":{}{}}}",
        "[".repeat(268),
        "]".repeat(268)
    );
    std::fs::write(schema, inside).unwrap();
    let deep = karde(&["parse", "-", "--profile", schema], log.as_bytes());
    assert_eq!(deep.status.code(), Some(1), "{}", text(&deep.stderr));
    std::fs::write(schema, "[".repeat(100_000)).unwrap();
    let hostile = karde(&["parse", "-", "--profile", schema], log.as_bytes());
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(again.status.code(), Some(0), "{}", text(&again.stderr));
    assert_eq!(first.stdout, again.stdout);
    assert_eq!(hostile.status.code(), Some(1));
    assert!(text(&hostile.stderr).contains("nested deeper"));
}

#[test]
fn schema_output_cannot_overwrite_the_input_log() {
    let dir = std::env::temp_dir().join(format!("karde-schema-alias-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.log");
    let linked = dir.join("hard-linked.json");
    let data = b"a=1 b=x\na=2 b=y\n";
    std::fs::write(&input, data).unwrap();
    std::fs::hard_link(&input, &linked).unwrap();

    let mut aliases = vec![dir.join(".").join("input.log"), linked];
    #[cfg(unix)]
    {
        let symlink = dir.join("symbolic.json");
        std::os::unix::fs::symlink(&input, &symlink).unwrap();
        aliases.push(symlink);
    }
    for alias in aliases.drain(..) {
        for command in ["parse", "inspect"] {
            let output = karde(
                &[
                    command,
                    input.to_str().unwrap(),
                    "--schema",
                    alias.to_str().unwrap(),
                ],
                b"",
            );
            assert_eq!(output.status.code(), Some(1));
            assert!(text(&output.stderr).contains("--schema points to the input log"));
            assert_eq!(std::fs::read(&input).unwrap(), data);
        }
    }

    let output = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["parse", "-", "--schema"])
        .arg(&input)
        .stdin(std::fs::File::open(&input).unwrap())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("--schema points to the input log"));
    assert_eq!(std::fs::read(&input).unwrap(), data);

    let schema = dir.join("schema.json");
    std::fs::write(&schema, "irrelevant old schema".repeat(1000)).unwrap();
    let output = karde(
        &[
            "parse",
            input.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(schema).unwrap()).unwrap();
    assert_eq!(json["version"], 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn raw_only_sidecar_round_trips_as_a_profile() {
    let path = std::env::temp_dir().join(format!("karde-raw-profile-{}.json", std::process::id()));
    let sidecar = path.to_str().unwrap();
    let log = b"The sky is blue.\nHere is another sentence.\n";
    let first = karde(&["parse", "-", "--schema", sidecar], log);
    let replay = karde(&["parse", "-", "--profile", sidecar], log);
    let export = karde(&["export", sidecar, "--format", "regex"], b"");
    let inspected = karde(&["inspect", "-", "--profile", sidecar, "--explain"], b"");
    std::fs::remove_file(path).unwrap();
    assert!(first.status.success() && replay.status.success());
    assert_eq!(first.stdout, replay.stdout);
    assert_eq!(export.status.code(), Some(1));
    assert!(text(&export.stderr).contains("no schema to export"));
    assert!(text(&inspected.stdout).contains("taken from the profile"));
}

#[test]
fn inspect_empty_input_explains_the_missing_sample() {
    let out = karde(&["inspect", "-", "--explain"], b"");
    assert!(out.status.success());
    let summary = text(&out.stdout);
    assert!(summary.contains("no sample lines available for format scoring"));
    assert!(!summary.contains("taken from the profile"));
}

#[test]
fn adjacent_unrelated_timestamps_stay_separate() {
    let out = karde(
        &["parse", "-"],
        br#"{"birth_date":"1990-03-04","job_start":"08:15:00Z"}"#,
    );
    assert!(out.status.success());
    let event: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(event["normalized"]["birth_date"]["value"], "1990-03-04");
    assert_eq!(event["normalized"]["job_start"]["value"], "08:15:00Z");
}

#[test]
#[cfg(target_os = "linux")]
fn native_paths_work_for_inputs_profiles_and_sidecars() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = std::env::temp_dir().join(format!("karde-native-paths-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join(OsStr::from_bytes(b"input-\xff.log"));
    let profile = dir.join(OsStr::from_bytes(b"profile-\xfe.json"));
    let schema = dir.join(OsStr::from_bytes(b"schema-\xfd.json"));
    std::fs::copy(golden("logfmt.log"), &input).unwrap();
    std::fs::copy(golden("logfmt.schema.json"), &profile).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_karde"))
        .arg("parse")
        .arg(&input)
        .arg("--profile")
        .arg(&profile)
        .arg("--schema")
        .arg(&schema)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(
        output.stdout,
        karde(&["parse", golden("logfmt.log").to_str().unwrap()], b"").stdout
    );
    let schema_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&schema).unwrap()).unwrap();
    assert_eq!(schema_json["schemas"][0]["format"], "logfmt");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn schema_sidecar_is_a_profile_for_the_next_run() {
    let dir = std::env::temp_dir().join(format!("karde cli ü {}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("schema.json");
    let log = golden("text.log");
    let first = karde(
        &[
            "parse",
            log.to_str().unwrap(),
            "--schema",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert!(first.status.success(), "{}", text(&first.stderr));
    let again = karde(
        &[
            "parse",
            log.to_str().unwrap(),
            "--profile",
            schema.to_str().unwrap(),
        ],
        b"",
    );
    assert!(again.status.success());
    let structured = |o: &Output| text(&o.stdout).matches("\"schema\":0").count();
    assert_eq!(structured(&first), structured(&again));
    let regex = karde(
        &["export", schema.to_str().unwrap(), "--format", "regex"],
        b"",
    );
    assert!(regex.status.success() && regex.stdout.starts_with(b"^"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn raw_bytes_stay_raw_and_inspect_summarizes() {
    assert_eq!(inspection_format(b""), serde_json::Value::Null);
    let out = karde(&["inspect", "-"], b"\xff\xfe\x00garbage\x80\n\x01\x02\n");
    assert!(out.status.success());
    assert!(text(&out.stdout).contains("not detected"));
}

fn inspection_format(input: &[u8]) -> serde_json::Value {
    let output = karde(&["inspect", "--json", "-"], input);
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    report.get("format").unwrap().clone()
}

#[test]
fn a_mixed_file_is_reported_as_mixed() {
    // Two JSON lines among unstructured ones (#336): no `jsonl … 0% fit` as the file's format.
    let log = b"{\"ts\":\"2026-12-01T09:47:07Z\",\"msg\":\"hello\"}\n\
plain text line without structure\nrandom garbage 123\nkey=value other=thing\n\
another free line\n{\"ts\":\"2026-12-01T09:47:11Z\",\"msg\":\"x\"}\n";
    let out = karde(&["inspect", "-"], log);
    let summary = text(&out.stdout);
    assert!(
        summary.contains("format:  mixed, no format fits most lines"),
        "{summary}"
    );
    assert_eq!(inspection_format(log), "mixed");
    // Each schema is checked on its own lines (#343), not on the other formats' lines.
    assert!(
        summary.contains("schema 0: jsonl (confidence 1.00)"),
        "{summary}"
    );
    assert!(!summary.contains("held-out"), "{summary}");
    // A file in one format keeps its summary.
    let out = karde(&["inspect", golden("jsonl.log").to_str().unwrap()], b"");
    assert!(text(&out.stdout).contains("format:  jsonl"));
}

#[test]
fn a_banner_does_not_make_a_clean_file_mixed() {
    // 8 banner lines and 20 entries (#445): the entries are the format, the banner stays raw.
    let mut log = String::from(
        "=====\nLog has been started by user\nLogging level: [4 (AboveNormal)]\nMachineName: [HOST], CPU: [12]\nProcess: [64 bit], PID: [1]\nCulture: [de-DE]\nModule: [x.dll]. File version: [13.0.1]\nProcess start time: [28.04.2026 17:15:54], mode: [Workstation]\n",
    );
    for i in 1..=20 {
        log += &format!(
            "[28.04.2026 17:15:{i:02}.100]    <0{}>    Info (3)    Execute command {i}\n",
            i % 9
        );
    }
    let out = karde(&["inspect", "-"], log.as_bytes());
    let summary = text(&out.stdout);
    assert!(summary.contains("format:  text"), "{summary}");
    assert_eq!(inspection_format(log.as_bytes()), "text");
    assert!(summary.contains("covers 71% of the lines"), "{summary}");
    assert!(!summary.contains("mixed"), "{summary}");
}

#[test]
fn one_letter_levels_and_a_bracketed_thread_are_named() {
    // Reddoxx-style `D [144] Component message` (#443).
    let log = "2026-12-09 00:00:00.755 +01:00 D [144] Spamfinder   Remove expired recipients\n\
2026-12-09 00:00:09.803 +01:00 I [79] SystemManager   Start selftest\n\
2026-12-09 00:00:09.804 +01:00 W [146] SystemManager   Starting process /usr/bin/x ...\n\
2026-12-09 00:00:11.041 +01:00 E [146] SystemManager   Process with id=756140 failed\n\
2026-12-09 00:00:11.312 +01:00 D [116] Spamfinder   Next run scheduled\n";
    let out = karde(&["inspect", "-"], log.as_bytes());
    let summary = text(&out.stdout);
    assert!(
        summary.contains("level      no        1.00        level"),
        "{summary}"
    );
    assert!(
        summary.contains("int        no        1.00        thread"),
        "{summary}"
    );
    // A container log's `F` tag stays no level (#408).
    let cri = "2026-12-09T00:00:00.1Z stdout F hello world\n2026-12-09T00:00:01.1Z stdout F second line here\n\
2026-12-09T00:00:02.1Z stdout F third one\n";
    let out = karde(&["inspect", "-"], cri.as_bytes());
    assert!(
        !text(&out.stdout).contains("level"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn export_selects_a_schema_by_its_event_id() {
    let read = |name| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(golden(name)).unwrap()).unwrap()
    };
    let mut profile = read("access.schema.json");
    profile["schemas"]
        .as_array_mut()
        .unwrap()
        .push(read("syslog3164.schema.json")["schemas"][0].clone());
    let path = std::env::temp_dir().join(format!("karde-export-{}.json", std::process::id()));
    std::fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
    let args = ["export", path.to_str().unwrap(), "--format", "regex"];
    let run = |extra: &[&str]| karde(&[args.as_slice(), extra].concat(), b"");
    let first = run(&[]);
    let second = run(&["--schema-id", "1"]);
    assert!(first.status.success() && second.status.success());
    assert_eq!(first.stdout, run(&["--schema-id", "0"]).stdout);
    assert_eq!(
        second.stdout,
        karde(
            &[
                "export",
                golden("syslog3164.schema.json").to_str().unwrap(),
                "--format",
                "regex"
            ],
            b"",
        )
        .stdout
    );
    assert!(text(&second.stderr).contains("exports schema 1 of 2"));
    let invalid = run(&["--schema-id", "2"]);
    assert_eq!(invalid.status.code(), Some(1));
    assert!(invalid.stdout.is_empty());
    assert!(text(&invalid.stderr).contains("valid IDs are 0 through 1"));
    for extra in [
        &["--schema-id", "-1"][..],
        &["--schema-id"],
        &["--schema-id", "0", "--schema-id", "1"],
    ] {
        assert_eq!(run(extra).status.code(), Some(2));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn export_handles_a_closed_stdout() {
    let profile = golden("text.schema.json");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["export", profile.to_str().unwrap(), "--format", "regex"])
        .stdout(writer)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
}

#[test]
fn closed_stdout_is_not_an_error() {
    // An interrupted stream writes no schema (#97): its templates would be incomplete.
    let schema = std::env::temp_dir().join(format!("karde closed {}.json", std::process::id()));
    let mut data = Vec::new();
    for i in 0..200_000 {
        data.extend(format!("ts=2026-11-24T20:01:01Z level=info n={i}\n").bytes());
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["parse", "-", "--schema", schema.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let mut first = [0u8; 100];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut first)
        .unwrap();
    drop(child.stdout.take());
    let status = child.wait().unwrap();
    writer.join().unwrap();
    let mut err = String::new();
    child.stderr.unwrap().read_to_string(&mut err).unwrap();
    assert!(status.success(), "{status:?} {err}");
    assert!(!schema.exists());
}

#[test]
fn params_rebuild_the_message_from_the_final_template() {
    let dir = std::env::temp_dir().join(format!("karde params {}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("schema.json");
    let mut checked = 0;
    for name in ["text.log", "jsonl.log", "syslog3164.log", "multiline.log"] {
        let log = golden(name);
        let out = karde(
            &[
                "parse",
                log.to_str().unwrap(),
                "--params",
                "--schema",
                schema.to_str().unwrap(),
            ],
            b"",
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&schema).unwrap()).unwrap();
        let schemas = doc["schemas"].as_array().unwrap();
        for line in text(&out.stdout).lines() {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            let Some(t) = event["template"].as_u64() else {
                continue;
            };
            let field = schemas[event["schema"].as_u64().unwrap() as usize]["message"]
                .as_str()
                .unwrap();
            let message = event["fields"][field].as_str().unwrap();
            let params = event["params"]
                .as_array()
                .expect("params of a templated event");
            // Literals and parameter values in template order give the message back.
            let mut values = params.iter();
            let mut rebuilt = String::new();
            for token in doc["templates"][t as usize]["template"]
                .as_str()
                .unwrap()
                .split("<*>")
                .enumerate()
            {
                if token.0 > 0 {
                    let p = values.next().unwrap();
                    let (offset, len) = (
                        p["offset"].as_u64().unwrap() as usize,
                        p["len"].as_u64().unwrap() as usize,
                    );
                    assert_eq!(&message[offset..offset + len], p["value"].as_str().unwrap());
                    rebuilt += p["value"].as_str().unwrap();
                }
                rebuilt += token.1;
            }
            assert!(values.next().is_none(), "{line}");
            let ws = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(ws(&rebuilt), ws(message), "{line}");
            checked += 1;
        }
    }
    assert!(checked > 20, "{checked}");
    // stdin cannot be read twice.
    let out = karde(&["parse", "-", "--params"], b"");
    assert_eq!(out.status.code(), Some(1));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The edit and the second file of `docs/veeam-quickstart.md` (#400).
#[test]
fn veeam_quickstart_reuses_an_edited_profile() {
    let profile =
        std::env::temp_dir().join(format!("karde-quickstart-{}.json", std::process::id()));
    let path = profile.to_str().unwrap();
    let sample = golden("veeam.log");
    let saved = karde(&["parse", sample.to_str().unwrap(), "--schema", path], b"");
    assert!(saved.status.success());
    let edited = std::fs::read_to_string(&profile).unwrap().replace(
        r#""name": "field_1","#,
        r#""name": "timestamp", "source": "field_1","#,
    );
    std::fs::write(&profile, edited).unwrap();
    let next = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/veeam-next.log");
    let output = karde(&["parse", next.to_str().unwrap(), "--profile", path], b"");
    std::fs::remove_file(&profile).unwrap();
    let lines: Vec<&str> = text(&output.stdout).lines().collect();
    assert_eq!(lines.len(), 4);
    let documented = include_str!("../docs/veeam-quickstart.md");
    for line in [lines[0], lines[3]] {
        assert!(documented.contains(line), "not in the quickstart: {line}");
    }
}

/// Raw reasons with a saved profile (#398): counts add up and no line content is shown.
#[test]
fn explain_with_a_profile_says_why_lines_stayed_raw() {
    let profile = std::env::temp_dir().join(format!("karde-reasons-{}.json", std::process::id()));
    let path = profile.to_str().unwrap();
    let saved = karde(
        &["parse", "-", "--schema", path],
        b"{\"a\":1,\"b\":\"x\"}\n{\"a\":2,\"b\":\"y\"}\n",
    );
    assert!(saved.status.success());
    let output = karde(
        &["inspect", "-", "--profile", path, "--explain"],
        br#"{"a":4,"b":"w"}
{"a":{"secret":1},"b":"w"}
{"b":"only"}
free text
more text
"#,
    );
    std::fs::remove_file(&profile).unwrap();
    let report = text(&output.stdout);
    assert!(report.contains("(1 structured, 4 raw)"), "{report}");
    for expected in [
        "1 × value does not match the type of a (line 2)",
        "1 × required field a is missing (line 3)",
        "2 × not recognized by the parser (line 4, 5)",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    assert!(!report.contains("secret"), "{report}");
}

#[test]
fn inspect_explains_rejected_text_headers() {
    let data = "[worker] action\nunrelated\n".repeat(2) + &"[worker] action\n".repeat(16);
    let out = karde(&["inspect", "-", "--explain"], data.as_bytes());
    assert!(out.status.success());
    let summary = String::from_utf8(out.stdout).unwrap();
    assert!(
        summary.contains("rejected text header: 80.00% fit on 10 held-out lines"),
        "{summary}"
    );
    assert!(summary.contains("all lines kept raw"));
    assert!(!summary.contains("why these fields"));
}

#[test]
fn quick_inspect_shows_sample_evidence_without_event_totals() {
    let data = b"{\"message\":\"started\"}\n{\"message\":\"done\"}\n";
    let out = karde(&["inspect", "-", "--quick", "--explain"], data);
    assert!(out.status.success());
    let summary = text(&out.stdout);
    for expected in [
        "2 sampled lines",
        "schema 0: jsonl",
        "sample confidence",
        "message",
        "why these fields",
    ] {
        assert!(summary.contains(expected), "{summary}");
    }
    for absent in ["lines:   ", "templates:", "why lines stayed raw"] {
        assert!(!summary.contains(absent), "{summary}");
    }
    let empty = karde(&["inspect", "-", "--quick"], b"");
    assert!(empty.status.success());
    assert!(text(&empty.stdout).contains("not detected in sample"));
    for args in [
        &["inspect", "-", "--quick", "--profile", "missing"][..],
        &["parse", "-", "--quick"],
    ] {
        assert_eq!(karde(args, b"").status.code(), Some(2));
    }
}

#[test]
fn quick_inspect_finishes_before_the_pipe_closes() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["inspect", "-", "--quick"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(&b"a=42\n".repeat(karde::sample::SAMPLE_LINES))
        .unwrap();
    let output = wait_for_test_child(child);
    drop(pipe);
    assert!(output.status.success());
    assert!(text(&output.stdout).contains("10000 sampled lines"));
}

#[test]
fn quick_inspect_samples_later_regions_only_when_seekable() {
    let path = std::env::temp_dir().join(format!("karde-quick-{}.log", std::process::id()));
    let data = "a=42 c=7\n".repeat(15000) + &"{\"b\":42}\n".repeat(5000);
    std::fs::write(&path, &data).unwrap();
    let regular = karde(&["inspect", path.to_str().unwrap(), "--quick"], b"");
    std::fs::remove_file(path).unwrap();
    assert!(regular.status.success());
    let summary = text(&regular.stdout);
    assert!(
        summary.contains("logfmt") && summary.contains("jsonl"),
        "{summary}"
    );

    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(data.as_bytes()).unwrap();
    let compressed = karde(&["inspect", "-", "--quick"], &gzip.finish().unwrap());
    assert!(compressed.status.success());
    let summary = text(&compressed.stdout);
    assert!(summary.contains("gzip") && summary.contains("10000 from start"));
    assert!(summary.contains("logfmt") && !summary.contains("jsonl"));
}

#[test]
fn validate_reports_drift_without_disclosing_values() {
    let path = std::env::temp_dir().join(format!("karde-validate-{}.json", std::process::id()));
    let profile = path.to_str().unwrap();
    let data = b"{\"id\":1,\"note\":\"ok\"}\n{\"id\":2}\n";
    assert!(
        karde(&["parse", "-", "--schema", profile], data)
            .status
            .success()
    );
    let check = |data: &[u8], code| {
        let out = karde(&["validate", "-", "--profile", profile], data);
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert!(!text(&out.stdout).contains("PRIVATE"));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let unchanged = check(data, 0);
    assert_eq!(unchanged["fits"], true);
    assert_eq!(unchanged["fit"], 1.0);
    assert_eq!(unchanged["optional_omissions"]["count"], 1);
    assert_eq!(unchanged["optional_omissions"]["first"][0]["field"], "note");

    let drift = check(b"{\"id\":1}\r\n{\"id\":2,\"new\":\"PRIVATE\",\"other\":3}\n{\"note\":\"PRIVATE\"}\n{\"id\":true}\n", 3);
    assert_eq!(drift["fit"], 0.25);
    assert_eq!(drift["structured"], 2);
    assert_eq!(drift["with_extra"], 1);
    assert_eq!(drift["extra_keys"]["count"], 2);
    assert_eq!(drift["extra_keys"]["first"][0]["offset"], 10);
    assert_eq!(drift["extra_keys"]["first"][0]["line"], 2);
    let reasons = &drift["raw_reasons"];
    assert_eq!(reasons["missing_required"]["first"][0]["field"], "id");
    assert_eq!(reasons["type_mismatch"]["count"], 1);

    let incompatible = check(b"PRIVATE\nPRIVATE\n", 3);
    assert_eq!(incompatible["raw"], 2);
    assert_eq!(incompatible["raw_reasons"]["unrecognized"]["count"], 2);
    assert!(check(b"", 3)["fit"].is_null());

    let mut late = "{\"id\":1}\n".repeat(10001);
    let offset = late.len();
    for i in 0..50 {
        late.push_str(&format!("{{\"id\":1,\"{}-{i}\":true}}\n", "ä".repeat(100)));
    }
    let report = check(late.as_bytes(), 3);
    assert_eq!(report["extra_keys"]["count"], 50);
    let first = report["extra_keys"]["first"].as_array().unwrap();
    assert_eq!(first.len(), 5);
    assert_eq!(first[0]["line"], 10002);
    assert_eq!(first[0]["offset"], offset);
    assert_eq!(first[0]["truncated"], true);
    assert_eq!(first[0]["field"].as_str().unwrap().chars().count(), 80);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn validate_tracks_known_layout_changes_and_separates_errors() {
    let path =
        std::env::temp_dir().join(format!("karde-validate-mixed-{}.json", std::process::id()));
    let profile = path.to_str().unwrap();
    let data = b"{\"id\":1}\na=1 b=2\n{\"id\":2}\na=2 b=3\n{\"id\":3}\na=3 b=4\n";
    assert!(
        karde(&["parse", "-", "--schema", profile], data)
            .status
            .success()
    );
    let out = karde(&["validate", "-", "--profile", profile], data);
    assert!(out.status.success(), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["schema_counts"], serde_json::json!([3, 3]));
    assert_eq!(report["transitions"]["count"], 5);
    assert_eq!(
        report["transitions"]["first"][0],
        serde_json::json!({"line":2,"offset":9,"from":0,"to":1})
    );
    std::fs::remove_file(&path).unwrap();
    let missing = karde(&["validate", "-", "--profile", profile], b"");
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert_eq!(karde(&["validate", "-"], b"").status.code(), Some(2));
}

#[test]
fn suggested_veeam_profile_round_trips_values_normalization_and_exports() {
    let source = golden("veeam.schema.json");
    let source = source.to_str().unwrap();
    let original = std::fs::read(source).unwrap();
    let out = karde(&["suggest", source], b"");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read(source).unwrap(), original);
    let path = std::env::temp_dir().join(format!("karde-suggest-{}.json", std::process::id()));
    std::fs::write(&path, &out.stdout).unwrap();
    let profile = path.to_str().unwrap();
    assert_eq!(karde(&["suggest", profile], b"").stdout, out.stdout);
    let data = include_bytes!("../docs/veeam-next.log");
    let parse = |file: &str| {
        let out = karde(&["parse", "-", "--profile", file], data);
        assert!(out.status.success());
        text(&out.stdout)
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let original = parse(source);
    let aliased = parse(profile);
    assert_eq!(original.len(), 4);
    assert_eq!(aliased.len(), original.len());
    assert!(original[3]["raw"].is_string());
    assert_eq!(original[3], aliased[3]);
    for (before, after) in original.iter().zip(&aliased).take(3) {
        assert_eq!(after["schema"], 0);
        assert_eq!(before["schema"], after["schema"]);
        for (src, dest) in [
            ("field_1", "timestamp"),
            ("field_2", "thread"),
            ("field_3", "level"),
            ("message", "message"),
        ] {
            assert!(after["fields"][dest].is_string());
            assert_eq!(before["fields"][src], after["fields"][dest]);
            assert_eq!(before["normalized"][src], after["normalized"][dest]);
        }
    }
    let export = karde(&["export", profile, "--format", "regex"], b"");
    assert!(export.status.success());
    assert!(text(&export.stderr).contains("Apply profile source corrections"));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn suggestions_leave_ambiguous_and_corrected_fields_alone() {
    use serde_json::{Value, json};
    let mut doc: Value =
        serde_json::from_slice(&std::fs::read(golden("veeam.schema.json")).unwrap()).unwrap();
    let base = doc["schemas"][0].clone();
    let mut cases = Vec::new();
    for (pointer, value) in [
        ("/fields/0/semantic/confidence", json!(0.5)),
        ("/fields/0/type_confidence", json!(0.8)),
        ("/fields/0/extraction", json!(0.8)),
        ("/fields/0/name", json!("custom")),
        ("/fields/1/name", json!("timestamp")),
        ("/fields/1/type", json!("timestamp")),
        ("/fields/1/semantic/meaning", json!("timestamp")),
        ("/message", json!("field_1")),
    ] {
        let mut schema = base.clone();
        *schema.pointer_mut(pointer).unwrap() = value;
        cases.push(schema);
    }
    for source in [json!("field_1"), json!(["field_1", "field_2"])] {
        let mut schema = base.clone();
        schema["fields"][1]["source"] = source;
        cases.push(schema);
    }
    let mut corrected = base.clone();
    corrected["fields"][0]["source"] = json!("field_2");
    cases.push(corrected);
    doc["schemas"] = json!(cases);
    doc["extension"] = json!({"retained":true});
    let path =
        std::env::temp_dir().join(format!("karde-suggest-cases-{}.json", std::process::id()));
    std::fs::write(&path, doc.to_string()).unwrap();
    let out = karde(&["suggest", path.to_str().unwrap()], b"");
    std::fs::remove_file(path).unwrap();
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["extension"], doc["extension"]);
    for (i, schema) in cases.iter().enumerate() {
        assert_eq!(
            result["schemas"][i]["fields"][0], schema["fields"][0],
            "case {i}"
        );
    }
}

#[test]
fn no_templates_preserves_events_and_writes_a_reusable_profile() {
    use serde_json::{Value, json};

    let dir = std::env::temp_dir().join(format!("karde-fields-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("profile.json");
    let path = schema.to_str().unwrap();
    for name in ["multiline.log", "logfmt.log"] {
        let log = golden(name);
        let file = log.to_str().unwrap();
        let normal = karde(&["parse", file], b"");
        let fields = karde(&["parse", file, "--no-templates", "--schema", path], b"");
        assert!(normal.status.success() && fields.status.success());
        assert!(fields.stderr.is_empty());
        let doc: Value = serde_json::from_slice(&std::fs::read(&schema).unwrap()).unwrap();
        assert_eq!(doc["templates"], json!([]));
        let records = |out: &Output| {
            text(&out.stdout)
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        let mut expected = records(&normal);
        assert!(expected.iter().any(|e| e.get("template").is_some()));
        for event in &mut expected {
            event.as_object_mut().unwrap().remove("template");
        }
        assert_eq!(records(&fields), expected);
        let data = std::fs::read(&log).unwrap();
        let replay = karde(&["parse", "-", "--profile", path, "--no-templates"], &data);
        assert!(replay.status.success());
        assert_eq!(replay.stdout, fields.stdout);
        let mined = karde(&["parse", "-", "--profile", path], &data);
        assert!(mined.status.success());
        assert_eq!(mined.stdout, normal.stdout);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn full_inspection_saves_the_same_schema_as_parse() {
    let dir = std::env::temp_dir().join(format!("karde-inspect-schema-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("profile.json");
    let path = schema.to_str().unwrap();
    let input = std::fs::read(golden("logfmt.log")).unwrap();
    let profile = golden("logfmt.schema.json");
    let quick = karde(&["inspect", "-", "--quick", "--schema", path], &input);
    assert_eq!(quick.status.code(), Some(2));
    assert!(!schema.exists());

    for options in [vec![], vec!["--profile", profile.to_str().unwrap()]] {
        let run = |args: Vec<&str>| {
            let args: Vec<_> = args.into_iter().chain(options.iter().copied()).collect();
            let output = karde(&args, &input);
            assert!(output.status.success(), "{}", text(&output.stderr));
            output.stdout
        };
        run(vec!["parse", "-", "--schema", path]);
        let expected = std::fs::read(&schema).unwrap();
        std::fs::remove_file(&schema).unwrap();
        let summary = run(vec!["inspect", "-", "--explain"]);
        assert_eq!(
            run(vec!["inspect", "-", "--explain", "--schema", path]),
            summary
        );
        assert_eq!(std::fs::read(&schema).unwrap(), expected);
        std::fs::remove_file(&schema).unwrap();
        let report = run(vec!["inspect", "-", "--json", "--schema", path]);
        let report: serde_json::Value = serde_json::from_slice(&report).unwrap();
        let profile: serde_json::Value = serde_json::from_slice(&expected).unwrap();
        assert_eq!(report["schemas"], profile["schemas"]);
        assert_eq!(
            report["templates"],
            profile["templates"].as_array().unwrap().len()
        );
        assert_eq!(std::fs::read(&schema).unwrap(), expected);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inspect_json_separates_sample_lines_from_event_counts() {
    use serde_json::{Value, json};

    let input = std::fs::read(golden("logfmt.log")).unwrap();
    let run = |args: &[&str]| -> Value {
        let out = karde(args, &input);
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let quick = run(&["inspect", "-", "--quick", "--json"]);
    assert_eq!(quick["report_version"], 1);
    assert_eq!(quick["mode"], "quick");
    assert_eq!(
        quick["sample"],
        json!({"lines": 13, "additional_lines": 0, "excluded": 0})
    );
    for key in [
        "events",
        "structured",
        "schema_counts",
        "raw",
        "templates",
        "unmined",
    ] {
        assert!(quick.get(key).is_none());
    }
    let full = run(&["inspect", "-", "--json"]);
    assert_eq!(full["report_version"], 1);
    assert_eq!(full["mode"], "full");
    assert_eq!(full["format"], "logfmt");
    assert!(quick.get("format").is_none());
    assert_eq!(full["from_profile"], false);
    assert_eq!(full["events"], 13);
    assert_eq!(full["structured"], 12);
    assert_eq!(full["schema_counts"], json!([12]));
    assert_eq!(full["raw"], 1);
    assert_eq!(full["templates"], 4);
    assert_eq!(full["unmined"], 0);
    assert!(full.get("sample").is_none());
    assert_eq!(full["schemas"], quick["schemas"]);
    let profile = golden("logfmt.schema.json");
    let replay = run(&[
        "inspect",
        "-",
        "--json",
        "--profile",
        profile.to_str().unwrap(),
    ]);
    assert_eq!(replay["from_profile"], true);
    assert_eq!(replay["events"], full["events"]);
    assert!(full.get("evidence").is_none());
    assert!(full.get("raw_reasons").is_none());
    assert_eq!(karde(&["parse", "-", "--json"], b"").status.code(), Some(2));
}

#[test]
fn json_explanation_distinguishes_discovery_and_raw_diagnostics() {
    use serde_json::{Value, json};

    let report = |options: &[&str], data: &[u8]| {
        let args = [&["inspect", "-", "--json", "--explain"][..], options].concat();
        let out = karde(&args, data);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(!text(&out.stdout).contains("private-value"));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let log = b"{\"msg\":\"private-value\",\"id\":1}\n".repeat(12);
    let quick = report(&["--quick"], &log);
    let full = report(&[], &log);
    assert_eq!(quick["evidence"], full["evidence"]);
    assert_eq!(full["evidence"]["scores"][0]["format"], "jsonl");
    assert_eq!(full["evidence"]["fields"][0]["present"], 12);
    assert_eq!(full["raw_reasons"], json!({}));
    assert!(quick.get("raw_reasons").is_none());

    let raw = b"private-value\n".repeat(9);
    let profile = golden("logfmt.schema.json");
    let replay = report(&["--profile", profile.to_str().unwrap()], &raw);
    assert!(replay.get("evidence").is_none());
    assert_eq!(
        replay["raw_reasons"]["unrecognized"],
        json!({
            "count": 9, "first_lines": [1, 2, 3, 4, 5]
        })
    );
    let mut noisy = b"unrelated\n[worker] action\n".repeat(2);
    noisy.extend(b"[worker] action\n".repeat(16));
    let rejected = report(&[], &noisy);
    assert_eq!(rejected["evidence"]["rejected_text"][0]["lines"], 10);
    assert_eq!(rejected["raw_reasons"]["no_schema"]["count"], 20);
}

#[test]
fn fixed_width_profile_round_trips_and_rejects_misaligned_rows() {
    use serde_json::{Value, json};

    let dir = std::env::temp_dir().join(format!("karde-widths-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let profile = dir.join("profile.json");
    let sidecar = dir.join("schema.json");
    let profile_path = profile.to_str().unwrap();
    let saved = sidecar.to_str().unwrap();
    let doc = json!({"version":1,"schemas":[{
        "format":"fixed_width","confidence":1,"message":"message",
        "parser":{"starts":[0,4,8],"names":["id","tag","body"]},
        "fields":[
            {"name":"id","type":"int","optional":false,"extraction":1,"type_confidence":1},
            {"name":"tag","type":"string","optional":true,"extraction":1,"type_confidence":1},
            {"name":"message","source":"body","type":"string","optional":false,"extraction":1,"type_confidence":1}
        ]
    }]});
    std::fs::write(&profile, doc.to_string()).unwrap();
    let data = "  10ok  job 100 done\n  11    job 200 done\n  12\n   é    split\n";
    let out = karde(
        &["parse", "-", "--profile", profile_path, "--schema", saved],
        data.as_bytes(),
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let events: Vec<Value> = text(&out.stdout)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["fields"]["tag"], "ok");
    assert_eq!(events[1]["fields"]["message"], "job 200 done");
    assert!(events[1]["fields"].get("tag").is_none());
    assert_eq!(events[1]["template"], 0);
    assert_eq!(events[2]["raw"], "  12");
    assert_eq!(events[3]["raw"], "   é    split");
    let replay = karde(&["parse", "-", "--profile", saved], data.as_bytes());
    assert_eq!(out.stdout, replay.stdout);
    let validation = karde(&["validate", "-", "--profile", saved], data.as_bytes());
    assert_eq!(validation.status.code(), Some(3));
    let report: Value = serde_json::from_slice(&validation.stdout).unwrap();
    assert_eq!(report["structured"], 2);
    assert_eq!(report["raw"], 2);
    for dialect in ["regex", "grok", "vrl"] {
        let output = karde(&["export", saved, "--format", dialect], b"");
        assert_eq!(output.status.code(), Some(1));
        assert!(text(&output.stderr).contains("fixed-width"));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inline_columns_save_a_reusable_profile_and_preserve_strings() {
    let path = std::env::temp_dir().join(format!("karde-columns-{}.json", std::process::id()));
    let saved = path.to_str().unwrap();
    let data = "007 ok  café\n002     done\n   é\n".as_bytes();
    let layout = "id=0, tag=4,body=8";
    let summary = karde(
        &[
            "inspect",
            "-",
            "--json",
            "--fixed-width",
            layout,
            "--schema",
            saved,
        ],
        data,
    );
    assert!(summary.status.success(), "{summary:?}");
    let info: serde_json::Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(info["from_profile"], true);
    assert_eq!(info["raw"], 1);
    let inline = karde(&["parse", "-", "--fixed-width", layout], data);
    let replay = karde(&["parse", "-", "--profile", saved], data);
    std::fs::remove_file(path).unwrap();
    assert!(inline.status.success() && replay.status.success());
    assert_eq!(inline.stdout, replay.stdout);
    let rows: Vec<serde_json::Value> = String::from_utf8(inline.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows[0]["fields"]["id"], "007");
    assert_eq!(rows[0]["fields"]["body"], "café");
    assert!(rows[1]["fields"].get("tag").is_none());
    assert_eq!(rows[2]["raw"], "   é");
}

#[test]
fn inline_columns_reject_bad_layouts_and_conflicting_flags() {
    for layout in [
        "a=0", "a=1,b=2", "a=0,a=1", "a=0,b=0", "=0,b=4", "a=0,b=-1", "a=0,b", "a=0,",
    ] {
        let out = karde(&["parse", "-", "--fixed-width", layout], b"bad\n");
        assert_eq!(out.status.code(), Some(1), "{layout}");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--fixed-width"));
    }
    for args in [
        &["parse", "-", "--profile", "bad", "--fixed-width", "a=0,b=4"][..],
        &["inspect", "-", "--fixed-width", "a=0,b=4", "--quick"],
        &[
            "tail",
            "-",
            "--fixed-width",
            "a=0,b=4",
            "--fixed-width",
            "a=0,b=2",
        ],
    ] {
        assert_eq!(karde(args, b"").status.code(), Some(2));
    }
}

#[test]
fn validate_counts_optional_columns_beyond_the_first_examples() {
    use serde_json::{Value, json};
    let path = std::env::temp_dir().join(format!("karde-omissions-{}.json", std::process::id()));
    let profile = path.to_str().unwrap();
    let sample = b"{\"id\":1,\"note\":1}\na=1 b=2 c=3\n{\"id\":2}\na=2 b=3\n{\"id\":3}\na=3 b=4\n";
    assert!(
        karde(&["inspect", "-", "--schema", profile], sample)
            .status
            .success()
    );
    let mut data = "{\"id\":1}\n".repeat(7);
    data.push_str("a=1 b=2\na=2 b=3 c=4\n");
    let out = karde(&["validate", "-", "--profile", profile], data.as_bytes());
    std::fs::remove_file(path).unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let omissions = &report["optional_omissions"];
    assert_eq!(omissions["count"], 8);
    assert_eq!(omissions["first"].as_array().unwrap().len(), 5);
    assert_eq!(
        omissions["by_field"],
        json!([
            {"schema":0,"field_index":1,"count":7},
            {"schema":1,"field_index":2,"count":1}
        ])
    );
}

fn inspect_json_report(input: &[u8], options: &[&str]) -> serde_json::Value {
    let args = [&["inspect", "-", "--json"][..], options].concat();
    let out = karde(&args, input);
    assert!(out.status.success(), "{out:?}");
    assert!(!text(&out.stdout).contains("private-value"));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn full_inspection_counts_events_by_schema_including_unused_layouts() {
    use serde_json::json;
    let path =
        std::env::temp_dir().join(format!("karde-schema-counts-{}.json", std::process::id()));
    let file = path.to_str().unwrap();
    let mixed = inspect_json_report(b"{\"a\":1}\n[2]\n{\"a\":3}\n", &["--schema", file]);
    assert_eq!(mixed["schema_counts"], json!([2, 1]));
    let replay = inspect_json_report(b"[4]\nwrong\n", &["--profile", file]);
    assert_eq!(replay["schema_counts"], json!([0, 1]));
    assert_eq!(replay["structured"], 1);
    assert_eq!(replay["raw"], 1);
    assert_eq!(inspect_json_report(b"", &[])["schema_counts"], json!([]));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn full_json_diagnostics_count_present_nulls_across_schemas() {
    use serde_json::json;
    let path = std::env::temp_dir().join(format!("karde-presence-{}.json", std::process::id()));
    let file = path.to_str().unwrap();
    let data = b"{\"a\":1,\"b\":\"private-value\"}\n[2]\n{\"a\":3}\n";
    let discovered = inspect_json_report(data, &["--explain", "--schema", file]);
    assert_eq!(discovered["field_presence"], json!([[2, 1], [1]]));
    assert!(
        inspect_json_report(data, &["--quick", "--explain"])
            .get("field_presence")
            .is_none()
    );
    assert!(
        inspect_json_report(data, &[])
            .get("field_presence")
            .is_none()
    );
    let replay = inspect_json_report(
        b"{\"a\":1,\"b\":null}\n{\"a\":2,\"extra\":true}\nwrong\n",
        &["--profile", file, "--explain"],
    );
    assert_eq!(replay["schema_counts"], json!([2, 0]));
    assert_eq!(replay["field_presence"], json!([[2, 1], [0]]));
    assert_eq!(replay["raw"], 1);
    std::fs::remove_file(path).unwrap();
}

#[cfg(unix)]
#[test]
fn long_schema_target_preserves_symlink_permissions_and_stale_sibling() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = std::env::temp_dir().join(format!("karde-long-schema-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("s".repeat(250));
    let link = dir.join("profile.json");
    std::fs::write(&target, b"old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
    symlink(target.file_name().unwrap(), &link).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["inspect", "-", "--schema"])
        .arg(&link)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Discovery waits for input, so this collision is deterministic.
    let stale = dir.join(format!(".karde-{}-0.tmp", child.id()));
    std::fs::write(&stale, b"unrelated").unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"id\":1}\n")
        .unwrap();
    let out = wait_for_test_child(child);
    assert!(out.status.success(), "{out:?}");
    assert!(link.is_symlink());
    assert_eq!(std::fs::read(&stale).unwrap(), b"unrelated");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
    assert_eq!(doc["schemas"][0]["format"], "jsonl");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn non_replayable_input_does_not_wait_for_a_profile_writer() {
    let path =
        std::env::temp_dir().join(format!("karde-unused-profile-{}.fifo", std::process::id()));
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let child = Command::new(env!("CARGO_BIN_EXE_karde"))
        .args(["parse", "-", "--params", "--profile"])
        .arg(&path)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = wait_for_test_child(child);
    std::fs::remove_file(path).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("--params needs a regular file"));
}

#[test]
fn invalid_inline_columns_are_checked_before_replay() {
    let out = karde(&["parse", "-", "--params", "--fixed-width", "id=1"], b"");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("--fixed-width expects"));
}
