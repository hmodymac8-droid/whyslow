//! whyslow — explains in plain words why your Linux machine is slow right now.

mod act;
mod analyze;
mod gpu;
mod history;
mod report;
mod sample;
mod ui;
mod watch;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "\
whyslow — explains why your Linux machine is slow right now

USAGE
    whyslow                 live dashboard
    whyslow --once          sample for a moment, print a report, exit
    whyslow --since 1h      what slowed the machine down in the last hour
    whyslow -- COMMAND      run a game or program, then say what held it back

OPTIONS
    -o, --once              one-shot report (default when output isn't a terminal)
    -j, --json              JSON output, for --once or --since
    -i, --interval SECS     sampling interval (default 1 live, 2 one-shot, 5 recording)
        --last-run          show the report of the last watched program again
    -h, --help              show this help
    -V, --version           show version

HISTORY (needed for --since)
    --install-service       record slowdowns in the background from login
    --uninstall-service     stop recording
    --record                record in the foreground
    --no-notify             with --record: no desktop notifications

STEAM
    Set a game's launch options to:  whyslow -- %command%
    After playing, run:              whyslow --last-run

EXIT STATUS (one-shot)
    0 nothing wrong · 1 something is mildly slowing the system · 2 seriously slow

Run with sudo to attribute disk I/O to system services.";

enum Mode {
    Live,
    Once,
    Since(u64),
    Record,
    Watch(Vec<String>),
}

fn main() -> ExitCode {
    let mut mode = None;
    let mut json = false;
    let mut notify = true;
    let done = |r: std::io::Result<ExitCode>| r.unwrap_or_else(fail);
    let mut interval: Option<f64> = None;
    let mut args = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned());
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("whyslow {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "-o" | "--once" => mode = Some(Mode::Once),
            "-j" | "--json" => json = true,
            "--record" => mode = Some(Mode::Record),
            "--no-notify" => notify = false,
            "--since" => match args.next().as_deref().and_then(history::parse_span) {
                Some(s) => mode = Some(Mode::Since(s)),
                None => return usage("--since needs a length of time such as 30m, 2h or 3d"),
            },
            "--last-run" => return done(watch::last_run()),
            "--install-service" => return done(history::install_service()),
            "--uninstall-service" => return done(history::uninstall_service()),
            "--" => {
                let cmd: Vec<String> = args.by_ref().collect();
                if cmd.is_empty() {
                    return usage("give a command to run after --");
                }
                mode = Some(Mode::Watch(cmd));
            }
            "-i" | "--interval" => match args.next().and_then(|v| v.parse::<f64>().ok()) {
                Some(v) if (0.2..=60.0).contains(&v) => interval = Some(v),
                _ => return usage("--interval needs a number of seconds between 0.2 and 60"),
            },
            other => return usage(&format!("unknown option '{other}'")),
        }
    }
    if !std::path::Path::new("/proc/stat").exists() {
        eprintln!("whyslow: /proc is not available; this tool needs Linux.");
        return ExitCode::from(3);
    }

    let secs = |default: f64| Duration::from_secs_f64(interval.unwrap_or(default));
    let mode = mode.unwrap_or(if json || !std::io::stdout().is_terminal() { Mode::Once } else { Mode::Live });
    done(match mode {
        Mode::Live => ui::run(secs(1.0)).map(|()| ExitCode::SUCCESS),
        Mode::Once => one_shot(secs(2.0), json),
        Mode::Since(s) => history::show(s, json),
        Mode::Record => history::record(secs(5.0), notify),
        Mode::Watch(cmd) => watch::run(&cmd, secs(1.0)),
    })
}

fn fail(e: std::io::Error) -> ExitCode {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        return ExitCode::SUCCESS;
    }
    eprintln!("whyslow: {e}");
    ExitCode::from(3)
}

fn one_shot(window: Duration, json: bool) -> std::io::Result<ExitCode> {
    let mut s = sample::Sampler::new();
    // The first short look finds busy processes, so their threads are measured
    // from the start of the real window.
    s.snapshot();
    std::thread::sleep(Duration::from_millis(250));
    let a = s.snapshot();
    std::thread::sleep(window);
    let b = s.snapshot();
    let m = analyze::metrics(&a, &b, s.page_size, s.clk_tck);
    let findings = analyze::diagnose(&m, analyze::Pressure::from(&m));
    if json { report::json(&m, &findings)? } else { report::text(&m, &findings)? }
    Ok(match analyze::verdict(&m, &findings).severity {
        analyze::Severity::Info => ExitCode::SUCCESS,
        analyze::Severity::Mild => ExitCode::from(1),
        analyze::Severity::Bad => ExitCode::from(2),
    })
}

fn usage(msg: &str) -> ExitCode {
    eprintln!("whyslow: {msg}\nTry 'whyslow --help'.");
    ExitCode::from(64)
}
