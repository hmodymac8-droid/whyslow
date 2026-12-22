//! `whyslow -- COMMAND`: run a program (usually a game) and report at the
//! end what held it back.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::analyze::{Metrics, bytes, hottest_thread, metrics};
use crate::history::{span, state_dir};
use crate::sample::{Proc, Sampler, Snapshot, TempKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Limit {
    Gpu,
    OneThread,
    Cpu,
    Memory,
    Disk,
    Heat,
    Nothing,
}

const LIMITS: [Limit; 7] = [Limit::Gpu, Limit::OneThread, Limit::Cpu, Limit::Memory, Limit::Disk, Limit::Heat, Limit::Nothing];

impl Limit {
    fn label(self) -> &'static str {
        match self {
            Limit::Gpu => "graphics card",
            Limit::OneThread => "single-core speed",
            Limit::Cpu => "whole CPU",
            Limit::Memory => "memory",
            Limit::Disk => "disk",
            Limit::Heat => "overheating",
            Limit::Nothing => "nothing at its limit",
        }
    }

    fn advice(self) -> &'static str {
        match self {
            Limit::Gpu => "Lower the resolution or graphics settings, or turn on upscaling (FSR, DLSS, XeSS).",
            Limit::OneThread => "One thread can't go any faster. In a game, lower CPU-heavy settings: view distance, crowds, physics, simulation.",
            Limit::Cpu => "It uses every core. Close other programs, or lower CPU-heavy settings.",
            Limit::Memory => "Close other programs (browsers first) before starting it, or lower texture quality.",
            Limit::Disk => "It kept waiting for files. Pause downloads and updates, or move it to a faster drive.",
            Limit::Heat => "The CPU slowed itself down to cool off. Clean the fans and check the airflow.",
            Limit::Nothing => "It had room to spare. If it still felt slow, look at a frame-rate cap, vsync, the network or the program itself.",
        }
    }
}

/// Numbers for the watched program alone, for one sample.
#[derive(Default)]
struct Own {
    cpu: f64,
    thread: Option<(String, f64)>,
    rss: u64,
}

fn classify(m: &Metrics, own: &Own) -> Limit {
    let psi = |v: Option<f64>| v.unwrap_or(0.0);
    // Memory first: swapping also shows up as disk waits.
    if psi(m.psi_mem) >= 10.0 {
        Limit::Memory
    } else if m.throttle_events > 0 {
        Limit::Heat
    } else if m.gpu_busy.is_some_and(|g| g >= 92.0) {
        Limit::Gpu
    } else if m.cpu_util >= 90.0 {
        Limit::Cpu
    } else if own.thread.as_ref().is_some_and(|t| t.1 >= 88.0) {
        Limit::OneThread
    } else if psi(m.psi_io) >= 20.0 {
        Limit::Disk
    } else {
        Limit::Nothing
    }
}

#[derive(Default)]
struct Tally {
    n: u32,
    counts: [u32; LIMITS.len()],
    cpu: f64,
    gpu: f64,
    gpu_n: u32,
    peak_rss: u64,
    peak_temp: f64,
    /// Name and total of the thread that was hottest most often.
    threads: std::collections::HashMap<String, u32>,
}

impl Tally {
    fn add(&mut self, m: &Metrics, own: Own) {
        let limit = classify(m, &own);
        self.n += 1;
        self.counts[limit as usize] += 1;
        self.cpu += own.cpu;
        if let Some(g) = m.gpu_busy {
            self.gpu += g;
            self.gpu_n += 1;
        }
        self.peak_rss = self.peak_rss.max(own.rss);
        let t = m.temps.iter().filter(|t| t.kind == TempKind::Cpu).map(|t| t.celsius).fold(0.0, f64::max);
        self.peak_temp = self.peak_temp.max(t);
        if let (Limit::OneThread, Some((name, _))) = (limit, own.thread) {
            *self.threads.entry(name).or_default() += 1;
        }
    }

    fn share(&self, l: Limit) -> f64 {
        f64::from(self.counts[l as usize]) * 100.0 / f64::from(self.n.max(1))
    }

    /// The main limit, if anything held it back for a meaningful part of the run.
    fn main_limit(&self) -> Limit {
        LIMITS
            .into_iter()
            .filter(|l| *l != Limit::Nothing && self.share(*l) >= 20.0)
            .max_by_key(|l| self.counts[*l as usize])
            .unwrap_or(Limit::Nothing)
    }

    fn report(&self, name: &str, ran: Duration, gpu_known: bool) -> String {
        let mut s = format!("\nwhyslow: {name} ran for {}\n\n", span(ran.as_secs()));
        if self.n < 3 {
            return s + "  Too short to judge. Let it run for at least a few seconds.\n";
        }
        let main = self.main_limit();
        s += &match main {
            Limit::Nothing => "  Nothing held it back for long\n".to_string(),
            l => format!("  Held back mostly by: {}\n", l.label()),
        };
        for l in crate::report::wrap(main.advice(), 74) {
            s += &format!("  {l}\n");
        }
        s += "\n  Share of the time at each limit\n";
        let mut order: Vec<Limit> = LIMITS.into_iter().filter(|l| self.counts[*l as usize] > 0).collect();
        order.sort_by_key(|l| std::cmp::Reverse(self.counts[*l as usize]));
        for l in order {
            let pct = self.share(l);
            s += &format!("    {:<21}{pct:>4.0}%  {}\n", l.label(), "█".repeat((pct / 4.0).round() as usize));
        }
        if let Some((t, _)) = self.threads.iter().max_by_key(|(_, n)| **n) {
            s += &format!("    busiest thread: {t}\n");
        }
        s += &format!("\n  Average CPU {:.1} cores", self.cpu / f64::from(self.n) / 100.0);
        if self.gpu_n > 0 {
            s += &format!(" · GPU {:.0}%", self.gpu / f64::from(self.gpu_n));
        }
        s += &format!(" · most memory {}", bytes(self.peak_rss as f64));
        if self.peak_temp > 0.0 {
            s += &format!(" · hottest CPU {:.0}°C", self.peak_temp);
        }
        s += "\n";
        if !gpu_known {
            s += "  This graphics driver doesn't report usage, so a GPU limit can't be detected.\n";
        }
        s
    }
}

/// `root` and everything it started. Orphans are re-parented to us (see
/// PR_SET_CHILD_SUBREAPER), so walking up the parents always finds them.
fn family(s: &Snapshot, me: i32) -> HashSet<i32> {
    let belongs = |mut pid: i32| {
        for _ in 0..64 {
            match s.procs.get(&pid) {
                Some(p) if p.ppid == me => return true,
                Some(p) if p.ppid > 1 => pid = p.ppid,
                _ => return false,
            }
        }
        false
    };
    s.procs.keys().copied().filter(|p| belongs(*p)).collect()
}

fn own_usage(a: &Snapshot, b: &Snapshot, dt: f64, clk_tck: u64, page: u64) -> Own {
    let per_core = clk_tck as f64 * dt;
    let mut own = Own::default();
    for pid in family(b, std::process::id() as i32) {
        let p: &Proc = &b.procs[&pid];
        own.rss += p.rss_pages * page;
        let Some(q) = a.procs.get(&pid).filter(|q| q.starttime == p.starttime) else { continue };
        own.cpu += p.ticks.saturating_sub(q.ticks) as f64 * 100.0 / per_core;
        if let Some(h) = hottest_thread(q, p, per_core)
            && own.thread.as_ref().is_none_or(|t| t.1 < h.cpu) {
                let name = if h.thread == h.process { h.process } else { format!("{} in {}", h.thread, h.process) };
                own.thread = Some((name, h.cpu));
            }
    }
    own
}

static TERM: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    TERM.store(true, Ordering::Relaxed);
}

extern "C" fn on_int(_: libc::c_int) {}

pub fn run(cmd: &[String], interval: Duration) -> io::Result<ExitCode> {
    let name = cmd[0].rsplit('/').next().unwrap_or(&cmd[0]).to_string();
    // SAFETY: handlers only touch an atomic. Ctrl-C reaches the program through
    // the terminal; we just have to outlive it to print the report. Handlers
    // (unlike SIG_IGN) are reset by exec, so the program isn't affected.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1);
        libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_int as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGQUIT, on_int as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
    let child = match Command::new(&cmd[0]).args(&cmd[1..]).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("whyslow: can't start {}: {e}", cmd[0]);
            return Ok(ExitCode::from(if e.kind() == io::ErrorKind::NotFound { 127 } else { 126 }));
        }
    };
    let pid = child.id() as i32;
    let started = Instant::now();
    let mut sampler = Sampler::new();
    let mut prev = sampler.snapshot();
    let mut tally = Tally::default();
    let status = loop {
        if let Some(st) = reap(pid) {
            break st;
        }
        if TERM.swap(false, Ordering::Relaxed) {
            // SAFETY: the child hasn't been reaped, so the pid is still its own.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        std::thread::sleep(Duration::from_millis(100));
        if prev.at.elapsed() < interval {
            continue;
        }
        let next = sampler.snapshot();
        let dt = next.at.duration_since(prev.at).as_secs_f64();
        let m = metrics(&prev, &next, sampler.page_size, sampler.clk_tck);
        tally.add(&m, own_usage(&prev, &next, dt, sampler.clk_tck, sampler.page_size));
        prev = next;
    };
    let text = tally.report(&name, started.elapsed(), tally.gpu_n > 0);
    eprint!("{text}");
    // Launchers such as Steam hide the output, so keep a copy.
    if let Err(e) = state_dir().and_then(|d| fs::create_dir_all(&d).and_then(|()| fs::write(d.join("last-run.txt"), &text))) {
        eprintln!("whyslow: can't save the report: {e}");
    }
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    Ok(ExitCode::from(code.clamp(0, 255) as u8))
}

/// Collect every finished child (including adopted orphans); `Some` once `main` is done.
fn reap(main: i32) -> Option<std::process::ExitStatus> {
    loop {
        let mut st = 0;
        // SAFETY: `st` is a valid out-pointer.
        match unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) } {
            p if p == main => return Some(std::process::ExitStatus::from_raw(st)),
            p if p > 0 => {}
            _ => return None,
        }
    }
}

pub fn last_run() -> io::Result<ExitCode> {
    match fs::read_to_string(state_dir()?.join("last-run.txt")) {
        Ok(s) => print!("{s}"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => println!("No program has been watched yet. Try: whyslow -- COMMAND"),
        Err(e) => return Err(e),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_real_limit() {
        let gpu = Metrics { gpu_busy: Some(98.0), ..Default::default() };
        let busy = || Own { thread: Some(("Main".into(), 97.0)), ..Default::default() };
        assert_eq!(classify(&gpu, &busy()), Limit::Gpu);
        assert_eq!(classify(&Metrics { gpu_busy: Some(60.0), ..Default::default() }, &busy()), Limit::OneThread);
        assert_eq!(classify(&Metrics { psi_mem: Some(30.0), psi_io: Some(60.0), ..Default::default() }, &Own::default()), Limit::Memory);
        assert_eq!(classify(&Metrics::default(), &Own::default()), Limit::Nothing);
    }

    #[test]
    fn a_short_spike_is_not_the_main_limit() {
        let mut t = Tally::default();
        for i in 0..20 {
            t.add(&Metrics { gpu_busy: Some(if i < 2 { 99.0 } else { 40.0 }), ..Default::default() }, Own::default());
        }
        assert_eq!(t.main_limit(), Limit::Nothing);
        assert!(t.report("game", Duration::from_secs(20), true).contains("Nothing held it back"));
    }
}
