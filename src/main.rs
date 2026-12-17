use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, IsTerminal, Seek, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use karde::discover::{Events, discover, with_schemas};
use karde::export::{self, Dialect};
use karde::input::Input;
use karde::lines::RawLine;
use karde::model::{Event, Schema, Structure};
use karde::output;
use karde::profile;
use same_file::Handle;
use serde_core::Deserialize;

mod inspect;
mod suggest;
mod validate;

const USAGE: &str = "\
usage: karde inspect <file> [--quick | [--profile <profile.json> | --fixed-width <columns>] [--schema <out.json>]] [--explain] [--json]
       karde suggest <profile.json>
       karde validate <file> --profile <profile.json>
       karde parse <file> [--schema <out.json>] [--profile <profile.json> | --fixed-width <columns>] [--timezone ±HH:MM]
                    [--params | --no-templates]
       karde tail <file> [--profile <profile.json> | --fixed-width <columns>] [--timezone ±HH:MM] [--follow-name] [--no-templates]
       karde export <schema.json> --format regex|grok|vrl [--schema-id <id>]

<file> may be `-` for stdin. Use `-- <file>` for a path starting with `--`.
Prefix an option value starting with `--` with `./` when it is a relative path.
  inspect    summary of the detected format and fields;
             --quick previews a bounded sample without event counts or templates
             --json writes a machine-readable summary
             --explain adds format scores and per-field evidence
  suggest    print a copy of the profile with high-confidence text field aliases
  validate   JSON profile fit report, exit 3 for raw events, extra keys or empty input
  parse      structured events as JSON Lines on stdout
  --schema   write the detected schema as JSON; it is also a profile
  --profile  parse with a saved schema instead of discovering one
  --fixed-width  declare UTF-8 byte starts, e.g. id=0,tag=4,body=8
  --timezone offset of local times in the file, completes normalized timestamps
  --params   parameter values of each message in its final template; reads the file twice
  --no-templates  skip template mining and omit template IDs from events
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
    profile: Option<ProfileArg<'a>>,
    format: Option<&'a str>,
    schema_id: Option<usize>,
    explain: bool,
    json: bool,
    quick: bool,
    params: bool,
    no_templates: bool,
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
    let mut no_templates = false;
    let mut json = false;
    let mut quick = false;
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
            Some("--schema") if matches!(command, "inspect" | "parse") => &mut schema,
            Some("--profile") if matches!(command, "inspect" | "parse" | "tail" | "validate") => {
                let path = Path::new(it.next().filter(|arg| !is_option(arg))?);
                profile
                    .replace(ProfileArg::File(path))
                    .is_none()
                    .then_some(())?;
                continue;
            }
            Some("--fixed-width") if matches!(command, "inspect" | "parse" | "tail") => {
                let columns = it.next().filter(|arg| !is_option(arg))?.to_str()?;
                profile
                    .replace(ProfileArg::Columns(columns))
                    .is_none()
                    .then_some(())?;
                continue;
            }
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
            Some("--quick") if command == "inspect" => {
                quick = true;
                continue;
            }
            Some("--json") if command == "inspect" => {
                json = true;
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
            Some("--no-templates") if matches!(command, "parse" | "tail") => {
                no_templates = true;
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
        "validate" => profile.is_some(),
        "inspect" => !quick || (profile.is_none() && schema.is_none()),
        "parse" => !(params && no_templates),
        "tail" | "suggest" => true,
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
        json,
        quick,
        params,
        no_templates,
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
                Some("inspect" | "suggest" | "validate" | "parse" | "tail" | "export")
            ) =>
        {
            help_flag(flag)
        }
        _ => false,
    };
    let mut status = ExitCode::SUCCESS;
    let result = if help {
        writeln!(io::stdout().lock(), "{USAGE}")
    } else if matches!(raw.as_slice(), [flag] if flag == "--version") {
        writeln!(io::stdout().lock(), "karde {}", env!("CARGO_PKG_VERSION"))
    } else {
        let Some(args) = args(&raw) else {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        };
        match args.command {
            "inspect" => inspect::inspect(&args),
            "suggest" => suggest::suggest(args.file),
            "validate" => validate::validate(&args).map(|fits| {
                if !fits {
                    status = ExitCode::from(3);
                }
            }),
            "export" => export(&args),
            _ => parse(&args),
        }
    };
    match result {
        Ok(()) => status,
        // `karde parse x | head` is not an error.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("karde: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Clone, Copy)]
enum ProfileArg<'a> {
    File(&'a Path),
    Columns(&'a str),
}

fn read_profile(arg: ProfileArg<'_>) -> io::Result<Vec<Schema>> {
    let path = match arg {
        ProfileArg::File(path) => path,
        ProfileArg::Columns(columns) => return fixed_width_profile(columns),
    };
    load_profile(path).map(|(_, schemas)| schemas)
}

/// Use the same profile validation and serialization path as a saved layout.
fn fixed_width_profile(columns: &str) -> io::Result<Vec<Schema>> {
    use serde_json::json;

    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--fixed-width expects name=byte pairs with unique names and increasing starts from zero, e.g. id=0,body=8",
        )
    };
    let mut names = Vec::new();
    let mut starts = Vec::new();
    let mut fields = Vec::new();
    for column in columns.split(',') {
        let (name, start) = column.split_once('=').ok_or_else(invalid)?;
        let name = name.trim();
        let start = start.trim();
        if name.is_empty() || !start.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        names.push(name);
        starts.push(start.parse::<usize>().map_err(|_| invalid())?);
        fields.push(json!({"name": name, "type": "string", "optional": true,
            "extraction": 1, "type_confidence": 1}));
    }
    profile::read_all(&json!({"version": output::CONTRACT_VERSION, "schemas": [{
        "format": "fixed_width", "confidence": 1,
        "parser": {"starts": starts, "names": names}, "fields": fields
    }]}))
    .map_err(|_| invalid())
}

fn load_profile(path: &Path) -> io::Result<(serde_json::Value, Vec<Schema>)> {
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
    let schemas = profile::read_all(&doc).map_err(invalid)?;
    Ok((doc, schemas))
}

/// What karde writes for the deepest record serde_json reads. Not more: reading recurses, and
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
    let schemas = read_profile(ProfileArg::File(args.file))?;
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

/// Discovers the structure, or takes it from the profile. A schema-writing command also
/// retains the identity of the input file it opened.
fn open(
    args: &Args,
    input_file: Option<File>,
    profile: Option<Vec<Schema>>,
) -> io::Result<(Structure, Events, Option<Handle>)> {
    let path = args.file;
    if args.command == "tail" {
        let (structure, events) = if args.follow_name {
            karde::discover::follow_by_name(path, profile)?
        } else {
            karde::discover::follow(path, profile)?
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

/// Keep the temporary basename short even for a target at the filesystem
/// name limit. A stale sibling is never opened, overwritten or removed.
fn temporary_schema(target: &Path) -> io::Result<(std::path::PathBuf, File)> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    for attempt in 0..64 {
        let path = target.with_file_name(format!(".karde-{}-{attempt}.tmp", std::process::id()));
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free temporary schema filename",
    ))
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
    let (temporary, file) = temporary_schema(&target)?;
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
    // Validate inline syntax before opening input. A profile path can be
    // a pipe, so check the two-pass source before waiting for its writer.
    let replay = || args.params.then(|| ReplayFile::open(args.file)).transpose();
    let (mut replay, profile) = match args.profile {
        Some(ProfileArg::Columns(columns)) => {
            let schemas = fixed_width_profile(columns)?;
            (replay()?, Some(schemas))
        }
        profile => (replay()?, profile.map(read_profile).transpose()?),
    };
    // Parameter values need the final templates (#87): first mine, then write the events.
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
        let zone = karde::time::parse_zone(z).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--timezone {z:?}: expected Z or ±HH:MM"),
            )
        })?;
        structure.source.time_zone = Some(zone);
    }
    if args.no_templates {
        events = events.without_templates();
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
            karde::drain::MAX_UNITS,
            karde::drain::MAX_MESSAGE_BYTES,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn replay_uses_the_open_handle_and_detects_changes_to_it() {
        let dir = std::env::temp_dir().join(format!("karde-params-replay-{}", std::process::id()));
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
