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

## Copies over the network (`gannet-bench serve`, `pull`)

Copies a folder with gannet's own engine, in turns plain and encrypted. On one PC, or
two:

```sh
cargo run --release -p gannet-bench -- serve --dir D:\reel --listen 0.0.0.0:7790
cargo run --release -p gannet-bench -- pull --from 192.168.1.20:7790 --to E:\bench-copy --streams 1,4
```

`serve` offers the folder to anyone who can reach the port, until it is stopped. The
folder given with `--to` must not exist; what is copied there is deleted after each run.
Columns: `connection, streams, run, mb_per_s, sender_cpu_s_per_gb,
receiver_cpu_s_per_gb` (processor time on Linux only, the sender's with `--sender-pid`).
Use more data than the disk's write cache takes, or little enough that it always fits.
