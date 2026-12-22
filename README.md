<p align="center"><img src="assets/logo.jpg" alt="whyslow logo" width="600"></p>

# whyslow

**Explains in plain words why your Linux machine is slow right now.**

`htop` shows you numbers. `whyslow` tells you what they mean:

```
 ● firefox is eating the CPU
   Programs are waiting for a free CPU 59% of the time; all 12 cores are 100%
   busy. Biggest users: firefox (9 cores, 14 procs) and Vesktop (26% of a core).
   → Close or pause firefox, or lower its priority: renice -n 10 -p 4121 4380
```

## Why it's different

- **Measures real slowness, not just busyness.** It uses the kernel's Pressure Stall
  Information (PSI), which records how long tasks actually *waited* for CPU, memory
  or disk. A 100% busy CPU that nobody is waiting on is not reported as a problem.
- **Names the culprit by app, not by PID.** Processes are grouped by their systemd/cgroup
  scope, so 20 browser renderers show up as one "firefox" row. Anything started from
  a terminal stands on its own.
- **Per-app stall times.** Shows which app is *waiting* the most (cgroup PSI), not only
  which one is using the most.
- **Covers the less obvious causes:** single-core bottlenecks, swap thrashing, processes
  blocked on disk, thermal throttling (temperature, clock speed and throttle counters),
  a GPU-bound game, and VM CPU steal.
- **Small and fast:** a ~0.9 MB Rust binary using ~3 MB RAM, about 10 ms of
  CPU per sample, reading only `/proc` and `/sys`.

## Usage

```
whyslow              live dashboard (q quit · p pause · s sort · +/- speed · ? help)
whyslow --once       sample for 2 s, print a report, exit
whyslow --json       machine-readable report
whyslow -i 0.5       custom sampling interval
```

`--once` exit codes: `0` fine, `1` mildly slow, `2` seriously slow, so it can be used in
scripts, e.g. `whyslow --once -i 5 || notify-send "$(whyslow --once | head -2)"`.

Run with `sudo` to see per-program disk I/O for system services (the kernel hides other
users' I/O counters).

## Install

```
cargo install --path .
```

Requires Linux 4.20+ with PSI enabled (default on Fedora, Arch, Ubuntu 22.04+).
Without PSI it still works and falls back to utilization-based rules.

## Layout

| file | role |
|---|---|
| `src/sample.rs` | reads raw counters from `/proc` and `/sys`, resolves app names from cgroups |
| `src/analyze.rs` | turns two snapshots into rates, and rates into findings (all the rules) |
| `src/ui.rs` | ratatui live dashboard |
| `src/report.rs` | `--once` text and `--json` output |

## License

MIT
