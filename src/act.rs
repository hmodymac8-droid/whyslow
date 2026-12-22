//! What the dashboard can do to a program: lower its priority, freeze or
//! continue it, or ask it to close. Never SIGKILL, and never the desktop itself.

use std::io;

use crate::analyze::AppM;
use crate::sample::{start_time, thread_ids};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    LowerPriority,
    Freeze,
    Continue,
    Close,
}

const NICE: libc::c_int = 10;

/// Freezing or closing any of these takes the whole session with it.
const ESSENTIAL: &[&str] = &[
    "systemd", "init", "dbus", "dbus-daemon", "dbus-broker", "dbus-broker-launch", "kwin", "kwin_wayland", "kwin_x11", "kwin_wayland_wrapper", "plasmashell", "ksmserver",
    "startplasma-wayland", "startplasma-x11", "gnome-shell", "gnome-session-binary", "Xorg", "Xwayland", "sway", "Hyprland", "hyprland", "niri", "labwc",
    "weston", "cosmic-comp", "xfwm4", "xfce4-session", "cinnamon", "mutter", "sddm", "gdm", "lightdm", "login", "systemd-logind", "whyslow",
];

/// The kernel cuts process names to 15 bytes.
fn essential(comm: &str) -> bool {
    ESSENTIAL.iter().any(|e| comm == &e[..e.len().min(15)])
}

pub struct Plan {
    pub action: Action,
    pub app: String,
    pids: Vec<(i32, u64)>,
}

impl Plan {
    /// Decides up front what would be touched, so the question on screen
    /// matches what happens. `Err` explains why it isn't allowed.
    pub fn new(action: Action, app: &AppM, comms: impl Fn(i32) -> Option<String>, parent: impl Fn(i32) -> Option<i32>) -> Result<Self, String> {
        if app.name.starts_with('[') {
            return Err(format!("{} is part of the Linux kernel and can't be changed", app.name));
        }
        if action != Action::LowerPriority {
            let own = ancestors(std::process::id() as i32, parent);
            if app.members.iter().any(|(pid, _)| own.contains(pid)) {
                return Err(format!("{} is running whyslow itself", app.name));
            }
            if app.members.iter().any(|(pid, _)| *pid == 1 || comms(*pid).is_none_or(|c| essential(&c))) {
                return Err(format!("{} is part of your desktop session or system; that could crash it", app.name));
            }
        }
        Ok(Self { action, app: app.name.clone(), pids: app.members.clone() })
    }

    pub fn question(&self) -> String {
        let n = self.pids.len();
        let procs = if n == 1 { "1 process".to_string() } else { format!("{n} processes") };
        match self.action {
            Action::LowerPriority => format!("Lower the priority of {} ({procs})? Other programs will go first. Raising it again needs sudo or a restart of the program.", self.app),
            Action::Freeze => format!("Freeze {} ({procs})? It stops responding until you press z on it again.", self.app),
            Action::Continue => format!("Let {} ({procs}) continue?", self.app),
            Action::Close => format!("Close {} ({procs})? Unsaved work in it may be lost.", self.app),
        }
    }

    /// Returns a sentence describing the outcome.
    pub fn run(&self) -> String {
        let (mut ok, mut denied) = (0, 0);
        for &(pid, start) in &self.pids {
            // The program may have exited while the question was open.
            if start_time(pid) != Some(start) {
                continue;
            }
            let res = match self.action {
                Action::LowerPriority => lower_priority(pid),
                Action::Freeze => signal(pid, libc::SIGSTOP),
                Action::Continue => signal(pid, libc::SIGCONT),
                Action::Close => signal(pid, libc::SIGTERM),
            };
            match res {
                Ok(()) => ok += 1,
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {}
                Err(_) => denied += 1,
            }
        }
        let done = match self.action {
            Action::LowerPriority => "now runs at low priority",
            Action::Freeze => "is frozen; press z on it to continue",
            Action::Continue => "is running again",
            Action::Close => "was asked to close",
        };
        match (ok, denied) {
            (0, 0) => format!("{} had already exited", self.app),
            (0, _) => format!("Not allowed to change {}: it belongs to another user (try sudo whyslow)", self.app),
            (_, 0) => format!("{} {done}", self.app),
            _ => format!("{} {done}, except {denied} processes that belong to another user", self.app),
        }
    }
}

fn ancestors(pid: i32, parent: impl Fn(i32) -> Option<i32>) -> Vec<i32> {
    let mut chain = vec![pid];
    while let Some(p) = parent(chain[chain.len() - 1]).filter(|p| *p > 1 && !chain.contains(p)) {
        chain.push(p);
    }
    chain
}

fn signal(pid: i32, sig: libc::c_int) -> io::Result<()> {
    // SAFETY: kill has no memory-safety requirements; pid is always > 1 here.
    if unsafe { libc::kill(pid, sig) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// On Linux a nice value belongs to a thread, not a process, so
/// `renice -p PID` misses every thread but the first.
fn lower_priority(pid: i32) -> io::Result<()> {
    let mut result = Err(io::Error::from_raw_os_error(libc::ESRCH));
    for tid in thread_ids(pid) {
        // SAFETY: plain system calls. -1 is a valid nice value, but then we'd raise it to NICE anyway.
        let res = unsafe {
            if libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t) >= NICE || libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, NICE) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        match res {
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {} // thread just ended
            other => result = other,
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, pids: &[i32]) -> AppM {
        AppM { name: name.into(), members: pids.iter().map(|p| (*p, 0)).collect(), ..Default::default() }
    }

    #[test]
    fn refuses_to_break_the_session() {
        let me = std::process::id() as i32;
        let plan = |a, app: &AppM| Plan::new(a, app, |p| Some(if p == 50 { "kwin_wayland" } else { "game" }.into()), |p| (p == me).then_some(60));
        assert!(plan(Action::Freeze, &app("plasma", &[50])).is_err());
        assert!(plan(Action::Freeze, &app("bash", &[60])).is_err()); // our own shell
        assert!(plan(Action::LowerPriority, &app("[kswapd]", &[70])).is_err());
        assert!(essential("dbus-broker-lau") && !essential("dbus-broker-foo"));
        assert!(plan(Action::Close, &app("game", &[70])).is_ok());
    }

    #[test]
    fn a_reused_pid_is_left_alone() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        let stale = Plan { action: Action::Close, app: "sleep".into(), pids: vec![(pid, 1)] };
        assert!(stale.run().contains("already exited"));
        assert!(child.try_wait().unwrap().is_none());
        let real = Plan { action: Action::Close, app: "sleep".into(), pids: vec![(pid, start_time(pid).unwrap())] };
        assert_eq!(real.run(), "sleep was asked to close");
        child.wait().unwrap();
    }
}
