//! Raw counters read from /proc and /sys. Nothing here interprets data;
//! a `Snapshot` is a cheap point-in-time copy that `analyze` diffs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default, Debug)]
pub struct CpuTimes {
    pub busy: u64,
    pub iowait: u64,
    pub steal: u64,
    pub total: u64,
}

/// One pressure-stall-information file (cpu, memory or io).
#[derive(Clone, Copy, Default, Debug)]
pub struct Psi {
    pub some_total: u64, // microseconds
    pub full_total: u64,
    pub some_avg300: f64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct CgPsi {
    pub cpu: u64,
    pub mem: u64,
    pub io: u64,
}

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: i32,
    pub comm: String,
    pub state: char,
    pub ticks: u64,
    pub rss_pages: u64,
    pub io_read: Option<u64>,
    pub io_write: Option<u64>,
    /// Grouping key (application / service), resolved from the cgroup.
    pub app: String,
    pub cgroup: String,
    pub ppid: i32,
    /// Start time in clock ticks since boot; with the pid it identifies a process for good.
    pub starttime: u64,
    /// Per-thread CPU ticks, read only for processes that are using a lot of CPU.
    pub threads: Vec<Thread>,
}

#[derive(Clone, Debug)]
pub struct Thread {
    pub tid: i32,
    pub name: String,
    pub ticks: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Disk {
    pub io_ms: u64,
    pub sectors_read: u64,
    pub sectors_written: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TempKind {
    Cpu,
    Gpu,
    Disk,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Temp {
    pub label: String,
    pub kind: TempKind,
    pub celsius: f64,
    pub crit: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub at: Instant,
    pub cpu: CpuTimes,
    pub cores: Vec<CpuTimes>,
    pub psi_cpu: Option<Psi>,
    pub psi_mem: Option<Psi>,
    pub psi_io: Option<Psi>,
    pub mem_total: u64,
    pub mem_avail: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    pub pswpin: u64,
    pub pswpout: u64,
    pub pgmajfault: u64,
    pub disks: HashMap<String, Disk>,
    pub procs: HashMap<i32, Proc>,
    pub cg_psi: HashMap<String, CgPsi>,
    pub temps: Vec<Temp>,
    pub throttle_count: u64,
    pub freq_cur_khz: Option<u64>,
    pub freq_max_khz: Option<u64>,
    pub gpu_busy: Option<f64>,
    pub load: [f64; 3],
}

/// Holds caches that survive between samples so we don't re-resolve
/// a process's cgroup every second.
pub struct Sampler {
    ids: HashMap<i32, Identity>,
    /// pid -> (starttime, ticks) at the previous snapshot, to spot busy processes.
    last_ticks: HashMap<i32, (u64, u64)>,
    last_at: Option<Instant>,
    gpu: crate::gpu::Gpu,
    gpu_recent: VecDeque<f64>,
    disk_temps: Arc<Mutex<Vec<Temp>>>,
    pub page_size: u64,
    pub clk_tck: u64,
}

/// Who a process is. Looked up a few times early in its life, because a new
/// process first execs its real program and is then moved to its own cgroup.
struct Identity {
    starttime: u64,
    comm: String,
    lookups: u8,
    cgroup: String,
    app: String,
}

const SETTLED: u8 = 3;

/// Processes above this share of one core get their threads read too.
const HOT_CORE_SHARE: f64 = 0.5;

impl Sampler {
    pub fn new() -> Self {
        // SAFETY: sysconf is always safe to call.
        let (ps, tck) = unsafe { (libc::sysconf(libc::_SC_PAGESIZE), libc::sysconf(libc::_SC_CLK_TCK)) };
        Self {
            ids: HashMap::new(),
            last_ticks: HashMap::new(),
            last_at: None,
            gpu: crate::gpu::Gpu::new(),
            gpu_recent: VecDeque::new(),
            disk_temps: Arc::default(),
            page_size: if ps > 0 { ps as u64 } else { 4096 },
            clk_tck: if tck > 0 { tck as u64 } else { 100 },
        }
    }

    /// Keep drive temperatures fresh from a separate thread. An NVMe drive
    /// answers through its own command queue, so on a saturated drive one read
    /// can block for many seconds; the sampler must never wait for it.
    pub fn watch_disk_temps(&self) {
        let shared = Arc::clone(&self.disk_temps);
        std::thread::spawn(move || {
            loop {
                let temps = read_temps(|k| k == TempKind::Disk);
                if let Ok(mut t) = shared.lock() {
                    *t = temps;
                }
                std::thread::sleep(Duration::from_secs(10));
            }
        });
    }

    pub fn snapshot(&mut self) -> Snapshot {
        let (cpu, cores) = read_stat();
        let mut s = Snapshot {
            at: Instant::now(),
            cpu,
            cores,
            psi_cpu: read_psi("/proc/pressure/cpu"),
            psi_mem: read_psi("/proc/pressure/memory"),
            psi_io: read_psi("/proc/pressure/io"),
            mem_total: 0,
            mem_avail: 0,
            swap_total: 0,
            swap_free: 0,
            pswpin: 0,
            pswpout: 0,
            pgmajfault: 0,
            disks: read_disks(),
            procs: HashMap::new(),
            cg_psi: HashMap::new(),
            temps: read_temps(|k| k != TempKind::Disk),
            throttle_count: read_throttle(),
            freq_cur_khz: None,
            freq_max_khz: None,
            gpu_busy: None,
            load: read_load(),
        };
        if let Ok(t) = self.disk_temps.lock() {
            s.temps.extend(t.iter().cloned());
        }
        // The driver reports a very short moment, so average a few of them.
        if let Some(g) = [read_gpu_busy(), self.gpu.sample(&mut s.temps)].into_iter().flatten().reduce(f64::max) {
            if self.gpu_recent.len() == 4 {
                self.gpu_recent.pop_front();
            }
            self.gpu_recent.push_back(g);
            s.gpu_busy = Some(self.gpu_recent.iter().sum::<f64>() / self.gpu_recent.len() as f64);
        }
        read_meminfo(&mut s);
        read_vmstat(&mut s);
        (s.freq_cur_khz, s.freq_max_khz) = read_freq(s.cores.len());
        s.procs = self.read_procs();
        let groups: HashSet<&str> = s.procs.values().map(|p| p.cgroup.as_str()).collect();
        s.cg_psi = groups
            .into_iter()
            .filter_map(|g| read_cg_psi(g).map(|v| (g.to_string(), v)))
            .collect();
        s
    }

    fn read_procs(&mut self) -> HashMap<i32, Proc> {
        let mut out = HashMap::new();
        let Ok(dir) = fs::read_dir("/proc") else { return out };
        let now = Instant::now();
        let since = self.last_at.replace(now).map(|t| now.duration_since(t).as_secs_f64());
        let hot_ticks = since.map(|dt| dt * self.clk_tck as f64 * HOT_CORE_SHARE);
        let mut ticks_now = HashMap::with_capacity(self.last_ticks.len());
        for ent in dir.flatten() {
            let Some(pid) = ent.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
                continue;
            };
            let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
            let Some(st) = parse_pid_stat(&stat) else { continue };
            if st.is_kthread {
                // Kernel threads have no cgroup app; still keep busy ones (kswapd, kworker).
                if st.ticks == 0 && st.state != 'D' {
                    continue;
                }
            }
            let (io_read, io_write) = read_pid_io(pid);
            let (cgroup, app) = self.identify(pid, &st);
            let hot = match (hot_ticks, self.last_ticks.get(&pid)) {
                (Some(min), Some((start, t))) if *start == st.starttime => st.ticks.saturating_sub(*t) as f64 >= min,
                _ => false,
            };
            let threads = if hot { read_threads(pid) } else { Vec::new() };
            ticks_now.insert(pid, (st.starttime, st.ticks));
            out.insert(
                pid,
                Proc {
                    pid,
                    comm: st.comm,
                    state: st.state,
                    ticks: st.ticks,
                    rss_pages: st.rss,
                    io_read,
                    io_write,
                    app,
                    cgroup,
                    ppid: st.ppid,
                    starttime: st.starttime,
                    threads,
                },
            );
        }
        self.ids.retain(|pid, _| out.contains_key(pid));
        self.last_ticks = ticks_now;
        out
    }

    fn identify(&mut self, pid: i32, st: &PidStat) -> (String, String) {
        if st.is_kthread {
            return (String::new(), format!("[{}]", kthread_family(&st.comm)));
        }
        let mut lookups = 0;
        if let Some(id) = self.ids.get(&pid).filter(|id| id.starttime == st.starttime) {
            if id.lookups >= SETTLED && id.comm == st.comm {
                return (id.cgroup.clone(), id.app.clone());
            }
            lookups = id.lookups;
        }
        let cgroup = read_pid_cgroup(pid).unwrap_or_default();
        let exe = fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().into_owned());
        let app = app_key(&cgroup, &st.comm, exe.as_deref());
        self.ids.insert(
            pid,
            Identity {
                starttime: st.starttime,
                comm: st.comm.clone(),
                lookups: (lookups + 1).min(SETTLED),
                cgroup: cgroup.clone(),
                app: app.clone(),
            },
        );
        (cgroup, app)
    }
}

struct PidStat {
    comm: String,
    state: char,
    ticks: u64,
    starttime: u64,
    rss: u64,
    ppid: i32,
    is_kthread: bool,
}

fn parse_pid_stat(s: &str) -> Option<PidStat> {
    // comm may contain spaces and ')' — it's delimited by the first '(' and the LAST ')'.
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let comm = s.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = s.get(close + 2..)?.split_ascii_whitespace().collect();
    // rest[0] is field 3 (state); field N is rest[N - 3].
    let f = |n: usize| rest.get(n - 3).and_then(|v| v.parse::<u64>().ok());
    let flags = f(9)?;
    Some(PidStat {
        comm,
        state: rest.first()?.chars().next()?,
        ticks: f(14)? + f(15)?,
        starttime: f(22)?,
        rss: f(24)?,
        ppid: f(4)? as i32,
        is_kthread: flags & 0x0020_0000 != 0, // PF_KTHREAD
    })
}

/// Start time of a live process, used to check a pid hasn't been reused.
pub fn start_time(pid: i32) -> Option<u64> {
    parse_pid_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?).map(|s| s.starttime)
}

pub fn thread_ids(pid: i32) -> Vec<i32> {
    let Ok(dir) = fs::read_dir(format!("/proc/{pid}/task")) else { return Vec::new() };
    dir.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

fn read_threads(pid: i32) -> Vec<Thread> {
    thread_ids(pid)
        .into_iter()
        .filter_map(|tid| {
            let st = parse_pid_stat(&fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?)?;
            Some(Thread { tid, name: st.comm, ticks: st.ticks })
        })
        .collect()
}

fn read_pid_io(pid: i32) -> (Option<u64>, Option<u64>) {
    let Ok(s) = fs::read_to_string(format!("/proc/{pid}/io")) else { return (None, None) };
    let mut r = None;
    let mut w = None;
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("read_bytes: ") {
            r = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("write_bytes: ") {
            w = v.trim().parse().ok();
        }
    }
    (r, w)
}

fn read_pid_cgroup(pid: i32) -> Option<String> {
    let s = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    s.lines().find_map(|l| l.strip_prefix("0::")).map(str::to_string)
}

const TERMINALS: &[&str] = &[
    "konsole", "gnome-terminal", "kitty", "alacritty", "foot", "wezterm", "ptyxis", "ghostty",
    "tilix", "xterm", "terminator", "yakuake", "xfce4-terminal", "terminal", "console", "kgx",
    "tmux", "code", "vscodium", "zed",
];

/// Decide which "application" a process belongs to. Processes in a desktop
/// app's scope are grouped (all of a browser's renderers become one row);
/// things launched from a terminal or login session stand on their own.
pub fn app_key(cgroup: &str, comm: &str, exe: Option<&str>) -> String {
    let unit = cgroup
        .rsplit('/')
        .find(|c| c.ends_with(".scope") || c.ends_with(".service"))
        .unwrap_or("");
    // A nested scope (e.g. konsole's "tab(123).scope") means a terminal session.
    let nested = cgroup
        .split('/')
        .filter(|c| c.ends_with(".scope"))
        .count()
        > 1;
    if unit.is_empty()
        || nested
        || unit.starts_with("session-")
        || unit.starts_with("user@")
        || ["tmux-spawn-", "vte-spawn-", "run-", "libpod-", "docker-", "crio-"].iter().any(|p| unit.starts_with(p)) // generated ids
        || unit == "init.scope"
    {
        return comm.to_string();
    }
    let name = pretty_unit(unit);
    if TERMINALS.iter().any(|t| name.eq_ignore_ascii_case(t)) {
        return comm.to_string();
    }
    // Flatpak scopes hold exactly one app. Elsewhere an app may have started
    // unrelated programs (a launcher starting a game), which get their own row.
    match exe {
        Some(exe) if unit.starts_with("app-") && !unit.starts_with("app-flatpak-") => foreign_program(&name, comm, exe).unwrap_or(name),
        _ => name,
    }
}

/// Interpreters and shells say nothing about what they run, so they stay with the app.
const HOSTS: &[&str] = &["bash", "sh", "dash", "zsh", "fish", "python", "node", "electron", "java", "perl", "ruby", "gjs", "bwrap"];

/// `Some(name)` when `exe` is clearly not part of `app`.
fn foreign_program(app: &str, comm: &str, exe: &str) -> Option<String> {
    let norm = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    let exe = exe.trim_end_matches(" (deleted)");
    let file = exe.rsplit('/').next().unwrap_or(exe);
    if exe.contains("/steamapps/common/") || file.starts_with("wine") {
        return Some(comm.to_string()); // the game itself, not Steam or Wine
    }
    let base = file.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '-');
    if HOSTS.contains(&base) {
        return None;
    }
    let (a, path, f) = (norm(app), norm(exe), norm(file));
    let related = path.contains(&a) || (f.len() >= 3 && a.contains(&f));
    (!related).then(|| file.to_string())
}

fn kthread_family(comm: &str) -> &str {
    let end = comm.find(['/', ':', '-']).unwrap_or(comm.len());
    let base = &comm[..end];
    base.trim_end_matches(|c: char| c.is_ascii_digit())
}

pub fn pretty_unit(unit: &str) -> String {
    let mut u = unit.replace("\\x2d", "-");
    for suf in [".scope", ".service"] {
        if let Some(s) = u.strip_suffix(suf) {
            u = s.to_string();
        }
    }
    let is_app = u.starts_with("app-");
    if !is_app {
        return u; // a system service: keep its real name, e.g. "dnf-makecache"
    }
    let mut u = u.trim_start_matches("app-").trim_start_matches("flatpak-").to_string();
    // "app-gnome-firefox-1234" / "app-org.kde.konsole@abc" -> drop instance suffix
    if let Some(at) = u.find('@') {
        u.truncate(at);
    }
    if let Some((head, tail)) = u.rsplit_once('-')
        && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            u = head.to_string();
        }
    for de in ["gnome-", "kde-"] {
        if let Some(s) = u.strip_prefix(de)
            && !s.is_empty() {
                u = s.to_string();
            }
    }
    // Reverse-DNS ids: "com.brave.Browser" -> "brave", "org.mozilla.firefox" -> "firefox".
    if u.matches('.').count() >= 2 {
        let parts: Vec<&str> = u.split('.').collect();
        let generic = ["browser", "client", "desktop", "app", "application", "daemon", "notifier", "applet"];
        let last = parts[parts.len() - 1];
        let pick = if generic.contains(&last.to_ascii_lowercase().as_str()) {
            parts[parts.len() - 2]
        } else {
            last
        };
        u = pick.to_string();
    }
    u
}

fn read_cg_psi(cgroup: &str) -> Option<CgPsi> {
    if cgroup.is_empty() {
        return None;
    }
    let base = Path::new("/sys/fs/cgroup").join(cgroup.trim_start_matches('/'));
    let get = |f: &str| read_psi(base.join(f)).map(|p| p.some_total).unwrap_or(0);
    if !base.exists() {
        return None;
    }
    Some(CgPsi { cpu: get("cpu.pressure"), mem: get("memory.pressure"), io: get("io.pressure") })
}

pub fn read_psi(path: impl AsRef<Path>) -> Option<Psi> {
    let s = fs::read_to_string(path).ok()?;
    let mut p = Psi::default();
    for line in s.lines() {
        let mut it = line.split_ascii_whitespace();
        let kind = it.next()?;
        for kv in it {
            let (k, v) = kv.split_once('=')?;
            match (kind, k) {
                ("some", "total") => p.some_total = v.parse().ok()?,
                ("full", "total") => p.full_total = v.parse().ok()?,
                ("some", "avg300") => p.some_avg300 = v.parse().ok()?,
                _ => {}
            }
        }
    }
    Some(p)
}

fn parse_cpu_line(line: &str) -> CpuTimes {
    let v: Vec<u64> = line.split_ascii_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let g = |i: usize| v.get(i).copied().unwrap_or(0);
    // user nice system idle iowait irq softirq steal (guest is already inside user)
    let (idle, iowait, steal) = (g(3), g(4), g(7));
    let busy = g(0) + g(1) + g(2) + g(5) + g(6);
    CpuTimes { busy, iowait, steal, total: busy + idle + iowait + steal }
}

fn read_stat() -> (CpuTimes, Vec<CpuTimes>) {
    let s = fs::read_to_string("/proc/stat").unwrap_or_default();
    let mut all = CpuTimes::default();
    let mut cores = Vec::new();
    for line in s.lines() {
        if line.starts_with("cpu ") {
            all = parse_cpu_line(line);
        } else if line.starts_with("cpu") {
            cores.push(parse_cpu_line(line));
        } else {
            break;
        }
    }
    (all, cores)
}

fn read_meminfo(s: &mut Snapshot) {
    let txt = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    for line in txt.lines() {
        let mut it = line.split_ascii_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next().and_then(|v| v.parse::<u64>().ok())) else {
            continue;
        };
        let b = v * 1024;
        match k {
            "MemTotal:" => s.mem_total = b,
            "MemAvailable:" => s.mem_avail = b,
            "SwapTotal:" => s.swap_total = b,
            "SwapFree:" => s.swap_free = b,
            _ => {}
        }
    }
}

fn read_vmstat(s: &mut Snapshot) {
    let txt = fs::read_to_string("/proc/vmstat").unwrap_or_default();
    for line in txt.lines() {
        let Some((k, v)) = line.split_once(' ') else { continue };
        let v = v.parse().unwrap_or(0);
        match k {
            "pswpin" => s.pswpin = v,
            "pswpout" => s.pswpout = v,
            "pgmajfault" => s.pgmajfault = v,
            _ => {}
        }
    }
}

fn read_disks() -> HashMap<String, Disk> {
    let txt = fs::read_to_string("/proc/diskstats").unwrap_or_default();
    let mut out = HashMap::new();
    for line in txt.lines() {
        let f: Vec<&str> = line.split_ascii_whitespace().collect();
        if f.len() < 14 {
            continue;
        }
        let name = f[2];
        // Whole disks only (partitions aren't listed in /sys/block); skip virtual ones.
        if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
            continue;
        }
        if !Path::new("/sys/block").join(name).exists() {
            continue;
        }
        let n = |i: usize| f[i].parse::<u64>().unwrap_or(0);
        out.insert(
            name.to_string(),
            Disk { sectors_read: n(5), sectors_written: n(9), io_ms: n(12) },
        );
    }
    out
}

fn read_num(path: impl AsRef<Path>) -> Option<f64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_temps(want: impl Fn(TempKind) -> bool) -> Vec<Temp> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/sys/class/hwmon") else { return out };
    for ent in dir.flatten() {
        let p = ent.path();
        let Ok(name) = fs::read_to_string(p.join("name")) else { continue };
        let name = name.trim();
        let kind = match name {
            "coretemp" | "k10temp" | "zenpower" | "cpu_thermal" => TempKind::Cpu,
            "amdgpu" | "nouveau" | "radeon" | "i915" | "xe" => TempKind::Gpu,
            "nvme" | "drivetemp" => TempKind::Disk,
            _ => continue,
        };
        if !want(kind) {
            continue;
        }
        for i in 1..=16 {
            let Some(milli) = read_num(p.join(format!("temp{i}_input"))) else { continue };
            let label = fs::read_to_string(p.join(format!("temp{i}_label")))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let wanted = match kind {
                // One headline sensor per device; per-core readings are noise here.
                TempKind::Cpu => label.starts_with("Package") || label == "Tctl" || label == "Tdie" || name == "cpu_thermal",
                TempKind::Gpu => label.is_empty() || label == "edge",
                TempKind::Disk => label.is_empty() || label == "Composite",
            };
            if !wanted {
                continue;
            }
            let crit = read_num(p.join(format!("temp{i}_crit")))
                .or_else(|| read_num(p.join(format!("temp{i}_max"))))
                .map(|c| c / 1000.0)
                .filter(|c| *c > 40.0 && *c < 150.0);
            let pretty = match kind {
                TempKind::Cpu => "CPU",
                TempKind::Gpu => "GPU",
                TempKind::Disk => name,
            };
            out.push(Temp { label: pretty.to_string(), kind, celsius: milli / 1000.0, crit });
        }
    }
    out.sort_by_key(|t| t.kind as u8);
    out
}

fn read_throttle() -> u64 {
    let mut total = 0;
    let Ok(dir) = fs::read_dir("/sys/devices/system/cpu") else { return 0 };
    for ent in dir.flatten() {
        let p = ent.path().join("thermal_throttle/core_throttle_count");
        if let Some(v) = read_num(p) {
            total += v as u64;
        }
    }
    total
}

fn read_freq(ncpu: usize) -> (Option<u64>, Option<u64>) {
    let mut sum = 0u64;
    let mut n = 0u64;
    let mut max = 0u64;
    for i in 0..ncpu {
        let base = format!("/sys/devices/system/cpu/cpu{i}/cpufreq");
        if let Some(c) = read_num(format!("{base}/scaling_cur_freq")) {
            sum += c as u64;
            n += 1;
        }
        if let Some(m) = read_num(format!("{base}/cpuinfo_max_freq")) {
            max = max.max(m as u64);
        }
    }
    ((n > 0).then(|| sum / n), (max > 0).then_some(max))
}

/// Current / maximum clock from amdgpu's table ("1: 1299Mhz *").
fn clock_share(table: &str) -> Option<f64> {
    let mhz = |l: &str| l.split_whitespace().nth(1)?.to_lowercase().trim_end_matches("mhz").parse::<f64>().ok();
    let max = table.lines().filter_map(mhz).reduce(f64::max).filter(|m| *m > 0.0)?;
    let cur = table.lines().find(|l| l.trim_end().ends_with('*')).and_then(mhz)?;
    Some(cur / max)
}

fn read_gpu_busy() -> Option<f64> {
    let dir = fs::read_dir("/sys/class/drm").ok()?;
    dir.flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("card") && !n.contains('-')
        })
        .filter_map(|e| {
            let dev = e.path().join("device");
            let busy = read_num(dev.join("gpu_busy_percent"))?;
            // "100% busy" at idle clocks is a GPU saving power, not a limit:
            // scale by clock speed, leaving headroom for normal boost limits.
            let clocks = fs::read_to_string(dev.join("pp_dpm_sclk")).unwrap_or_default();
            Some(busy * clock_share(&clocks).map_or(1.0, |c| (c / 0.75).min(1.0)))
        })
        .reduce(f64::max)
}

fn read_load() -> [f64; 3] {
    let s = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let v: Vec<f64> = s.split_ascii_whitespace().take(3).filter_map(|x| x.parse().ok()).collect();
    [v.first().copied().unwrap_or(0.0), v.get(1).copied().unwrap_or(0.0), v.get(2).copied().unwrap_or(0.0)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_with_weird_comm() {
        let s = "1234 (my (odd) proc) S 1 1234 1234 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 3 0 9999 1000000 512 18446744073709551615";
        let p = parse_pid_stat(s).unwrap();
        assert_eq!(p.comm, "my (odd) proc");
        assert_eq!(p.state, 'S');
        assert_eq!(p.ticks, 300);
        assert_eq!(p.starttime, 9999);
        assert_eq!(p.rss, 512);
        assert!(!p.is_kthread);
    }

    #[test]
    fn gpu_clock_table() {
        let c = clock_share("0: 500Mhz \n1: 1299Mhz *\n2: 2171Mhz \n").unwrap();
        assert!((c - 0.598).abs() < 0.01);
        assert_eq!(clock_share(""), None);
    }

    #[test]
    fn unit_names() {
        assert_eq!(pretty_unit("app-flatpak-com.brave.Browser-12345.scope"), "brave");
        assert_eq!(pretty_unit("app-org.kde.konsole-65060.scope"), "konsole");
        assert_eq!(pretty_unit("app-gnome-org.mozilla.firefox-4242.scope"), "firefox");
        assert_eq!(pretty_unit("app-steam@autostart.service"), "steam");
        assert_eq!(pretty_unit("dnf\\x2dmakecache.service"), "dnf-makecache");
    }

    #[test]
    fn terminal_children_stand_alone() {
        let cg = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-1.scope/tab(2).scope";
        assert_eq!(app_key(cg, "cargo", Some("/usr/bin/cargo")), "cargo");
        let cg = "/user.slice/user-1000.slice/user@1000.service/app.slice/vte-spawn-1077f558-dd1e.scope";
        assert_eq!(app_key(cg, "rustc", Some("/usr/bin/rustc")), "rustc");
        let cg = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-com.brave.Browser-9.scope";
        assert_eq!(app_key(cg, "brave", Some("/app/brave/brave")), "brave");
        assert_eq!(kthread_family("kworker/u32:1-events"), "kworker");
    }

    #[test]
    fn programs_started_by_an_app_get_their_own_name() {
        let unit = |u: &str| format!("/user.slice/user-1000.slice/user@1000.service/app.slice/{u}");
        let pv = unit("app-pengvin@0e659b0f.service");
        assert_eq!(app_key(&pv, "pengvin", Some("/home/u/.local/share/PengVIn/versions/1/pengvin")), "pengvin");
        assert_eq!(app_key(&pv, "radicle-node", Some("/home/u/.radicle/bin/radicle-node")), "radicle-node");
        assert_eq!(app_key(&pv, "python3", Some("/usr/bin/python3.15")), "pengvin");
        let ff = unit("app-org.mozilla.firefox@2d66.service");
        assert_eq!(app_key(&ff, "Isolated Web Co", Some("/usr/lib64/firefox/firefox")), "firefox");
        assert_eq!(app_key(&ff, "crashhelper", Some("/usr/lib64/firefox/crashhelper")), "firefox");
        let chrome = unit("app-google\\x2dchrome-77.scope");
        assert_eq!(app_key(&chrome, "chrome", Some("/opt/google/chrome/chrome")), "google-chrome");
        let steam = unit("app-steam-77.scope");
        assert_eq!(app_key(&steam, "steamwebhelper", Some("/home/u/.local/share/Steam/ubuntu12_64/steamwebhelper")), "steam");
        assert_eq!(app_key(&steam, "game.exe", Some("/home/u/.local/share/Steam/steamapps/common/Proton 9.0/files/bin/wine64-preloader")), "game.exe");
        // No permission to read the exe: fall back to the unit's name.
        assert_eq!(app_key(&pv, "radicle-node", None), "pengvin");
    }
}
