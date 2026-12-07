# Fuzzing

Coverage-guided fuzzing of discovery and profile parsing, run by hand before a release (#310).
Needs a nightly toolchain and `cargo install cargo-fuzz`.

```
mkdir -p fuzz/corpus/discover
cp tests/golden/*.log fuzz/corpus/discover/
cargo +nightly fuzz run discover -- -max_total_time=600 -max_len=16384 -timeout=10
cargo +nightly fuzz run profile -- -max_total_time=600 -max_len=16384 -timeout=10
```

For `profile`, a useful seed is a `*.schema.json`, a NUL byte and the matching log.
A finding becomes a normal regression test next to the fix.
