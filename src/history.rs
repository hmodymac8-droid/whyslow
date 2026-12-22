//! The background recorder and `--since`. Slowdowns are stored as JSON lines:
//! an event is appended when it starts, about once a minute while it lasts, and
//! when it ends. The last line for an id wins, so a crash loses at most a minute.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::analyze::{Finding, Pressure, Resource, Severity, diagnose, metrics};
use crate::sample::Sampler;

const KEEP_SECS: u64 = 14 * 86_400;
const MAX_BYTES: u64 = 5 << 20;
const HEARTBEAT: u64 = 60;
/// A problem must last this many samples to count, and be gone as long to end.
const CONFIRM: u32 = 2;
const NOTIFY_COOLDOWN: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub start: u64,
    pub end: u64,
    pub done: bool,
    pub severity: Severity,
    pub resource: Resource,
    pub title: String,
    pub detail: String,
    pub advice: String,
}

pub fn state_dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .ok_or_else(|| io::Error::other("neither XDG_STATE_HOME nor HOME is set"))?;
    Ok(base.join("whyslow"))
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

// ───────────────────────────── tracking ─────────────────────────────

struct Open {
    event: Event,
    score: f64,
    seen: u32,
    missed: u32,
    written: u64,
}

/// Turns a stream of findings into events, one at a time per resource.
#[derive(Default)]
struct Tracker {
    open: Vec<Open>,
}

impl Tracker {
    /// Returns the events that need writing.
    fn update(&mut self, findings: &[Finding], t: u64) -> Vec<Event> {
        let mut out = Vec::new();
        for o in &mut self.open {
            o.missed += 1;
        }
        let mut handled: Vec<Resource> = Vec::new();
        for f in findings.iter().filter(|f| f.severity > Severity::Info) {
            if handled.contains(&f.resource) {
                continue; // findings are sorted worst first
            }
            handled.push(f.resource);
            let event = || Event {
                id: format!("{t}-{:?}", f.resource).to_lowercase(),
                start: t,
                end: t,
                done: false,
                severity: f.severity,
                resource: f.resource,
                title: f.title.clone(),
                detail: f.detail.clone(),
                advice: f.advice.clone(),
            };
            let Some(o) = self.open.iter_mut().find(|o| o.event.resource == f.resource) else {
                self.open.push(Open { event: event(), score: f.score, seen: 1, missed: 0, written: 0 });
                continue;
            };
            o.seen += 1;
            o.missed = 0;
            o.event.end = t;
            let worse = f.severity > o.event.severity;
            // Describe the event by its worst moment.
            if worse || (f.severity == o.event.severity && f.score > o.score) {
                o.event = Event { id: o.event.id.clone(), start: o.event.start, ..event() };
                o.score = f.score;
            }
            if o.seen >= CONFIRM && (o.written == 0 || worse || t >= o.written + HEARTBEAT) {
                o.written = t;
                out.push(o.event.clone());
            }
        }
        self.open.retain_mut(|o| {
            if o.missed < CONFIRM {
                return true;
            }
            if o.written > 0 {
                o.event.done = true;
                out.push(o.event.clone());
            }
            false
        });
        out
    }

    fn finish(self) -> Vec<Event> {
        self.open.into_iter().filter(|o| o.written > 0).map(|o| Event { done: true, ..o.event }).collect()
    }
}

// ───────────────────────────── storage ─────────────────────────────

/// Last line per id wins; unreadable lines (a torn write) are skipped.
fn parse(reader: impl BufRead) -> Vec<Event> {
    let mut by_id: HashMap<String, Event> = HashMap::new();
    for line in reader.lines().map_while(Result::ok) {
        if let Ok(e) = serde_json::from_str::<Event>(&line) {
            by_id.insert(e.id.clone(), e);
        }
    }
    let mut v: Vec<Event> = by_id.into_values().collect();
    v.sort_by(|a, b| a.start.cmp(&b.start).then(a.id.cmp(&b.id)));
    v
}

fn load() -> io::Result<Vec<Event>> {
    match File::open(state_dir()?.join("history.jsonl")) {
        Ok(f) => Ok(parse(BufReader::new(f))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn append(events: &[Event]) -> io::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let mut buf = String::new();
    for e in events {
        buf += &serde_json::to_string(e)?;
        buf.push('\n');
    }
    OpenOptions::new().create(true).append(true).open(state_dir()?.join("history.jsonl"))?.write_all(buf.as_bytes())
}

/// Drop superseded lines and anything older than two weeks.
fn compact() -> io::Result<()> {
    let cutoff = now().saturating_sub(KEEP_SECS);
    let dir = state_dir()?;
    let mut text = String::new();
    for e in load()?.iter().filter(|e| e.end >= cutoff) {
        text += &serde_json::to_string(e)?;
        text.push('\n');
    }
    let tmp = dir.join("history.jsonl.tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, dir.join("history.jsonl"))
}

// ───────────────────────────── recorder ─────────────────────────────

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub fn record(interval: Duration, notify: bool) -> io::Result<ExitCode> {
    let dir = state_dir()?;
    fs::create_dir_all(&dir)?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("lock"))?;
    // SAFETY: a valid descriptor, held open until this function returns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::other("the recorder is already running"));
    }
    // SAFETY: the handler only stores to an atomic, which is signal-safe.
    unsafe {
        let h = on_stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, h);
        libc::signal(libc::SIGINT, h);
    }
    compact()?;
    let mut compacted = Instant::now();

    let mut sampler = Sampler::new();
    sampler.watch_disk_temps();
    let mut tracker = Tracker::default();
    let mut notifier = Notifier { on: notify, last: HashMap::new(), children: Vec::new() };
    let mut prev = sampler.snapshot();
    eprintln!("whyslow: recording slowdowns to {}", dir.join("history.jsonl").display());
    while !STOP.load(Ordering::Relaxed) {
        std::thread::sleep(interval);
        let next = sampler.snapshot();
        // After suspend the gap is meaningless; start over from here.
        let gap = next.at.duration_since(prev.at) > interval * 4;
        let m = metrics(&prev, &next, sampler.page_size, sampler.clk_tck);
        prev = next;
        if gap {
            continue;
        }
        let events = tracker.update(&diagnose(&m, Pressure::from(&m)), now());
        if let Err(e) = append(&events) {
            eprintln!("whyslow: can't write history: {e}");
        }
        for e in events.iter().filter(|e| !e.done && e.severity == Severity::Bad) {
            notifier.send(e);
        }
        notifier.reap();
        let size = fs::metadata(dir.join("history.jsonl")).map_or(0, |m| m.len());
        if compacted.elapsed() > Duration::from_secs(86_400) || (size > MAX_BYTES && compacted.elapsed() > Duration::from_secs(3600)) {
            compact()?;
            compacted = Instant::now();
        }
    }
    append(&tracker.finish())?;
    Ok(ExitCode::SUCCESS)
}

struct Notifier {
    on: bool,
    last: HashMap<String, Instant>,
    children: Vec<Child>,
}

impl Notifier {
    fn send(&mut self, e: &Event) {
        let key = format!("{:?}", e.resource);
        if !self.on || self.last.get(&key).is_some_and(|t| t.elapsed() < NOTIFY_COOLDOWN) {
            return;
        }
        self.last.insert(key, Instant::now());
        let child = Command::new("notify-send")
            .args(["--app-name=whyslow", "--icon=dialog-warning", "--", &e.title, &e.advice])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match child {
            Ok(c) => self.children.push(c),
            Err(err) => eprintln!("whyslow: can't show notifications (notify-send: {err})"),
        }
    }

    fn reap(&mut self) {
        self.children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    }
}

// ───────────────────────────── --since ─────────────────────────────

/// "45s", "30m", "2h", "3d"; a bare number means minutes.
pub fn parse_span(s: &str) -> Option<u64> {
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n: u64 = s[..split].parse().ok()?;
    let unit = match &s[split..] {
        "s" => 1,
        "" | "m" | "min" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.checked_mul(unit).filter(|v| *v > 0)
}

pub fn span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", (secs + 30) / 60),
        3600..86_400 => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
        _ => format!("{} d {} h", secs / 86_400, secs % 86_400 / 3600),
    }
}

/// Local (year, day of year, "HH:MM", "Mon 22 Dec").
fn local(t: u64) -> (i32, i32, String, String) {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = t as libc::time_t;
    // SAFETY: tm is plain data for which all-zero is valid, and both pointers are live locals.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    let day = DAYS.get(tm.tm_wday as usize).unwrap_or(&"");
    let month = MONTHS.get(tm.tm_mon as usize).unwrap_or(&"");
    (tm.tm_year, tm.tm_yday, format!("{:02}:{:02}", tm.tm_hour, tm.tm_min), format!("{day} {} {month}", tm.tm_mday))
}

fn recorder_running() -> bool {
    let Ok(f) = state_dir().and_then(|d| File::open(d.join("lock"))) else { return false };
    // SAFETY: a valid descriptor; if the lock is taken here it is released when `f` closes.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

pub fn show(since: u64, json: bool) -> io::Result<ExitCode> {
    let t = now();
    let events: Vec<Event> = load()?.into_iter().filter(|e| e.end >= t.saturating_sub(since)).collect();
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, &events)?;
        writeln!(out)?;
        return Ok(ExitCode::SUCCESS);
    }
    let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let paint = |c: &str, s: &str| if color { format!("\x1b[{c}m{s}\x1b[0m") } else { s.to_string() };
    let running = recorder_running();
    writeln!(out)?;
    if events.is_empty() {
        writeln!(out, " No slowdowns recorded in the last {}.", span(since))?;
    }
    let today = local(t);
    let mut day = (today.0, today.1);
    for e in &events {
        let (y, d, clock, date) = local(e.start);
        if (y, d) != day {
            writeln!(out, " {}\n", paint("1;4", &date))?;
            day = (y, d);
        }
        let c = if e.severity == Severity::Bad { "1;31" } else { "1;33" };
        let ongoing = !e.done && running && t.saturating_sub(e.end) <= HEARTBEAT * 2;
        let len = if ongoing { format!("ongoing, {} so far", span(t - e.start)) } else { format!("lasted {}", span((e.end - e.start).max(1))) };
        writeln!(out, " {} {}  {}  {}", paint(c, "●"), clock, paint("1", &e.title), paint("2", &format!("({len})")))?;
        for l in crate::report::wrap(&e.detail, 70) {
            writeln!(out, "          {l}")?;
        }
        writeln!(out)?;
    }
    if !running {
        writeln!(out, " {}", paint("33", "The recorder isn't running, so new slowdowns aren't being saved.\n Turn it on with: whyslow --install-service"))?;
    }
    Ok(ExitCode::SUCCESS)
}

// ───────────────────────────── systemd service ─────────────────────────────

fn unit_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| io::Error::other("HOME is not set"))?;
    Ok(base.join("systemd/user/whyslow.service"))
}

fn systemctl(args: &[&str]) -> io::Result<()> {
    let st = Command::new("systemctl").arg("--user").args(args).status()?;
    if st.success() { Ok(()) } else { Err(io::Error::other(format!("systemctl --user {} failed", args.join(" ")))) }
}

pub fn install_service() -> io::Result<ExitCode> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return Err(io::Error::other("run this as your normal user, without sudo"));
    }
    let exe = std::env::current_exe()?;
    // systemd expands % and $ and splits on quotes, so escape them.
    let exe = exe.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$");
    let unit = include_str!("../contrib/whyslow.service").replace("ExecStart=/usr/bin/whyslow", &format!("ExecStart=\"{exe}\""));
    let path = unit_path()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&path, unit)?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "whyslow.service"])?;
    systemctl(&["restart", "whyslow.service"])?;
    println!("The recorder is running and will start when you log in.\nSee what it caught with: whyslow --since 1h\nTurn it off with:         whyslow --uninstall-service");
    Ok(ExitCode::SUCCESS)
}

pub fn uninstall_service() -> io::Result<ExitCode> {
    systemctl(&["disable", "--now", "whyslow.service"])?;
    match fs::remove_file(unit_path()?) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    systemctl(&["daemon-reload"])?;
    println!("The recorder is off. Past events are still in {}", state_dir()?.join("history.jsonl").display());
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(severity: Severity, score: f64, title: &str) -> Finding {
        Finding { severity, resource: Resource::Memory, culprit: None, title: title.into(), detail: String::new(), advice: String::new(), score }
    }

    #[test]
    fn a_blip_is_not_an_event() {
        let mut t = Tracker::default();
        assert!(t.update(&[finding(Severity::Bad, 50.0, "x")], 100).is_empty());
        assert!(t.update(&[], 105).is_empty());
        assert!(t.update(&[], 110).is_empty());
        assert!(t.open.is_empty());
    }

    #[test]
    fn an_event_is_described_by_its_worst_moment() {
        let mut t = Tracker::default();
        t.update(&[finding(Severity::Mild, 10.0, "mild")], 100);
        assert_eq!(t.update(&[finding(Severity::Mild, 11.0, "mild")], 105).len(), 1);
        let up = t.update(&[finding(Severity::Bad, 60.0, "bad")], 110);
        assert_eq!((up[0].title.as_str(), up[0].start), ("bad", 100));
        t.update(&[finding(Severity::Mild, 10.0, "mild")], 115);
        t.update(&[], 120);
        let end = t.update(&[], 125);
        assert_eq!((end[0].title.as_str(), end[0].start, end[0].end, end[0].done), ("bad", 100, 115, true));
    }

    #[test]
    fn last_line_wins_and_torn_lines_are_skipped() {
        let mut t = Tracker::default();
        t.update(&[finding(Severity::Bad, 1.0, "a")], 100);
        let mut e = t.update(&[finding(Severity::Bad, 1.0, "a")], 105).remove(0);
        let first = serde_json::to_string(&e).unwrap();
        e.done = true;
        let text = format!("{first}\n{}\n{{\"id\":\"tor", serde_json::to_string(&e).unwrap());
        assert_eq!(parse(text.as_bytes()), vec![e]);
    }

    #[test]
    fn spans() {
        assert_eq!(parse_span("30m"), Some(1800));
        assert_eq!(parse_span("2h"), Some(7200));
        assert_eq!(parse_span("45"), Some(2700));
        assert_eq!(parse_span("0h"), None);
        assert_eq!(parse_span("1y"), None);
        assert_eq!(parse_span("99999999999999999999d"), None);
        assert_eq!(span(3700), "1 h 1 min");
    }
}
