//! Non-interactive output: a short colored report, or JSON for scripts.

use std::io::{self, IsTerminal, Write};

use crate::analyze::{bytes, verdict, Finding, Metrics, Severity};

struct Pen {
    on: bool,
}

impl Pen {
    fn paint(&self, code: &str, s: &str) -> String {
        if self.on { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }
}

pub fn text(m: &Metrics, findings: &[Finding]) -> io::Result<()> {
    let pen = Pen { on: io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() };
    let mut out = io::stdout().lock();
    let v = verdict(m, findings);
    let (dot, color) = sev_style(v.severity);
    writeln!(out)?;
    if !findings.iter().any(|f| f.severity > Severity::Info) {
        writeln!(out, " {} {}\n", pen.paint(color, dot), pen.paint("1", &v.headline))?;
    }

    for f in findings {
        let (dot, color) = sev_style(f.severity);
        writeln!(out, " {} {}", pen.paint(color, dot), pen.paint("1", &f.title))?;
        for line in wrap(&f.detail, 76) {
            writeln!(out, "   {line}")?;
        }
        for (i, line) in wrap(&f.advice, 74).into_iter().enumerate() {
            let lead = if i == 0 { "→ " } else { "  " };
            writeln!(out, "   {}", pen.paint("36", &format!("{lead}{line}")))?;
        }
        writeln!(out)?;
    }

    let psi = |v: Option<f64>| v.map_or("n/a".into(), |v| format!("{v:.0}%"));
    let temp = m.temps.iter().find(|t| t.kind == crate::sample::TempKind::Cpu).map_or(String::new(), |t| format!(" · {:.0}°C", t.celsius));
    let line = format!(
        " cpu {:.0}% (stall {}){temp} · mem {} free (stall {}) · disk stall {} · load {:.1}",
        m.cpu_util,
        psi(m.psi_cpu),
        bytes(m.mem_avail as f64),
        psi(m.psi_mem),
        psi(m.psi_io),
        m.load[0],
    );
    writeln!(out, "{}\n", pen.paint("2", &line))?;
    Ok(())
}

pub fn json(m: &Metrics, findings: &[Finding]) -> io::Result<()> {
    let v = verdict(m, findings);
    let doc = serde_json::json!({
        "verdict": { "severity": v.severity, "headline": v.headline },
        "findings": findings,
        "metrics": m,
    });
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, &doc)?;
    writeln!(out)
}

fn sev_style(s: Severity) -> (&'static str, &'static str) {
    match s {
        Severity::Bad => ("●", "1;31"),
        Severity::Mild => ("●", "1;33"),
        Severity::Info => ("●", "1;32"),
    }
}

pub fn wrap(s: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        if !cur.is_empty() && cur.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}
