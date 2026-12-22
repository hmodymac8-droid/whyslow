//! whyslow — explains in plain words why your Linux machine is slow right now.

mod analyze;
mod gpu;
mod report;
mod sample;
mod ui;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "\
whyslow — explains why your Linux machine is slow right now

USAGE
    whyslow              live dashboard
    whyslow --once       sample for a moment, print a report, exit
    whyslow --json       same, as JSON

OPTIONS
    -o, --once           one-shot report (default when output isn't a terminal)
    -j, --json           JSON output (implies --once)
    -i, --interval SECS  sampling interval (default 1 live, 2 one-shot)
    -h, --help           show this help
    -V, --version        show version

EXIT STATUS (one-shot)
    0 nothing wrong · 1 something is mildly slowing the system · 2 seriously slow

Run with sudo to attribute disk I/O to system services.";

enum Mode {
    Live,
    Once,
    Json,
}

fn main() -> ExitCode {
    let mut mode = None;
    let mut interval: Option<f64> = None;
    let mut args = std::env::args().skip(1);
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
            "-j" | "--json" => mode = Some(Mode::Json),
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

    let mode = mode.unwrap_or(if std::io::stdout().is_terminal() { Mode::Live } else { Mode::Once });
    let res = match mode {
        Mode::Live => ui::run(Duration::from_secs_f64(interval.unwrap_or(1.0))).map(|_| ExitCode::SUCCESS),
        Mode::Once | Mode::Json => one_shot(Duration::from_secs_f64(interval.unwrap_or(2.0)), matches!(mode, Mode::Json)),
    };
    match res {
        Ok(code) => code,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("whyslow: {e}");
            ExitCode::from(3)
        }
    }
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
