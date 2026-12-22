//! Raw counters read from /proc and /sys. Nothing here interprets data;
//! a `Snapshot` is a cheap point-in-time copy that `analyze` diffs.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::Instant;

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
    /// pid -> (starttime, cgroup path, app key)
    cg_cache: HashMap<i32, (u64, String, String)>,
    pub page_size: u64,
    pub clk_tck: u64,
}

impl Sampler {
    pub fn new() -> Self {
        // SAFETY: sysconf is always safe to call.
        let (ps, tck) = unsafe { (libc::sysconf(libc::_SC_PAGESIZE), libc::sysconf(libc::_SC_CLK_TCK)) };
        Self {
            cg_cache: HashMap::new(),
            page_size: if ps > 0 { ps as u64 } else { 4096 },
            clk_tck: if tck > 0 { tck as u64 } else { 100 },
        }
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
            temps: read_temps(),
            throttle_count: read_throttle(),
            freq_cur_khz: None,
            freq_max_khz: None,
            gpu_busy: read_gpu_busy(),
            load: read_load(),
        };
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
            let (cgroup, app) = match self.cg_cache.get(&pid) {
                Some((start, cg, app)) if *start == st.starttime => (cg.clone(), app.clone()),
                _ => {
                    let cg = if st.is_kthread {
                        String::new()
                    } else {
                        read_pid_cgroup(pid).unwrap_or_default()
                    };
                    let app = app_key(&cg, &st.comm, st.is_kthread);
                    self.cg_cache.insert(pid, (st.starttime, cg.clone(), app.clone()));
                    (cg, app)
                }
            };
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
                },
            );
        }
        self.cg_cache.retain(|pid, _| out.contains_key(pid));
        out
    }
}

struct PidStat {
    comm: String,
    state: char,
    ticks: u64,
    starttime: u64,
    rss: u64,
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
        is_kthread: flags & 0x0020_0000 != 0, // PF_KTHREAD
    })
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
pub fn app_key(cgroup: &str, comm: &str, kthread: bool) -> String {
    if kthread {
        return format!("[{}]", kthread_family(comm));
    }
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
        || unit == "init.scope"
    {
        return comm.to_string();
    }
    let name = pretty_unit(unit);
    if TERMINALS.iter().any(|t| name.eq_ignore_ascii_case(t)) {
        return comm.to_string();
    }
    name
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
    if let Some((head, tail)) = u.rsplit_once('-') {
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            u = head.to_string();
        }
    }
    for de in ["gnome-", "kde-"] {
        if let Some(s) = u.strip_prefix(de) {
            if !s.is_empty() {
                u = s.to_string();
            }
        }
    }
    // Reverse-DNS ids: "com.brave.Browser" -> "brave", "org.mozilla.firefox" -> "firefox".
    if u.matches('.').count() >= 2 {
        let parts: Vec<&str> = u.split('.').collect();
        let generic = ["browser", "client", "desktop", "app", "application"];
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

fn read_temps() -> Vec<Temp> {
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

fn read_gpu_busy() -> Option<f64> {
    let dir = fs::read_dir("/sys/class/drm").ok()?;
    dir.flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("card") && !n.contains('-')
        })
        .filter_map(|e| read_num(e.path().join("device/gpu_busy_percent")))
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
        assert_eq!(app_key(cg, "cargo", false), "cargo");
        let cg = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-com.brave.Browser-9.scope";
        assert_eq!(app_key(cg, "brave", false), "brave");
        assert_eq!(app_key("", "kworker/u32:1-events", true), "[kworker]");
    }
}
