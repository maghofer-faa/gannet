# Benchmarks

## Disk engine (`gannet-bench disk`)

Measures unbuffered write and read throughput for a set of files with two
engines:

- `threads`: N OS threads, each doing synchronous unbuffered I/O
  (`DirectFile`, one request in flight per thread).
- `compio`: completion-based I/O (IOCP on Windows, io_uring on Linux) via
  compio, with `--files-in-flight` files per thread and `--qd` blocks in
  flight per file.

Writes preallocate, write aligned blocks, truncate to the exact size and fsync,
like the receiver will. The first line on stderr says whether the volume
really accepted unbuffered I/O (`mode Unbuffered`).

```sh
cargo run --release -p gannet-bench -- disk --dir D:\gannet-bench --files 300
```

Sweeps: `scripts/disk-sweep.ps1` (Windows) and `scripts/disk-sweep.sh`
(Linux) run a fixed matrix for DPX-like frames (300 x 12 MiB) and large files
(4 x 2 GiB) and append rows to a CSV.

Columns: `engine, phase, files, size, block, threads, files_in_flight, qd,
secs, mib_per_s, files_per_s`.

The network benchmark and the robocopy/SMB comparison come in later steps.
