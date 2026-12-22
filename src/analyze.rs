//! Turns two snapshots into rates (`Metrics`) and rates into
//! human explanations (`Finding`s). All judgement lives here.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::sample::{Proc, Snapshot, Temp, TempKind};

#[derive(Clone, Debug, Default, Serialize)]
pub struct DiskM {
    pub name: String,
    pub util: f64,
    pub read_bps: f64,
    pub write_bps: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HotThread {
    pub process: String,
    pub thread: String,
    pub cpu: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AppM {
    pub name: String,
    pub procs: usize,
    /// Percent of ONE core (400 = four cores flat out).
    pub cpu: f64,
    /// Busiest single process in this app, percent of one core.
    pub max_proc_cpu: f64,
    /// Busiest single thread, percent of one core. `None` when it wasn't measured.
    pub hot_thread: Option<HotThread>,
    /// Processes frozen with SIGSTOP.
    pub stopped: usize,
    pub rss: u64,
    pub read_bps: f64,
    pub write_bps: f64,
    pub io_known: bool,
    pub disk_wait: usize,
    /// Pressure stall % of the app's cgroup: how much of the time it was
    /// waiting for cpu / memory / io.
    pub stall_cpu: f64,
    pub stall_mem: f64,
    pub stall_io: f64,
    pub top: Vec<String>,
    /// Busiest pids, for copy-pasteable advice.
    pub top_pids: Vec<i32>,
    /// Every process as (pid, start time), so actions can't hit a reused pid.
    #[serde(skip)]
    pub members: Vec<(i32, u64)>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Metrics {
    pub interval: f64,
    pub ncpu: usize,
    pub cpu_util: f64,
    pub iowait: f64,
    pub steal: f64,
    pub busiest_core: f64,
    /// Pressure stall percentages over the interval ("some" = at least one task waiting).
    pub psi_cpu: Option<f64>,
    pub psi_mem: Option<f64>,
    pub psi_mem_full: Option<f64>,
    pub psi_io: Option<f64>,
    pub psi_io_full: Option<f64>,
    /// Kernel's own 5-minute averages, for "it was bad a minute ago".
    pub psi_avg300: [f64; 3],
    pub mem_total: u64,
    pub mem_avail: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub page_size: u64,
    pub swap_in_ps: f64,
    pub swap_out_ps: f64,
    pub majflt_ps: f64,
    pub disks: Vec<DiskM>,
    pub apps: Vec<AppM>,
    pub temps: Vec<Temp>,
    pub throttle_events: u64,
    pub freq_mhz: Option<f64>,
    pub freq_max_mhz: Option<f64>,
    pub gpu_busy: Option<f64>,
    pub load: [f64; 3],
    pub io_visible: bool,
}

fn pct(delta: u64, total: u64) -> f64 {
    if total == 0 { 0.0 } else { delta as f64 * 100.0 / total as f64 }
}

/// Needs thread readings on both sides, i.e. a process that was busy in both samples.
pub fn hottest_thread(a: &Proc, b: &Proc, ticks_per_core: f64) -> Option<HotThread> {
    b.threads
        .iter()
        .filter_map(|t| {
            let before = a.threads.iter().find(|x| x.tid == t.tid)?;
            Some(HotThread {
                process: b.comm.clone(),
                thread: t.name.clone(),
                cpu: t.ticks.saturating_sub(before.ticks) as f64 * 100.0 / ticks_per_core,
            })
        })
        .max_by(|x, y| x.cpu.total_cmp(&y.cpu))
}

pub fn metrics(a: &Snapshot, b: &Snapshot, page_size: u64, clk_tck: u64) -> Metrics {
    let dt = b.at.duration_since(a.at).as_secs_f64().max(0.001);
    let dt_us = (dt * 1e6) as u64;
    let d = |x: u64, y: u64| y.saturating_sub(x);

    let tot = d(a.cpu.total, b.cpu.total);
    let busiest_core = a
        .cores
        .iter()
        .zip(&b.cores)
        .map(|(x, y)| pct(d(x.busy, y.busy), d(x.total, y.total)))
        .fold(0.0, f64::max);

    let psi = |x: Option<crate::sample::Psi>, y: Option<crate::sample::Psi>, full: bool| {
        let (x, y) = (x?, y?);
        let v = if full { d(x.full_total, y.full_total) } else { d(x.some_total, y.some_total) };
        Some(pct(v, dt_us).min(100.0))
    };

    let mut disks: Vec<DiskM> = b
        .disks
        .iter()
        .filter_map(|(name, y)| {
            let x = a.disks.get(name)?;
            Some(DiskM {
                name: name.clone(),
                util: (d(x.io_ms, y.io_ms) as f64 / (dt * 10.0)).min(100.0),
                read_bps: d(x.sectors_read, y.sectors_read) as f64 * 512.0 / dt,
                write_bps: d(x.sectors_written, y.sectors_written) as f64 * 512.0 / dt,
            })
        })
        .collect();
    disks.sort_by(|x, y| y.util.total_cmp(&x.util).then(x.name.cmp(&y.name)));

    // Per-app aggregation.
    let mut apps: HashMap<&str, AppM> = HashMap::new();
    let mut proc_cpu: HashMap<&str, Vec<(f64, &str, i32)>> = HashMap::new();
    let mut io_visible = false;
    for p in b.procs.values() {
        let prev = a.procs.get(&p.pid).filter(|q| q.starttime == p.starttime);
        // Without a previous reading the process started during this interval,
        // so everything it has used so far belongs to it (compilers, scripts).
        let cpu = d(prev.map_or(0, |q| q.ticks), p.ticks) as f64 / clk_tck as f64 / dt * 100.0;
        let rate = |before: Option<u64>, after: Option<u64>| after.map(|v| d(before.unwrap_or(0), v) as f64 / dt);
        let rd = rate(prev.and_then(|q| q.io_read), p.io_read);
        let wr = rate(prev.and_then(|q| q.io_write), p.io_write);
        let e = apps.entry(p.app.as_str()).or_insert_with(|| AppM { name: p.app.clone(), ..Default::default() });
        e.procs += 1;
        e.cpu += cpu;
        e.max_proc_cpu = e.max_proc_cpu.max(cpu);
        e.rss += p.rss_pages * page_size;
        if let (Some(r), Some(w)) = (rd, wr) {
            e.read_bps += r;
            e.write_bps += w;
            e.io_known = true;
            io_visible = true;
        }
        e.members.push((p.pid, p.starttime));
        if p.state == 'T' {
            e.stopped += 1;
        }
        if let Some(h) = prev.and_then(|q| hottest_thread(q, p, clk_tck as f64 * dt))
            && e.hot_thread.as_ref().is_none_or(|old| old.cpu < h.cpu) {
                e.hot_thread = Some(h);
            }
        if p.state == 'D' {
            e.disk_wait += 1;
        }
        if let (Some(x), Some(y)) = (a.cg_psi.get(&p.cgroup), b.cg_psi.get(&p.cgroup)) {
            // Several processes share a cgroup; the cgroup's stall is a property of the group.
            e.stall_cpu = e.stall_cpu.max(pct(d(x.cpu, y.cpu), dt_us).min(100.0));
            e.stall_mem = e.stall_mem.max(pct(d(x.mem, y.mem), dt_us).min(100.0));
            e.stall_io = e.stall_io.max(pct(d(x.io, y.io), dt_us).min(100.0));
        }
        proc_cpu.entry(p.app.as_str()).or_default().push((cpu, p.comm.as_str(), p.pid));
    }
    let mut apps: Vec<AppM> = apps
        .into_values()
        .map(|mut app| {
            if let Some(list) = proc_cpu.get_mut(app.name.as_str()) {
                list.sort_by(|x, y| y.0.total_cmp(&x.0));
                let mut seen = Vec::new();
                app.top_pids = list.iter().filter(|x| x.0 >= 1.0).take(8).map(|x| x.2).collect();
                for (c, n, _) in list.iter() {
                    if *c < 1.0 || seen.len() >= 3 {
                        break;
                    }
                    if !seen.iter().any(|s: &String| s.starts_with(*n)) {
                        seen.push(format!("{n} {c:.0}%"));
                    }
                }
                app.top = seen;
            }
            app
        })
        .collect();
    apps.sort_by(|x, y| y.cpu.total_cmp(&x.cpu).then(y.rss.cmp(&x.rss)));

    let khz = |v: Option<u64>| v.map(|k| k as f64 / 1000.0);
    Metrics {
        interval: dt,
        ncpu: b.cores.len().max(1),
        cpu_util: pct(d(a.cpu.busy, b.cpu.busy), tot),
        iowait: pct(d(a.cpu.iowait, b.cpu.iowait), tot),
        steal: pct(d(a.cpu.steal, b.cpu.steal), tot),
        busiest_core,
        psi_cpu: psi(a.psi_cpu, b.psi_cpu, false),
        psi_mem: psi(a.psi_mem, b.psi_mem, false),
        psi_mem_full: psi(a.psi_mem, b.psi_mem, true),
        psi_io: psi(a.psi_io, b.psi_io, false),
        psi_io_full: psi(a.psi_io, b.psi_io, true),
        psi_avg300: [
            b.psi_cpu.map_or(0.0, |p| p.some_avg300),
            b.psi_mem.map_or(0.0, |p| p.some_avg300),
            b.psi_io.map_or(0.0, |p| p.some_avg300),
        ],
        mem_total: b.mem_total,
        mem_avail: b.mem_avail,
        swap_total: b.swap_total,
        swap_used: b.swap_total.saturating_sub(b.swap_free),
        page_size,
        swap_in_ps: d(a.pswpin, b.pswpin) as f64 / dt,
        swap_out_ps: d(a.pswpout, b.pswpout) as f64 / dt,
        majflt_ps: d(a.pgmajfault, b.pgmajfault) as f64 / dt,
        disks,
        apps,
        temps: b.temps.clone(),
        throttle_events: d(a.throttle_count, b.throttle_count),
        freq_mhz: khz(b.freq_cur_khz),
        freq_max_mhz: khz(b.freq_max_khz),
        gpu_busy: b.gpu_busy,
        load: b.load,
        io_visible,
    }
}

// ───────────────────────────── diagnosis ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Mild,
    Bad,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resource {
    Cpu,
    Memory,
    Disk,
    Thermal,
    Gpu,
    Other,
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub resource: Resource,
    /// The app most responsible, when there is one.
    pub culprit: Option<String>,
    pub title: String,
    pub detail: String,
    pub advice: String,
    #[serde(skip)]
    pub score: f64,
}

/// Smoothed pressure values; one-second PSI windows are spiky, so the
/// live UI feeds a short moving average here.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pressure {
    pub cpu: f64,
    pub mem: f64,
    pub io: f64,
}

impl Pressure {
    pub fn from(m: &Metrics) -> Self {
        Self { cpu: m.psi_cpu.unwrap_or(0.0), mem: m.psi_mem.unwrap_or(0.0), io: m.psi_io.unwrap_or(0.0) }
    }
}

pub fn bytes(b: f64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{v:.0} {}", U[i]) } else if v < 10.0 { format!("{v:.1} {}", U[i]) } else { format!("{v:.0} {}", U[i]) }
}

fn cores(pct: f64) -> String {
    let c = pct / 100.0;
    if c >= 1.95 { format!("{c:.0} cores") } else if c >= 0.95 { "a full core".into() } else { format!("{pct:.0}% of a core") }
}

fn list<T>(items: impl Iterator<Item = T>, f: impl Fn(T) -> String) -> String {
    let v: Vec<String> = items.map(f).collect();
    match v.len() {
        0 => String::new(),
        1 => v[0].clone(),
        _ => format!("{} and {}", v[..v.len() - 1].join(", "), v[v.len() - 1]),
    }
}

fn grade(v: f64, mild: f64, bad: f64) -> Option<Severity> {
    if v >= bad { Some(Severity::Bad) } else if v >= mild { Some(Severity::Mild) } else { None }
}

pub fn diagnose(m: &Metrics, p: Pressure) -> Vec<Finding> {
    let mut out = Vec::new();
    let ncpu = m.ncpu as f64;

    // ── CPU saturation ──
    let cpu_sev = grade(p.cpu, 15.0, 45.0).or_else(|| grade(m.cpu_util, 85.0, 101.0));
    if let Some(sev) = cpu_sev {
        let mut by_cpu: Vec<&AppM> = m.apps.iter().filter(|a| a.cpu >= 5.0).collect();
        by_cpu.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
        let top: Vec<&AppM> = by_cpu.iter().take(3).copied().collect();
        let title = match top.first() {
            Some(a) if a.cpu >= m.cpu_util * ncpu * 0.5 => format!("{} is eating the CPU", a.name),
            Some(_) => "The CPU is overloaded by several programs".into(),
            None => "The CPU is overloaded".into(),
        };
        let users = list(top.iter(), |a| {
            if a.procs > 1 { format!("{} ({}, {} procs)", a.name, cores(a.cpu), a.procs) } else { format!("{} ({})", a.name, cores(a.cpu)) }
        });
        out.push(Finding {
            severity: sev,
            resource: Resource::Cpu,
            culprit: top.first().map(|a| a.name.clone()),
            title,
            detail: format!(
                "Programs are waiting for a free CPU {:.0}% of the time; all {} cores are {:.0}% busy. Biggest users: {}.",
                p.cpu, m.ncpu, m.cpu_util, if users.is_empty() { "short-lived processes".into() } else { users }
            ),
            advice: match top.first() {
                Some(a) => format!("Close or pause {0}, or lower its priority: select it in the whyslow dashboard and press r.", a.name),
                None => "Many short-lived processes: look for a build, script loop or package update running in the background.".into(),
            },
            score: p.cpu.max(m.cpu_util - 40.0),
        });
    }

    // ── Single-thread bottleneck: one thread pegged, the rest of the machine idle ──
    if cpu_sev.is_none() && m.ncpu >= 2 && m.cpu_util < 60.0 {
        let hottest = m
            .apps
            .iter()
            .filter_map(|a| a.hot_thread.as_ref().map(|h| (a, h)))
            .filter(|(_, h)| h.cpu >= 90.0)
            .max_by(|a, b| a.1.cpu.total_cmp(&b.1.cpu));
        if let Some((a, h)) = hottest {
            let who = &a.name;
            let thread = if h.thread == *who { String::new() } else { format!(" (\"{}\")", h.thread) };
            out.push(Finding {
                severity: Severity::Mild,
                resource: Resource::Cpu,
                culprit: Some(who.clone()),
                title: format!("{who} is maxing out one CPU core"),
                detail: format!(
                    "One thread of {who}{thread} is using a whole core, and a thread can't be split across cores. The machine as a whole is only {:.0}% busy.",
                    m.cpu_util
                ),
                advice: format!("This slows {who} itself, not everything else. If it shouldn't be busy, restart it. If it's a game or emulator, it is limited by single-core speed."),
                score: 20.0,
            });
        }
    }

    // ── Memory ──
    let avail_pct = if m.mem_total > 0 { m.mem_avail as f64 * 100.0 / m.mem_total as f64 } else { 100.0 };
    let swapping = m.swap_in_ps + m.swap_out_ps;
    // Stalls while plenty of RAM is free come from a limit on one app or
    // container (systemd MemoryMax, podman --memory), not from the machine being full.
    let capped = p.mem >= 5.0 && avail_pct >= 25.0;
    let mem_sev = grade(p.mem, 5.0, 20.0)
        .max(grade(swapping, 500.0, 5000.0).filter(|_| avail_pct < 25.0))
        .max(grade(100.0 - avail_pct, 92.0, 97.0));
    if let Some(sev) = mem_sev {
        let swap_note = if swapping >= 50.0 {
            format!(" The kernel is moving {}/s to and from swap.", bytes(swapping * m.page_size as f64))
        } else {
            String::new()
        };
        let free = format!("{} of {} is available ({avail_pct:.0}%)", bytes(m.mem_avail as f64), bytes(m.mem_total as f64));
        let score = p.mem * 2.0 + (100.0 - avail_pct).max(0.0) / 4.0;
        if capped {
            let who = m.apps.iter().filter(|a| a.stall_mem >= 5.0).max_by(|a, b| a.stall_mem.total_cmp(&b.stall_mem));
            let name = who.map_or("A program", |a| a.name.as_str());
            out.push(Finding {
                severity: Severity::Mild, // the rest of the machine is fine
                resource: Resource::Memory,
                culprit: who.map(|a| a.name.clone()),
                title: format!("{name} is hitting its own memory limit"),
                detail: format!("{name} is stalling on memory although {free}. It is probably running under a limit, such as a container or a systemd MemoryMax.{swap_note}"),
                advice: format!("Raise the memory limit for {}, or give it less work.", who.map_or("it", |a| a.name.as_str())),
                score,
            });
        } else {
            let mut by_rss: Vec<&AppM> = m.apps.iter().collect();
            by_rss.sort_by_key(|a| std::cmp::Reverse(a.rss));
            let top = list(by_rss.iter().take(3), |a| format!("{} ({})", a.name, bytes(a.rss as f64)));
            out.push(Finding {
                severity: sev,
                resource: Resource::Memory,
                culprit: by_rss.first().map(|a| a.name.clone()),
                title: if p.mem >= 5.0 { "Running out of RAM: programs are stalling".into() } else { "RAM is almost full".into() },
                detail: format!("Only {free}. Programs waited on memory {:.0}% of the time.{swap_note} Largest: {top}.", p.mem),
                advice: format!(
                    "Close {} or other large apps (browser tabs count). If this happens often, more RAM or a bigger zram/swap will help.",
                    by_rss.first().map_or("something", |a| a.name.as_str())
                ),
                score,
            });
        }
    }

    // ── Disk I/O ──
    let busy_disk = m.disks.first().filter(|d| d.util >= 60.0);
    let stuck: Vec<&AppM> = m.apps.iter().filter(|a| a.disk_wait > 0).collect();
    let io_sev = grade(p.io, 10.0, 35.0).or_else(|| busy_disk.and_then(|d| grade(d.util, 90.0, 101.0)));
    if let Some(sev) = io_sev {
        let mut by_io: Vec<&AppM> = m.apps.iter().filter(|a| a.read_bps + a.write_bps > 256.0 * 1024.0).collect();
        by_io.sort_by(|a, b| (b.read_bps + b.write_bps).total_cmp(&(a.read_bps + a.write_bps)));
        let movers = list(by_io.iter().take(3), |a| {
            let mut s = a.name.clone();
            if a.write_bps >= a.read_bps { s += &format!(" (writing {}/s)", bytes(a.write_bps)) } else { s += &format!(" (reading {}/s)", bytes(a.read_bps)) }
            s
        });
        let disk = busy_disk.or(m.disks.first());
        let mut detail = format!("Programs waited on storage {:.0}% of the time.", p.io);
        if let Some(d) = disk {
            detail += &format!(" {} is {:.0}% busy (read {}/s, write {}/s).", d.name, d.util, bytes(d.read_bps), bytes(d.write_bps));
        }
        if !movers.is_empty() {
            detail += &format!(" Heaviest: {movers}.");
        } else if !m.io_visible {
            detail += " Run with sudo to see which program is doing it.";
        }
        if !stuck.is_empty() {
            detail += &format!(" Blocked on disk right now: {}.", list(stuck.iter().take(4), |a| a.name.clone()));
        }
        let advice = if m.swap_in_ps + m.swap_out_ps >= 200.0 {
            "Much of this disk traffic is swapping: free some RAM first.".to_string()
        } else if let Some(a) = by_io.first() {
            format!("Let {} finish, or pause it. Common culprits: updates (dnf, flatpak), indexers (baloo, tracker), backups and Steam shader/disk work.", a.name)
        } else {
            "Look for updates, file indexers, backups or a game install running in the background.".into()
        };
        out.push(Finding { severity: sev, resource: Resource::Disk, culprit: by_io.first().map(|a| a.name.clone()), title: "Waiting on the disk".into(), detail, advice, score: p.io.max(disk.map_or(0.0, |d| d.util) - 50.0) });
    }

    // ── Thermal ──
    if let Some(cpu_t) = m.temps.iter().find(|t| t.kind == TempKind::Cpu) {
        let limit = cpu_t.crit.unwrap_or(100.0).min(105.0);
        let throttling = m.throttle_events > 0;
        let slow_clock = match (m.freq_mhz, m.freq_max_mhz) {
            (Some(f), Some(mx)) => m.cpu_util > 60.0 && f < mx * 0.6,
            _ => false,
        };
        let sev = if throttling || (cpu_t.celsius >= limit - 5.0) {
            Some(Severity::Bad)
        } else if cpu_t.celsius >= limit - 15.0 || (slow_clock && cpu_t.celsius >= 80.0) {
            Some(Severity::Mild)
        } else {
            None
        };
        if let Some(sev) = sev {
            let clock = match (m.freq_mhz, m.freq_max_mhz) {
                (Some(f), Some(mx)) => format!(" Clocks are at {:.1} of {:.1} GHz.", f / 1000.0, mx / 1000.0),
                _ => String::new(),
            };
            out.push(Finding {
                severity: sev,
                resource: Resource::Thermal,
                culprit: None,
                title: if throttling { "The CPU is overheating and slowing itself down".into() } else { "The CPU is running hot".into() },
                detail: format!("CPU is at {:.0}°C (limit about {limit:.0}°C).{clock}", cpu_t.celsius),
                advice: "Check fans and dust, make sure vents are not blocked, and check the power profile (powerprofilesctl).".into(),
                score: cpu_t.celsius - 50.0 + if throttling { 30.0 } else { 0.0 },
            });
        }
    }
    for t in m.temps.iter().filter(|t| t.kind != TempKind::Cpu) {
        let limit = t.crit.unwrap_or(if t.kind == TempKind::Disk { 80.0 } else { 100.0 });
        if t.celsius >= limit - 5.0 {
            out.push(Finding {
                severity: Severity::Mild,
                resource: Resource::Thermal,
                culprit: None,
                title: format!("{} is running hot", t.label),
                detail: format!("{} is at {:.0}°C, near its {limit:.0}°C limit, and may slow itself down.", t.label, t.celsius),
                advice: "Improve airflow over it, or give it a break.".into(),
                score: 15.0,
            });
        }
    }

    // ── GPU-bound (info: usually means "working as intended" in a game) ──
    if let Some(g) = m.gpu_busy.filter(|g| *g >= 95.0) {
        out.push(Finding {
            severity: Severity::Info,
            resource: Resource::Gpu,
            culprit: None,
            title: "The GPU is the bottleneck".into(),
            detail: format!("The graphics card is {g:.0}% busy. If a game feels slow, the GPU is the limit, not the CPU."),
            advice: "Lower resolution, shadows or other graphics settings, or turn on upscaling (FSR).".into(),
            score: 5.0,
        });
    }

    // ── Virtual machine steal ──
    if m.steal >= 5.0 {
        out.push(Finding {
            severity: if m.steal >= 20.0 { Severity::Bad } else { Severity::Mild },
            resource: Resource::Other,
            culprit: None,
            title: "The host is taking CPU from this VM".into(),
            detail: format!("{:.0}% of CPU time is being stolen by the hypervisor for other guests.", m.steal),
            advice: "Nothing inside this machine can fix this. Give the VM more vCPUs or move it to a less busy host.".into(),
            score: m.steal,
        });
    }

    out.sort_by(|a, b| b.severity.cmp(&a.severity).then(b.score.total_cmp(&a.score)));
    out
}

pub struct Verdict {
    pub severity: Severity,
    pub headline: String,
}

pub fn verdict(m: &Metrics, findings: &[Finding]) -> Verdict {
    if let Some(f) = findings.iter().find(|f| f.severity > Severity::Info) {
        return Verdict { severity: f.severity, headline: f.title.clone() };
    }
    let [c, mm, io] = m.psi_avg300;
    let recent = [(c, "CPU"), (mm, "memory"), (io, "disk")].into_iter().filter(|(v, _)| *v >= 5.0).max_by(|a, b| a.0.total_cmp(&b.0));
    let headline = match recent {
        Some((v, what)) => format!("Nothing is slowing the system right now, but there was {what} pressure in the last 5 min (avg {v:.0}%)"),
        None => "Nothing is slowing the system right now".into(),
    };
    Verdict { severity: Severity::Info, headline }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Metrics {
        Metrics { ncpu: 12, mem_total: 32 << 30, mem_avail: 20 << 30, ..Default::default() }
    }

    #[test]
    fn idle_machine_is_clean() {
        let m = base();
        let f = diagnose(&m, Pressure::default());
        assert!(f.is_empty());
        assert_eq!(verdict(&m, &f).headline, "Nothing is slowing the system right now");
    }

    #[test]
    fn cpu_hog_is_named() {
        let mut m = base();
        m.cpu_util = 97.0;
        m.apps = vec![AppM { name: "brave".into(), procs: 20, cpu: 1000.0, ..Default::default() }];
        let f = diagnose(&m, Pressure { cpu: 60.0, ..Default::default() });
        assert_eq!(f[0].resource, Resource::Cpu);
        assert_eq!(f[0].severity, Severity::Bad);
        assert!(f[0].title.contains("brave"), "{}", f[0].title);
    }

    #[test]
    fn single_thread_detected() {
        let mut m = base();
        m.cpu_util = 12.0;
        m.apps = vec![AppM { name: "game".into(), procs: 1, cpu: 100.0, hot_thread: Some(HotThread { process: "game".into(), thread: "RenderThread".into(), cpu: 99.0 }), ..Default::default() }];
        let f = diagnose(&m, Pressure::default());
        assert_eq!(f.len(), 1);
        assert!(f[0].title.starts_with("game "), "{}", f[0].title);
    }

    #[test]
    fn many_half_busy_threads_are_not_a_single_core_problem() {
        let mut m = base();
        m.cpu_util = 9.0;
        m.apps = vec![AppM { name: "game".into(), procs: 1, cpu: 100.0, max_proc_cpu: 100.0, hot_thread: Some(HotThread { cpu: 34.0, ..Default::default() }), ..Default::default() }];
        assert!(diagnose(&m, Pressure::default()).is_empty());
    }

    #[test]
    fn capped_app_is_not_blamed_on_full_ram() {
        let mut m = base();
        m.apps = vec![AppM { name: "build".into(), stall_mem: 80.0, ..Default::default() }];
        let f = diagnose(&m, Pressure { mem: 80.0, ..Default::default() });
        assert_eq!(f[0].title, "build is hitting its own memory limit");
        assert_eq!(f[0].severity, Severity::Mild);
    }

    #[test]
    fn throttling_is_reported_as_overheating() {
        let mut m = base();
        m.temps = vec![Temp { label: "CPU".into(), kind: TempKind::Cpu, celsius: 99.0, crit: Some(100.0) }];
        m.throttle_events = 12;
        let f = diagnose(&m, Pressure::default());
        assert_eq!((f[0].resource, f[0].severity), (Resource::Thermal, Severity::Bad));
    }

    #[test]
    fn memory_pressure_beats_mild_cpu() {
        let mut m = base();
        m.mem_avail = 1 << 29;
        m.swap_in_ps = 3000.0;
        m.cpu_util = 88.0;
        let f = diagnose(&m, Pressure { mem: 30.0, cpu: 16.0, ..Default::default() });
        assert_eq!(f[0].resource, Resource::Memory);
    }

    #[test]
    fn byte_formatting() {
        assert_eq!(bytes(512.0), "512 B");
        assert_eq!(bytes(1536.0), "1.5 KiB");
        assert_eq!(bytes(3.0 * 1024.0 * 1024.0 * 1024.0), "3.0 GiB");
    }
}
