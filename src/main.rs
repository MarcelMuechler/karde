use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;

use loglens::discover::{Events, discover, with_schema};
use loglens::input::Input;
use loglens::model::{Compression, Structure};
use loglens::output::{self, Counts};
use loglens::profile;

/// Templates listed by `inspect`.
const TOP_TEMPLATES: usize = 10;

const USAGE: &str = "\
usage: loglens inspect <file> [--profile <profile.json>]
       loglens parse <file> [--schema <out.json>] [--profile <profile.json>]

<file> may be `-` for stdin.
  inspect    summary of the detected format and fields
  parse      structured events as JSON Lines on stdout
  --schema   write the detected schema as JSON; it is also a profile
  --profile  parse with a saved schema instead of discovering one";

/// Parsed command line.
struct Args<'a> {
    command: &'a str,
    file: &'a str,
    schema: Option<&'a str>,
    profile: Option<&'a str>,
}

fn args(args: &[String]) -> Option<Args<'_>> {
    let (command, rest) = args.split_first()?;
    let (mut file, mut schema, mut profile) = (None, None, None);
    let mut it = rest.iter().map(String::as_str);
    while let Some(arg) = it.next() {
        let slot = match arg {
            "--schema" if command == "parse" => &mut schema,
            "--profile" => &mut profile,
            a if a.starts_with("--") => return None,
            a => {
                file.replace(a).is_none().then_some(())?;
                continue;
            }
        };
        slot.replace(it.next()?).is_none().then_some(())?;
    }
    matches!(command.as_str(), "inspect" | "parse").then_some(Args {
        command,
        file: file?,
        schema,
        profile,
    })
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let Some(args) = args(&raw) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let result = match args.command {
        "inspect" => inspect(&args),
        _ => parse(&args),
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

/// Discovers the structure, or takes it from the profile.
fn open(args: &Args) -> io::Result<(Structure, Events)> {
    let input = Input::open(Path::new(args.file))?;
    let Some(path) = args.profile else {
        return discover(input);
    };
    let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidData, format!("{path}: {e}"));
    let doc: serde_json::Value = serde_json::from_reader(BufReader::new(File::open(path)?))
        .map_err(|e| invalid(e.to_string()))?;
    let schema = profile::read(&doc).map_err(invalid)?;
    with_schema(input, schema)
}

fn parse(args: &Args) -> io::Result<()> {
    let (mut structure, mut events) = open(args)?;
    let mut out = BufWriter::new(io::stdout().lock());
    output::write_events(&mut out, &structure, &mut events)?;
    out.flush()?;
    // Templates are complete only after the last event, so the schema is written last.
    if let Some(path) = args.schema {
        structure.templates = events.templates();
        let mut w = BufWriter::new(File::create(path)?);
        serde_json::to_writer_pretty(&mut w, &output::schema(&structure))?;
        writeln!(w)?;
        w.flush()?;
    }
    Ok(())
}

fn inspect(args: &Args) -> io::Result<()> {
    let (mut structure, mut events) = open(args)?;
    let counts = output::write_events(&mut io::sink(), &structure, &mut events)?;
    structure.templates = events.templates();
    let mut out = io::stdout().lock();
    write!(out, "{}", summary(&structure, counts))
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
        return s;
    };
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
    s += &format!(
        "lines:   {} ({} structured, {} raw)\n\nfields:\n",
        counts.structured + counts.raw,
        counts.structured,
        counts.raw
    );
    let width = schema
        .fields
        .iter()
        .map(|f| f.name.len())
        .max()
        .unwrap_or(0)
        .max(4);
    s += &format!(
        "  {:width$}  {:9}  {:8}  confidence\n",
        "name", "type", "optional"
    );
    for f in &schema.fields {
        s += &format!(
            "  {:width$}  {:9}  {:8}  {:.2}\n",
            f.name,
            output::type_name(&f.data_type),
            if f.optional { "yes" } else { "no" },
            f.type_confidence.get()
        );
    }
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
