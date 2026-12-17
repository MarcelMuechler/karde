//! Inspect command and its text and JSON summaries.

use std::collections::BTreeMap;
use std::io::{self, Write};

use serde_json::{Value, json};

use super::{Args, Progress, open, read_profile, unmined};
use karde::discover::{Explanation, Preview, preview};
use karde::model::{Compression, Format, Schema, Structure, Validation};
use karde::output::{self, Counts};

/// Templates listed by `inspect`.
const TOP_TEMPLATES: usize = 10;

/// Use the schema contract for fields, but keep the report distinct from a replayable
/// profile. Called before attaching mined templates to avoid serializing their text.
fn report(structure: &Structure, mode: &str) -> Value {
    let mut layout = output::schema(structure);
    layout["source"]["compression"] = json!(match structure.source.compression {
        Compression::None => None,
        Compression::Gzip => Some("gzip"),
        Compression::Zstd => Some("zstd"),
    });
    json!({
        "report_version": 1,
        "mode": mode,
        "source": layout["source"].take(),
        "schemas": layout["schemas"].take(),
    })
}

/// Counts and field names suffice for machine reports. Keep sample values
/// and free-form error messages out of this object (#473).
fn evidence(e: &Explanation, rejected: &[Validation]) -> Value {
    let scores: Vec<_> = e
        .scores
        .iter()
        .map(|(format, score)| json!({"format": output::format_name(*format), "score": score}))
        .collect();
    let fields: Vec<_> = e
        .fields
        .iter()
        .map(
            |field| json!({"name": field.name, "present": field.present, "records": field.records}),
        )
        .collect();
    let rejected: Vec<_> = rejected
        .iter()
        .map(|v| json!({"lines": v.lines, "fit": v.fit.get()}))
        .collect();
    json!({
        "scores": scores,
        "fields": fields,
        "excluded": e.excluded,
        "rejected_text": rejected,
    })
}

pub(super) fn inspect(args: &Args) -> io::Result<()> {
    if args.quick {
        let (input, _) = super::open_input(args, None)?;
        let sample = preview(input)?;
        let mut out = io::stdout().lock();
        if args.json {
            let mut result = report(&sample.structure, "quick");
            result["sample"] = json!({
                "lines": sample.lines,
                "additional_lines": sample.additional_lines,
                "excluded": sample.explanation.excluded,
            });
            if args.explain {
                result["evidence"] = evidence(&sample.explanation, &sample.rejected_text);
            }
            writeln!(out, "{result}")?;
            return out.flush();
        }
        write!(out, "{}", quick_summary(&sample))?;
        if args.explain {
            write!(
                out,
                "{}",
                explain(
                    &sample.structure,
                    &sample.explanation,
                    &sample.rejected_text,
                    false
                )
            )?;
        }
        return Ok(());
    }
    let profile = args.profile.map(read_profile).transpose()?;
    let (mut structure, mut events, source) = open(args, None, profile)?;
    let mut progress = Progress::new(&structure);
    // Only counted: serializing events nobody reads cost ~20 % of the time (#90).
    let mut counts = Counts::default();
    let mut schema_counts = vec![0u64; structure.schemas.len()];
    let mut field_presence = (args.json && args.explain).then(|| {
        structure
            .schemas
            .iter()
            .map(|schema| vec![0u64; schema.fields.len()])
            .collect::<Vec<_>>()
    });
    // Count and first line numbers per reason, for --explain (#398).
    let mut reasons: BTreeMap<String, (u64, Vec<u64>)> = BTreeMap::new();
    while let Some(item) = events.next() {
        progress.update(&item);
        let (lines, event) = item?;
        match event.schema {
            Some(id) => {
                schema_counts[id] += 1;
                if let Some(fields) = &mut field_presence {
                    for (count, value) in fields[id].iter_mut().zip(&event.values) {
                        *count += u64::from(value.is_some());
                    }
                }
            }
            None => {
                counts.raw += 1;
                if args.explain {
                    let key = if args.json {
                        events.raw_diagnostic(&lines[0]).code().to_owned()
                    } else {
                        events.raw_reason(&lines[0])
                    };
                    let reason = reasons.entry(key).or_default();
                    reason.0 += 1;
                    if reason.1.len() < 5 {
                        reason.1.push(event.span.line);
                    }
                }
            }
        }
    }
    progress.done();
    counts.structured = schema_counts.iter().sum();
    let mut out = io::stdout().lock();
    if args.json {
        let mut result = report(&structure, "full");
        result["format"] = json!(file_format(&structure, counts));
        result["from_profile"] = json!(args.profile.is_some());
        result["events"] = json!(counts.structured + counts.raw);
        result["structured"] = json!(counts.structured);
        result["schema_counts"] = json!(schema_counts);
        result["raw"] = json!(counts.raw);
        result["templates"] = json!(events.miner().template_count());
        result["unmined"] = json!(events.miner().unmined());
        if let Some(fields) = field_presence {
            result["field_presence"] = json!(fields);
            if args.profile.is_none() {
                result["evidence"] = evidence(events.explanation(), events.rejected_text());
            }
            result["raw_reasons"] = reasons
                .iter()
                .map(|(code, (count, lines))| {
                    (code.clone(), json!({"count": count, "first_lines": lines}))
                })
                .collect::<serde_json::Map<_, _>>()
                .into();
        }
        writeln!(out, "{result}")?;
    }
    if !args.json || args.schema.is_some() {
        structure.templates = events.templates();
    }
    if !args.json {
        write!(out, "{}", summary(&structure, counts))?;
        if let Some(note) = unmined(&events) {
            writeln!(out, "  {note}")?;
        }
        if args.explain {
            write!(
                out,
                "{}",
                explain(
                    &structure,
                    events.explanation(),
                    events.rejected_text(),
                    args.profile.is_some()
                )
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
    }
    out.flush()?;
    if let Some(path) = args.schema {
        super::write_schema(path, source, &output::schema(&structure))?;
    }
    Ok(())
}

fn explain(st: &Structure, e: &Explanation, rejected: &[Validation], from_profile: bool) -> String {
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
        s += "  structure of a text log is discovered; each candidate needs a score of at least 0.90\n";
    }
    for v in rejected {
        s += &format!(
            "  rejected text header: {:.2}% fit on {} held-out lines (requires at least 90%)\n",
            v.fit.get() * 100.0,
            v.lines
        );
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
    if st.schemas.is_empty() && rejected.is_empty() {
        let text = e.scores.iter().any(|(f, _)| *f == Format::Text);
        s += match text {
            true => "  the discovered text structure fits too few sample lines\n",
            false => "  no text header structure found in the sample\n",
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
            s += &format!("  {:>8}  {}\n", t.events, karde::drain::text(t));
        }
    }
    s
}

/// The score a format needs to be detected (`format::MIN_SCORE`).
const DETECTION_BAR: f32 = 0.9;

fn source(st: &Structure) -> String {
    let compression = match st.source.compression {
        Compression::None => "",
        Compression::Gzip => ", gzip",
        Compression::Zstd => ", zstd",
    };
    format!(
        "source:  {} ({}{compression})\n",
        st.source.name, st.source.encoding
    )
}

fn quick_summary(sample: &Preview) -> String {
    let st = &sample.structure;
    let mut s = source(st);
    s += &format!(
        "preview: {} sampled lines ({} from start, {} from later regions, {} excluded)\n",
        sample.lines,
        sample.lines - sample.additional_lines,
        sample.additional_lines,
        sample.explanation.excluded
    );
    s += "         Sample only. Other layouts may be missed. Run inspect without --quick for counts and templates.\n";
    if st.schemas.is_empty() {
        s += "format:  not detected in sample\n";
    }
    for (i, schema) in st.schemas.iter().enumerate() {
        s += &format!(
            "\nschema {i}: {} (sample confidence {:.2})\n",
            output::format_name(schema.format),
            schema.confidence.get()
        );
        s += &fields(schema);
    }
    s
}

/// Match the file-level decision in text and JSON reports (#466).
fn file_format(st: &Structure, counts: Counts) -> Option<&'static str> {
    let schema = st.schemas.first()?;
    // No format fits most lines (#336): naming the first schema's format would mislead.
    // One schema that does cover most lines is the file's format; the rest (a banner, foreign
    // lines) stays raw and is counted (#445).
    // Only a schema that itself passes the detection bar: one with confidence 0.00 and 0 % fit
    // on its sample must not be named the file's format.
    let dominant = st.mixed
        && st.schemas.len() == 1
        && counts.structured > counts.raw
        && schema.confidence.get() >= DETECTION_BAR
        && schema
            .validation
            .is_none_or(|v| v.fit.get() >= DETECTION_BAR);
    Some(if st.mixed && !dominant {
        "mixed"
    } else {
        output::format_name(schema.format)
    })
}

fn summary(st: &Structure, counts: Counts) -> String {
    let mut s = source(st);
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
    if file_format(st, counts) == Some("mixed") {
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
    if st.mixed {
        s += &format!(
            "         covers {:.0}% of the lines, the rest stays raw\n",
            counts.structured as f64 / total as f64 * 100.0
        );
    }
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
