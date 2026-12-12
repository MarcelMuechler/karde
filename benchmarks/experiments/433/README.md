# Sample-only inspection (#433)

Local Linux release build on tmpfs. Generate a file by repeating the following
JSON line, padded on the right with spaces to 127 bytes plus LF, to the desired size.

    {"level":"info","message":"request completed","id":1234}

Launch `target/release/karde inspect FILE` with and without `--quick` from Python
with stdout piped. Measure monotonic time through the first stdout readline,
drain stdout, then use waitid with WNOWAIT to read /proc/PID/io before reaping.
The rchar counter includes process startup and buffered reads, not just file data.
Times are medians of three runs except for one full 2 GiB scan.

| Input | Mode | First line | rchar (bytes) |
| --- | --- | ---: | ---: |
| 1 MiB | quick | 19.5 ms | 1,094,728 |
| 1 MiB | full | 25.4 ms | 1,684,552 |
| 2 GiB | quick | 24.5 ms | 1,325,973 |
| 2 GiB | full | 12,027 ms | 2,148,350,918 |

Full inspection also reads discovery regions. A preview avoids the subsequent
event scan. These measurements cover short, uniform JSON records on memory-backed
storage. They do not predict cold disk, pipe or decompression latency.
