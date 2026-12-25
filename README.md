<p align="center"><img src="assets/logo-penguin.jpg" alt="whyslow logo" width="600"></p>

# whyslow

**Explains in plain words why your Linux machine is slow right now, or was an hour ago.**

`htop` shows you numbers. `whyslow` tells you what they mean.

![The whyslow dashboard during a cargo build](assets/screenshot.svg)

## What it does

- **Measures waiting, not busyness.** It uses the kernel's Pressure Stall Information (PSI),
  which records how long programs were stuck waiting for the CPU, memory or disk.
- **Names the app.** A browser's 20 processes are one row. A program that another app
  started, such as a game from a launcher, gets its own.
- **Finds the less obvious causes:** one thread stuck at single-core speed, swap thrashing,
  a saturated disk, a CPU slowing down from heat, an app hitting a container memory limit,
  a GPU at its limit, a VM short of CPU.
- **Remembers.** A small background recorder can save slowdowns and notify you about serious ones.
- **Stays small.** One binary of about 1 MB that only reads `/proc` and `/sys`.

## Install

**Ready-made binary:** download the archive from the
[latest release](https://github.com/hmodymac8-droid/whyslow/releases/latest), unpack it and put
`whyslow` somewhere on your `PATH`, such as `~/.local/bin`.

**With Rust 1.88 or newer:**

```
cargo install --git https://github.com/hmodymac8-droid/whyslow
```

## Use

```
whyslow                  live dashboard
whyslow --once           look for 2 seconds, print a report, exit
whyslow --since 1h       what slowed the machine down in the last hour
whyslow -- ./game        run a program, then say what held it back
whyslow --json           the report as JSON
```

In the dashboard, pick a program with `↑` `↓`, then press `r` to lower its priority, `z` to
freeze or continue it, or `x` to close it. It always asks first, and refuses to freeze or close
your desktop session. Press `?` for help.

Run it with `sudo` to see which system services are using the disk.

### History

```
whyslow --install-service      start recording now and at every login
whyslow --uninstall-service    stop
```

This runs a systemd user service that takes a sample every 5 seconds. Slowdowns are kept for two
weeks in `~/.local/state/whyslow/history.jsonl` and never leave your machine. You get a desktop
notification for serious ones, at most once every 10 minutes per cause.

### Games on Steam

Set the game's launch options to `whyslow -- %command%`, play, then run `whyslow --last-run`.

### In scripts

`--once` exits with `0` when nothing is wrong, `1` when something is mildly slow and `2` when it
is seriously slow.

## Limits

- Needs Linux 4.20 or newer with PSI turned on. Without PSI it falls back to usage numbers,
  which are less precise.
- GPU usage works with AMD (amdgpu) and NVIDIA's own driver. NVIDIA support hasn't been tested
  on real hardware yet, so reports are welcome. Intel GPUs aren't supported.
- It doesn't look at the network.

## Code

| File | Role |
|---|---|
| `src/sample.rs`, `src/gpu.rs` | read raw counters and work out which app a process belongs to |
| `src/analyze.rs` | turns two samples into rates, and rates into findings (all the rules) |
| `src/ui.rs`, `src/act.rs` | the dashboard, and what it can do to a program |
| `src/history.rs` | the recorder, `--since` and notifications |
| `src/watch.rs` | `whyslow -- COMMAND` |
| `src/report.rs` | `--once` and `--json` output |

## License

MIT
