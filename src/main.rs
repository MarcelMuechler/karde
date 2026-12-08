use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, IsTerminal, Seek, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use loglens::discover::{Events, Explanation, discover, with_schemas};
use loglens::export::{self, Dialect};
use loglens::input::Input;
use loglens::lines::RawLine;
use loglens::model::{Compression, Event, Format, Schema, Structure};
use loglens::output::{self, Counts};
use loglens::profile;
use same_file::Handle;
use serde_core::Deserialize;

/// Templates listed by `inspect`.
const TOP_TEMPLATES: usize = 10;

const USAGE: &str = "\
usage: loglens inspect <file> [--profile <profile.json>] [--explain]
       loglens parse <file> [--schema <out.json>] [--profile <profile.json>] [--timezone ±HH:MM]
                    [--params]
       loglens tail <file> [--profile <profile.json>] [--timezone ±HH:MM] [--follow-name]
       loglens export <schema.json> --format regex|grok|vrl [--schema-id <id>]

<file> may be `-` for stdin. Use `-- <file>` for a path starting with `--`.
Prefix an option value starting with `--` with `./` when it is a relative path.
  inspect    summary of the detected format and fields;
             --explain adds format scores and per-field evidence
  parse      structured events as JSON Lines on stdout
  --schema   write the detected schema as JSON; it is also a profile
  --profile  parse with a saved schema instead of discovering one
  --timezone offset of local times in the file, completes normalized timestamps
  --params   parameter values of each message in its final template; reads the file twice
  tail       like parse, then waits for lines appended to the file
  --follow-name  reopen the path after rotation and mark each file generation
  export     the schema's parser as a regex, Grok pattern or VRL program on stdout,
             limitations on stderr
  --schema-id  zero-based schema index for export, defaults to 0";

/// Parsed command line.
struct Args<'a> {
    command: &'a str,
    file: &'a Path,
    schema: Option<&'a Path>,
    profile: Option<&'a Path>,
    format: Option<&'a str>,
    schema_id: Option<usize>,
    explain: bool,
    params: bool,
    follow_name: bool,
    timezone: Option<&'a str>,
}

fn args(args: &[OsString]) -> Option<Args<'_>> {
    let (command, rest) = args.split_first()?;
    let command = command.to_str()?;
    let (mut file, mut schema, mut profile, mut format) = (None, None, None, None);
    let (mut explain, mut params) = (false, false);
    let mut timezone = None;
    let mut schema_id = None;
    let mut follow_name = false;
    let is_option = |arg: &OsStr| arg.as_encoded_bytes().starts_with(b"--");
    let mut it = rest.iter().map(OsString::as_os_str);
    while let Some(arg) = it.next() {
        let slot = match arg.to_str() {
            Some("--") => {
                file.replace(Path::new(it.next()?))
                    .is_none()
                    .then_some(())?;
                it.next().is_none().then_some(())?;
                break;
            }
            Some("--schema") if command == "parse" => &mut schema,
            Some("--profile") if command != "export" => &mut profile,
            Some("--format") if command == "export" => {
                format
                    .replace(it.next().filter(|arg| !is_option(arg))?.to_str()?)
                    .is_none()
                    .then_some(())?;
                continue;
            }
            Some("--schema-id") if command == "export" => {
                let id = it.next()?.to_str()?;
                if !id.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                schema_id
                    .replace(id.parse().ok()?)
                    .is_none()
                    .then_some(())?;
                continue;
            }
            Some("--timezone") if matches!(command, "parse" | "tail") => {
                timezone
                    .replace(it.next().filter(|arg| !is_option(arg))?.to_str()?)
                    .is_none()
                    .then_some(())?;
                continue;
            }
            Some("--explain") if command == "inspect" => {
                explain = true;
                continue;
            }
            Some("--params") if command == "parse" => {
                params = true;
                continue;
            }
            Some("--follow-name") if command == "tail" => {
                follow_name = true;
                continue;
            }
            _ if is_option(arg) => return None,
            _ => {
                file.replace(Path::new(arg)).is_none().then_some(())?;
                continue;
            }
        };
        slot.replace(Path::new(it.next().filter(|arg| !is_option(arg))?))
            .is_none()
            .then_some(())?;
    }
    let ok = match command {
        "inspect" | "parse" | "tail" => true,
        "export" => format.is_some(),
        _ => false,
    };
    ok.then_some(Args {
        command,
        file: file?,
        schema,
        profile,
        format,
        schema_id,
        explain,
        params,
        follow_name,
        timezone,
    })
}

fn main() -> ExitCode {
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    let help_flag = |flag: &OsStr| flag == "-h" || flag == "--help";
    let help = match raw.as_slice() {
        [flag] => help_flag(flag),
        [command, flag]
            if matches!(
                command.to_str(),
                Some("inspect" | "parse" | "tail" | "export")
            ) =>
        {
            help_flag(flag)
        }
        _ => false,
    };
    let result = if help {
        writeln!(io::stdout().lock(), "{USAGE}")
    } else if matches!(raw.as_slice(), [flag] if flag == "--version") {
        writeln!(io::stdout().lock(), "loglens {}", env!("CARGO_PKG_VERSION"))
    } else {
        let Some(args) = args(&raw) else {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        };
        match args.command {
            "inspect" => inspect(&args),
            "export" => export(&args),
            _ => parse(&args),
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // `loglens parse x | head` is not an error.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("loglens: {e}");
            ExitCode::FAILURE
        }
    }
}

fn read_profile(path: &Path) -> io::Result<Vec<Schema>> {
    let invalid = |e: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {e}", path.display()),
        )
    };
    let text = std::fs::read_to_string(path)?;
    // A nested object takes two levels in a profile, more than serde_json's default allows for
    // records it accepted (#375); the limit is checked up front instead.
    if depth(&text) > MAX_PROFILE_DEPTH {
        return Err(invalid(format!(
            "nested deeper than {MAX_PROFILE_DEPTH} levels"
        )));
    }
    let mut json = serde_json::Deserializer::from_str(&text);
    json.disable_recursion_limit();
    let doc = serde_json::Value::deserialize(&mut json)
        .and_then(|doc| json.end().map(|()| doc))
        .map_err(|e| invalid(e.to_string()))?;
    profile::read_all(&doc).map_err(invalid)
}

/// What loglens writes for the deepest record serde_json reads. Not more: reading recurses, and
/// 510 levels overflow the 1 MB main thread stack of a Windows debug build.
const MAX_PROFILE_DEPTH: usize = 270;

/// Deepest nesting of brackets outside JSON strings.
fn depth(json: &str) -> usize {
    let (mut depth, mut max, mut string, mut escaped) = (0usize, 0, false, false);
    for b in json.bytes() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if string => escaped = true,
            b'"' => string = !string,
            b'{' | b'[' if !string => {
                depth += 1;
                max = max.max(depth);
            }
            b'}' | b']' if !string => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max
}

fn export(args: &Args) -> io::Result<()> {
    let dialect = match args.format {
        Some("regex") => Dialect::Regex,
        Some("grok") => Dialect::Grok,
        Some("vrl") => Dialect::Vrl,
        other => {
            let msg = format!("unknown export format {other:?}, expected regex, grok or vrl");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
        }
    };
    let schemas = read_profile(args.file)?;
    if schemas.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the profile has no schema to export",
        ));
    }
    let id = args.schema_id.unwrap_or(0);
    let schema = schemas.get(id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--schema-id {id} is out of range; valid IDs are 0 through {}",
                schemas.len() - 1
            ),
        )
    })?;
    if schemas.len() > 1 {
        eprintln!(
            "note: exports schema {id} of {}; lines of the other schemas do not match",
            schemas.len()
        );
    }
    let e = export::export(schema, dialect)
        .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, e))?;
    for note in &e.limitations {
        eprintln!("note: {note}");
    }
    let mut out = io::stdout().lock();
    writeln!(out, "{}", e.pattern)?;
    out.flush()
}

/// Discovers the structure, or takes it from the profile. A schema-writing parse also
/// retains the identity of the input file it opened.
fn open(
    args: &Args,
    input_file: Option<File>,
    profile: Option<Vec<Schema>>,
) -> io::Result<(Structure, Events, Option<Handle>)> {
    let path = args.file;
    if args.command == "tail" {
        let (structure, events) = if args.follow_name {
            loglens::discover::follow_by_name(path, profile)?
        } else {
            loglens::discover::follow(path, profile)?
        };
        return Ok((structure, events, None));
    }
    let (input, source) = open_input(args, input_file)?;
    let (structure, events) = match profile {
        Some(schemas) => with_schemas(input, schemas)?,
        None => discover(input)?,
    };
    Ok((structure, events, source))
}

fn open_input(args: &Args, input_file: Option<File>) -> io::Result<(Input, Option<Handle>)> {
    let path = args.file;
    let protect_input = args.schema.is_some() && path != Path::new("-");
    let input_file = match input_file {
        None if protect_input => Some(File::open(path)?),
        other => other,
    };
    let (input, source) = if let Some(file) = input_file {
        let source = if protect_input && file.metadata()?.is_file() {
            Some(Handle::from_file(file.try_clone()?)?)
        } else {
            None
        };
        (Input::from_file(path, file)?, source)
    } else {
        // Windows pipes may have no file identity.
        let source = if args.schema.is_some() && path == Path::new("-") {
            Handle::stdin().ok()
        } else {
            None
        };
        (Input::open(path)?, source)
    };
    Ok((input, source))
}

/// Writes a schema file so that a failed write keeps the previous one (#374): into a temporary
/// file next to it, then renamed over it. Devices and pipes are written directly.
fn write_schema(path: &Path, input: Option<Handle>, schema: &serde_json::Value) -> io::Result<()> {
    let write = |file: &File| -> io::Result<()> {
        let mut w = BufWriter::new(file);
        serde_json::to_writer_pretty(&mut w, schema)?;
        writeln!(w)?;
        w.flush()
    };
    // Opening it first keeps the errors for a read-only or unreachable destination.
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return write(&file);
    }
    if let Some(input) = input
        && input == Handle::from_file(file)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--schema points to the input log",
        ));
    }
    // A symlink stays one: its target is replaced.
    let target = path.canonicalize()?;
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = target.with_file_name(name);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = write(&file)
        .and_then(|()| file.set_permissions(metadata.permissions()))
        .and_then(|()| file.sync_all());
    drop(file);
    result
        .and_then(|()| std::fs::rename(&temporary, &target))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
}

/// Holds the actual two-pass source so a pathname replacement cannot swap the input.
struct ReplayFile {
    file: File,
    length: u64,
    modified: Option<SystemTime>,
}

impl ReplayFile {
    fn open(path: &Path) -> io::Result<Self> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "--params needs a regular file: the input is read twice",
            )
        };
        if path == Path::new("-") || !path.metadata()?.is_file() {
            return Err(invalid());
        }
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(invalid());
        }
        Ok(Self {
            file,
            length: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }

    fn check(&self) -> io::Result<()> {
        let metadata = self.file.metadata()?;
        if metadata.len() != self.length || metadata.modified().ok() != self.modified {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the input log changed while extracting parameters",
            ));
        }
        Ok(())
    }

    fn pass(&mut self) -> io::Result<File> {
        self.check()?;
        self.file.rewind()?;
        self.file.try_clone()
    }
}

fn parse(args: &Args) -> io::Result<()> {
    // Parameter values need the final templates (#87): first mine, then write the events.
    let mut replay = args
        .params
        .then(|| ReplayFile::open(args.file))
        .transpose()?;
    let profile = args.profile.map(read_profile).transpose()?;
    let (first, mut structure, mut events, source) = if let Some(replay) = &mut replay {
        let (Structure { source, .. }, first, _) = open(args, Some(replay.pass()?), profile)?;
        let mut first = first.with_parse_ahead(source.capabilities.size)?;
        for item in &mut first {
            item?;
        }
        let (input, source) = open_input(args, Some(replay.pass()?))?;
        let (structure, events) = first.replay(input)?;
        (Some(first), structure, events, source)
    } else {
        let (structure, events, source) = open(args, None, profile)?;
        (None, structure, events, source)
    };
    if let Some(replay) = &replay {
        replay.check()?;
    }
    if let Some(z) = args.timezone {
        let zone = loglens::time::parse_zone(z).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--timezone {z:?}: expected Z or ±HH:MM"),
            )
        })?;
        structure.source.time_zone = Some(zone);
    }
    if args.command == "parse" {
        events = events.with_parse_ahead(structure.source.capabilities.size)?;
    }
    // A profile can parse a pipe immediately. Deliver those events, and followed
    // events, without waiting to fill the regular file output buffer.
    let live = args.command == "tail"
        || (args.profile.is_some() && !structure.source.capabilities.rereadable);
    let stdout = io::stdout().lock();
    let mut out: Box<dyn Write> = if live {
        Box::new(io::LineWriter::new(stdout))
    } else {
        Box::new(BufWriter::new(stdout))
    };
    let mut progress = Progress::new(&structure);
    let write = match live {
        true => output::write_events,
        false => output::write_events_threaded,
    };
    write(
        &mut out,
        &structure,
        (&mut events).inspect(|e| progress.update(e)),
        first.as_ref().map(Events::miner),
    )?;
    progress.done();
    out.flush()?;
    if let Some(replay) = &replay {
        replay.check()?;
    }
    if let Some(note) = unmined(&events) {
        eprintln!("note: {note}");
    }
    // Templates are complete only after the last event, so the schema is written last.
    if let Some(path) = args.schema {
        structure.templates = events.templates();
        write_schema(path, source, &output::schema(&structure))?;
    }
    Ok(())
}

/// Saturation of the template miner (#89), if any message got no template because of a limit.
fn unmined(events: &Events) -> Option<String> {
    let n = events.miner().unmined();
    (n > 0).then(|| {
        format!(
            "{n} messages without template: over {} words, over {} bytes or the template memory limit reached",
            loglens::drain::MAX_UNITS,
            loglens::drain::MAX_MESSAGE_BYTES,
        )
    })
}

/// Percentage on stderr for long runs (#47): only on a terminal and with a known size.
struct Progress {
    size: Option<u64>,
    last: Instant,
    shown: bool,
}

impl Progress {
    fn new(structure: &Structure) -> Self {
        let size = structure
            .source
            .capabilities
            .size
            .filter(|_| io::stderr().is_terminal());
        Self {
            size,
            last: Instant::now(),
            shown: false,
        }
    }

    fn update(&mut self, item: &io::Result<(Vec<RawLine>, Event)>) {
        let (Some(size), Ok((_, e))) = (self.size, item) else {
            return;
        };
        if self.last.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last = Instant::now();
        self.shown = true;
        let done = e.span.offset + e.span.len;
        eprint!(
            "\r{:3}% of {} MB",
            done * 100 / size.max(1),
            size / 1_000_000
        );
    }

    fn done(&self) {
        if self.shown {
            eprint!("\r{:30}\r", "");
        }
    }
}

fn inspect(args: &Args) -> io::Result<()> {
    let profile = args.profile.map(read_profile).transpose()?;
    let (mut structure, mut events, _) = open(args, None, profile)?;
    let mut progress = Progress::new(&structure);
    // Only counted: serializing events nobody reads cost ~20 % of the time (#90).
    let mut counts = Counts::default();
    // Count and first line numbers per reason, for --explain (#398).
    let mut reasons: BTreeMap<String, (u64, Vec<u64>)> = BTreeMap::new();
    while let Some(item) = events.next() {
        progress.update(&item);
        let (lines, event) = item?;
        match event.schema {
            Some(_) => counts.structured += 1,
            None => {
                counts.raw += 1;
                if args.explain {
                    let reason = reasons.entry(events.raw_reason(&lines[0])).or_default();
                    reason.0 += 1;
                    if reason.1.len() < 5 {
                        reason.1.push(event.span.line);
                    }
                }
            }
        }
    }
    progress.done();
    structure.templates = events.templates();
    let mut out = io::stdout().lock();
    write!(out, "{}", summary(&structure, counts))?;
    if let Some(note) = unmined(&events) {
        writeln!(out, "  {note}")?;
    }
    if args.explain {
        write!(
            out,
            "{}",
            explain(&structure, events.explanation(), args.profile.is_some())
        )?;
        if !reasons.is_empty() {
            writeln!(out, "\nwhy lines stayed raw:")?;
        }
        for (reason, (count, lines)) in &reasons {
            let lines: Vec<String> = lines.iter().map(u64::to_string).collect();
            let more = if *count > lines.len() as u64 {
                ", …"
            } else {
                ""
            };
            writeln!(
                out,
                "  {count} × {reason} (line {}{more})",
                lines.join(", ")
            )?;
        }
    }
    Ok(())
}

fn explain(st: &Structure, e: &Explanation, from_profile: bool) -> String {
    let mut s = String::from("\nwhy this format:\n");
    if from_profile {
        return s + "  taken from the profile, not discovered\n";
    }
    if !e.scores.is_empty() {
        let scores: Vec<String> = e
            .scores
            .iter()
            .map(|(f, sc)| format!("{} {sc:.2}", output::format_name(*f)))
            .collect();
        s += &format!(
            "  share of sample lines each format parses: {}\n",
            scores.join(", ")
        );
        s += "  a known format needs >= 0.90 and a lead of 0.10 over the next; otherwise the header\n";
        s += "  structure of a text log is discovered; below 0.90 everything stays raw\n";
    }
    if e.excluded > 0 {
        s += &format!(
            "  {} sample lines left out: invalid in the encoding or over the analysis limit (kept raw)\n",
            e.excluded
        );
    }
    if e.scores.is_empty() {
        return s + "  no sample lines available for format scoring\n";
    }
    if let Some(v) = st.schemas.first().and_then(|sc| sc.validation) {
        s += &format!(
            "  held-out check: a schema derived from half of the sample fits {:.0}% of the other {} lines\n",
            v.fit.get() * 100.0,
            v.lines
        );
    }
    if st.schemas.is_empty() {
        let text = e.scores.iter().any(|(f, _)| *f == Format::Text);
        s += match text {
            true => "  the discovered text structure fits too few lines: all lines stay raw\n",
            false => "  no text header structure found either: all lines stay raw\n",
        };
    }
    if e.fields.is_empty() {
        return s;
    }
    s += "\nwhy these fields:\n";
    let width = e.fields.iter().map(|f| f.name.len()).max().unwrap_or(0);
    let types = st.schemas.first().map(|sc| &sc.fields);
    for f in &e.fields {
        let ty = types
            .and_then(|t| t.iter().find(|d| d.name == f.name))
            .map_or("?", |d| d.data_type.name());
        s += &format!(
            "  {:width$}  in {}/{} sample lines; {ty}: {}",
            f.name,
            f.present,
            f.records,
            quoted(&f.examples)
        );
        if !f.counter_examples.is_empty() {
            s += &format!("; not {ty}: {}", quoted(&f.counter_examples));
        }
        s += "\n";
    }
    s
}

fn quoted(values: &[String]) -> String {
    let shown: Vec<String> = values
        .iter()
        .map(|v| {
            let v: String = v.chars().take(40).collect();
            format!("{v:?}")
        })
        .collect();
    shown.join(", ")
}

fn fields(schema: &Schema) -> String {
    let mut s = String::new();
    let width = schema
        .fields
        .iter()
        .map(|f| f.name.len())
        .max()
        .unwrap_or(0)
        .max(4);
    let meaning = schema.fields.iter().any(|f| f.semantic.is_some());
    s += &format!(
        "  {:width$}  {:9}  {:8}  confidence{}\n",
        "name",
        "type",
        "optional",
        if meaning { "  meaning" } else { "" }
    );
    for f in &schema.fields {
        let semantic = f.semantic.as_ref().map(|m| format!("  {}", m.meaning));
        let line = format!(
            "  {:width$}  {:9}  {:8}  {:<10.2}{}",
            f.name,
            output::type_name(&f.data_type),
            if f.optional { "yes" } else { "no" },
            f.type_confidence.get(),
            semantic.unwrap_or_default()
        );
        s += line.trim_end();
        s += "\n";
    }
    s
}

/// The most frequent templates.
fn templates(st: &Structure) -> String {
    let mut s = String::new();
    if !st.templates.is_empty() {
        let mut top: Vec<_> = st.templates.iter().collect();
        top.sort_by_key(|t| std::cmp::Reverse(t.events));
        s += &format!(
            "\ntemplates: {} (top {})\n",
            st.templates.len(),
            top.len().min(TOP_TEMPLATES)
        );
        for t in top.iter().take(TOP_TEMPLATES) {
            s += &format!("  {:>8}  {}\n", t.events, loglens::drain::text(t));
        }
    }
    s
}

fn summary(st: &Structure, counts: Counts) -> String {
    let compression = match st.source.compression {
        Compression::None => "",
        Compression::Gzip => ", gzip",
        Compression::Zstd => ", zstd",
    };
    let mut s = format!(
        "source:  {} ({}{compression})\n",
        st.source.name, st.source.encoding
    );
    let Some(schema) = st.schemas.first() else {
        s += "format:  not detected, all lines kept raw\n";
        s += &format!("lines:   {}\n", counts.raw);
        s += &templates(st);
        return s;
    };
    let total = counts.structured + counts.raw;
    let lines = format!(
        "lines:   {total} ({} structured, {} raw)\n",
        counts.structured, counts.raw
    );
    // No format fits most lines (#336): naming the first schema's format would mislead.
    if st.mixed {
        s += "format:  mixed, no format fits most lines\n";
        s += &lines;
        for (i, schema) in st.schemas.iter().enumerate() {
            s += &format!(
                "\nschema {i}: {} (confidence {:.2})\n",
                output::format_name(schema.format),
                schema.confidence.get()
            );
            s += &fields(schema);
        }
        s += &templates(st);
        return s;
    }
    s += &format!(
        "format:  {} (confidence {:.2})\n",
        output::format_name(schema.format),
        schema.confidence.get()
    );
    if let Some(v) = schema.validation {
        s += &format!(
            "         validated on {} held-out sample lines: {:.0}% fit\n",
            v.lines,
            v.fit.get() * 100.0
        );
    }
    s += &lines;
    s += "\nfields:\n";
    s += &fields(schema);
    for (i, other) in st.schemas.iter().enumerate().skip(1) {
        s += &format!(
            "\nschema {i}: {} (confidence {:.2})\n",
            output::format_name(other.format),
            other.confidence.get()
        );
        s += &fields(other);
    }
    s += &templates(st);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn replay_uses_the_open_handle_and_detects_changes_to_it() {
        let dir =
            std::env::temp_dir().join(format!("loglens-params-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("current.log");
        let rotated = dir.join("rotated.log");
        std::fs::write(&path, "original log").unwrap();

        let mut replay = ReplayFile::open(&path).unwrap();
        let mut first = String::new();
        replay.pass().unwrap().read_to_string(&mut first).unwrap();
        std::fs::rename(&path, &rotated).unwrap();
        std::fs::write(&path, "replacement").unwrap();

        let mut second = String::new();
        replay.pass().unwrap().read_to_string(&mut second).unwrap();
        assert_eq!(first, "original log");
        assert_eq!(second, first);
        std::fs::write(&rotated, "additional original content").unwrap();
        assert_eq!(
            replay.pass().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(replay);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
