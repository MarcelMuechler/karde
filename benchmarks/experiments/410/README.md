# .NET Simple Console body boundaries (#410)

The sample generator runs .NET 10.0.0's Simple Console formatter. The default
multiline output starts a record with its level, category and event ID. The
formatter writes scopes, message lines and exception lines with the same
padding. Scopes have an additional marker. The formatter can also write a
timestamp, ANSI level colors or the entire event on one line.
[SimpleConsoleFormatter at .NET v10.0.0](https://github.com/dotnet/runtime/blob/v10.0.0/src/libraries/Microsoft.Extensions.Logging.Console/src/SimpleConsoleFormatter.cs)

| Generated case | Current Loglens result |
| --- | --- |
| Default, ANSI and timestamp | Three events. The category with its ID is the message field. The rendered message is in continuation. |
| Single line | Three events. Each message field contains the category, ID and rendered message. |
| Scope with multiline message and exception | The scope and two message lines are in continuation. The exception line becomes a separate text event. |
| Exception only | The header and indented exception each become a text event. |

The default case produces one template, `Example.Service[<*>]`, for all three
events, so the two distinct message shapes do not influence template mining.
Single-line output produces two templates with the variable route and status
numbers captured. Replaying a saved schema produces the same event JSON for
the default, single-line and scoped multiline cases. The exported Regex and
Grok patterns describe the first line's colon boundary. To capture a body,
a consumer would also need to assemble a record from physical lines.

Two pairs of emitted logs are byte-identical. An exception-only call and a
message equal to that exception's rendering produce the same record. A
scope-only call and a message starting with the same scope marker also
produce the same record. A rule that promotes the first indented line would
assign message semantics to a scope or exception for one member of each
pair.

Start any format-specific implementation with header and rendered body
boundaries. It can keep the exception with its event without claiming which
body lines came from the logger's message argument. Adding body-based
template mining would need an explicit profile representation and tests
for replay and exports. For producers that can choose their output format,
a structured console formatter is an alternative when separate message and
exception values are required.

## Reproduce

From the repository root, copy the generator into a writable directory.
Make the .NET SDK 10.0.100 image available locally before running the container
without network access.

```sh
work=$(mktemp -d)
cp benchmarks/experiments/410/{ConsoleCases.csproj,Program.cs} "$work/"
docker run --rm --network none --user "$(id -u):$(id -g)" \
  -e HOME=/tmp -e DOTNET_CLI_HOME=/tmp -e DOTNET_NOLOGO=1 \
  -v "$work:/work" -w /work \
  mcr.microsoft.com/dotnet/sdk@sha256:c7445f141c04f1a6b454181bd098dcfa606c61ba0bd213d0a702489e5bd4cd71 \
  sh -ec '
    dotnet build --nologo --verbosity quiet
    for mode in default exception text scope arrow multiline single ansi timestamp; do
      dotnet bin/Debug/net10.0/ConsoleCases.dll "$mode" > "$mode.log"
    done
    cmp exception.log text.log
    cmp scope.log arrow.log
  '
cargo build --locked --release --bin loglens
for mode in default multiline single; do
  target/release/loglens parse "$work/$mode.log" --params \
    --schema "$work/$mode.schema.json" > "$work/$mode.jsonl"
  target/release/loglens parse "$work/$mode.log" --params \
    --profile "$work/$mode.schema.json" > "$work/$mode.replay.jsonl"
  cmp "$work/$mode.jsonl" "$work/$mode.replay.jsonl"
done
target/release/loglens export "$work/default.schema.json" --format regex
target/release/loglens export "$work/default.schema.json" --format grok
```
