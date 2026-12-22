//! Live terminal dashboard.

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Clear, Padding, Paragraph, Row, Sparkline, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};

use crate::act::{Action, Plan};
use crate::analyze::{AppM, bytes, diagnose, metrics, verdict, Finding, Metrics, Pressure, Resource, Severity};
use crate::sample::{Sampler, Snapshot, TempKind};

const HISTORY: usize = 240;

// A calm palette that reads well on dark and light terminals.
const ACCENT: Color = Color::Rgb(137, 180, 250);
const GREEN: Color = Color::Rgb(120, 200, 130);
const YELLOW: Color = Color::Rgb(235, 190, 90);
const RED: Color = Color::Rgb(240, 110, 120);
const DIM: Color = Color::Rgb(125, 130, 150);
const BORDER: Color = Color::Rgb(75, 80, 100);

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Impact,
    Cpu,
    Memory,
    Disk,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Sort::Impact => Sort::Cpu,
            Sort::Cpu => Sort::Memory,
            Sort::Memory => Sort::Disk,
            Sort::Disk => Sort::Impact,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Sort::Impact => "impact",
            Sort::Cpu => "cpu",
            Sort::Memory => "memory",
            Sort::Disk => "disk",
        }
    }
}

struct App {
    sampler: Sampler,
    prev: Snapshot,
    m: Metrics,
    findings: Vec<Finding>,
    hist: VecDeque<[f64; 3]>,
    interval: Duration,
    paused: bool,
    sort: Sort,
    table: TableState,
    /// Selected program by name: rows move every second, the selection must not.
    selected: Option<String>,
    confirm: Option<Plan>,
    message: Option<(String, Instant)>,
    help: bool,
    is_root: bool,
}

impl App {
    fn new(interval: Duration) -> Self {
        let mut sampler = Sampler::new();
        sampler.watch_disk_temps();
        let first = sampler.snapshot();
        // A short first window so the screen has real numbers almost immediately.
        std::thread::sleep(Duration::from_millis(400));
        let prev = sampler.snapshot();
        let mut app = Self {
            m: metrics(&first, &prev, sampler.page_size, sampler.clk_tck),
            sampler,
            prev,
            findings: Vec::new(),
            hist: VecDeque::with_capacity(HISTORY),
            interval,
            paused: false,
            sort: Sort::Impact,
            table: TableState::default(),
            selected: None,
            confirm: None,
            message: None,
            help: false,
            // SAFETY: geteuid has no preconditions.
            is_root: unsafe { libc::geteuid() } == 0,
        };
        app.push_history();
        app
    }

    fn tick(&mut self) {
        let next = self.sampler.snapshot();
        self.m = metrics(&self.prev, &next, self.sampler.page_size, self.sampler.clk_tck);
        self.prev = next;
        self.push_history();
    }

    fn push_history(&mut self) {
        let p = Pressure::from(&self.m);
        if self.hist.len() == HISTORY {
            self.hist.pop_front();
        }
        self.hist.push_back([p.cpu, p.mem, p.io]);
        self.findings = diagnose(&self.m, self.smoothed());
    }

    /// Mean of the last few samples: enough to ignore a one-second blip,
    /// short enough to react within a few seconds.
    fn smoothed(&self) -> Pressure {
        let n = self.hist.len().clamp(1, 3);
        let s = self.hist.iter().rev().take(n).fold([0.0; 3], |acc, v| [acc[0] + v[0], acc[1] + v[1], acc[2] + v[2]]);
        Pressure { cpu: s[0] / n as f64, mem: s[1] / n as f64, io: s[2] / n as f64 }
    }

    fn sorted(&self) -> Vec<&AppM> {
        let mut apps: Vec<&AppM> = self.m.apps.iter().collect();
        let io = |a: &AppM| a.read_bps + a.write_bps + a.disk_wait as f64 * 1e9;
        match self.effective_sort() {
            Sort::Memory => apps.sort_by_key(|a| std::cmp::Reverse(a.rss)),
            Sort::Disk => apps.sort_by(|a, b| io(b).total_cmp(&io(a))),
            _ => apps.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.rss.cmp(&a.rss))),
        }
        apps
    }

    fn move_selection(&mut self, step: isize) {
        let apps = self.sorted();
        if apps.is_empty() {
            return;
        }
        let at = self.selected.as_ref().and_then(|s| apps.iter().position(|a| a.name == *s));
        let to = at.map_or(0, |i| i.saturating_add_signed(step).min(apps.len() - 1));
        self.selected = Some(apps[to].name.clone());
    }

    fn ask(&mut self, action: Action) {
        let app = self.selected.as_ref().and_then(|s| self.m.apps.iter().find(|a| a.name == *s));
        let Some(app) = app else {
            self.say("Select a program with ↑ ↓ first".into());
            return;
        };
        let action = if action == Action::Freeze && app.stopped > 0 { Action::Continue } else { action };
        let procs = &self.prev.procs;
        match Plan::new(action, app, |p| procs.get(&p).map(|x| x.comm.clone()), |p| procs.get(&p).map(|x| x.ppid)) {
            Ok(plan) => self.confirm = Some(plan),
            Err(why) => self.say(why),
        }
    }

    fn say(&mut self, text: String) {
        self.message = Some((text, Instant::now()));
    }

    fn effective_sort(&self) -> Sort {
        if self.sort != Sort::Impact {
            return self.sort;
        }
        match self.findings.iter().find(|f| f.severity > Severity::Info).map(|f| f.resource) {
            Some(Resource::Memory) => Sort::Memory,
            Some(Resource::Disk) => Sort::Disk,
            _ => Sort::Cpu,
        }
    }
}

pub fn run(interval: Duration) -> io::Result<()> {
    let mut app = App::new(interval);
    let mut terminal = ratatui::init();
    quit_with_terminal();
    let res = event_loop(&mut terminal, &mut app);
    ratatui::restore();
    res
}

/// If the terminal disappears and the hang-up signal doesn't reach us (it is
/// ignored for the first process of a container), the event reader would spin
/// on end-of-file forever and become the slowdown itself.
fn quit_with_terminal() {
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let mut fd = libc::pollfd { fd: libc::STDOUT_FILENO, events: 0, revents: 0 };
            // SAFETY: one valid pollfd, and a zero timeout.
            let n = unsafe { libc::poll(&mut fd, 1, 0) };
            if n > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                std::process::exit(1);
            }
        }
    });
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    let mut last = Instant::now();
    loop {
        terminal.draw(|f| draw(f, app))?;
        let timeout = app.interval.saturating_sub(last.elapsed());
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if app.help {
                        app.help = false;
                        continue;
                    }
                    let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                    if let Some(plan) = app.confirm.take() {
                        if ctrl_c {
                            return Ok(());
                        }
                        match k.code {
                            KeyCode::Char('y' | 'Y') => app.say(plan.run()),
                            _ => app.say("Cancelled".into()),
                        }
                        continue;
                    }
                    match k.code {
                        _ if ctrl_c => return Ok(()),
                        KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                        KeyCode::Char('p') | KeyCode::Char(' ') => app.paused = !app.paused,
                        KeyCode::Char('s') | KeyCode::Tab => app.sort = app.sort.next(),
                        KeyCode::Char('+') | KeyCode::Char('=') => app.interval = (app.interval + Duration::from_millis(500)).min(Duration::from_secs(10)),
                        KeyCode::Char('-') => app.interval = app.interval.saturating_sub(Duration::from_millis(500)).max(Duration::from_millis(500)),
                        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                        KeyCode::Char('r') => app.ask(Action::LowerPriority),
                        KeyCode::Char('z') => app.ask(Action::Freeze),
                        KeyCode::Char('x') => app.ask(Action::Close),
                        KeyCode::Char('?') | KeyCode::Char('h') => app.help = true,
                        _ => {}
                    }
                }
                Event::Resize(..) => {}
                _ => {}
            }
        }
        if last.elapsed() >= app.interval {
            if !app.paused {
                app.tick();
            }
            last = Instant::now();
        }
    }
}

fn sev_color(s: Severity) -> Color {
    match s {
        Severity::Bad => RED,
        Severity::Mild => YELLOW,
        Severity::Info => GREEN,
    }
}

fn level_color(v: f64, mild: f64, bad: f64) -> Color {
    if v >= bad { RED } else if v >= mild { YELLOW } else { GREEN }
}

fn panel(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(BORDER))
        .title(Span::styled(format!(" {title} "), Style::new().fg(ACCENT).bold()))
        .padding(Padding::horizontal(1))
}

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    // Size the "Why" panel to its content so the table gets the rest.
    let text_w = area.width.saturating_sub(4).max(20) as usize;
    let why_lines: usize = if app.findings.is_empty() {
        1 + crate::report::wrap("  If something still feels slow, it may be the app itself or the network. Leave this open and look again when it happens.", text_w).len()
    } else {
        app.findings
            .iter()
            .map(|fd| 1 + crate::report::wrap(&fd.detail, text_w).len() + crate::report::wrap(&format!("→ {}", fd.advice), text_w).len())
            .sum::<usize>()
            + app.findings.len()
            - 1
    };
    let why_h = (why_lines as u16 + 2).clamp(4, area.height.saturating_sub(3 + 7 + 1 + 6).max(4));
    let [header, gauges, findings_area, table_area, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(7),
        Constraint::Length(why_h),
        Constraint::Min(6),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(f, app, header);
    draw_gauges(f, app, gauges);
    draw_findings(f, app, findings_area);
    draw_table(f, app, table_area);
    draw_footer(f, app, footer);
    if app.help {
        draw_help(f, area);
    }
    if let Some(plan) = &app.confirm {
        draw_confirm(f, area, plan);
    }
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let v = verdict(&app.m, &app.findings);
    let c = sev_color(v.severity);
    let status = if app.paused { Span::styled(" PAUSED ", Style::new().fg(Color::Black).bg(YELLOW).bold()) } else { Span::styled(format!(" {:.1}s ", app.interval.as_secs_f64()), Style::new().fg(DIM)) };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(c))
        .title(Line::from(vec![Span::styled(" whyslow ", Style::new().fg(Color::Black).bg(ACCENT).bold())]))
        .title(Line::from(status).right_aligned());
    let line = Line::from(vec![Span::styled(" ● ", Style::new().fg(c).bold()), Span::styled(v.headline, Style::new().bold())]);
    f.render_widget(Paragraph::new(line).block(block), area);
}

fn draw_gauges(f: &mut Frame, app: &App, area: Rect) {
    let cols = Layout::horizontal([Constraint::Ratio(1, 3); 3]).split(area);
    let m = &app.m;
    let p = app.smoothed();

    let temp = m.temps.iter().find(|t| t.kind == TempKind::Cpu).map(|t| format!(" · {:.0}°C", t.celsius)).unwrap_or_default();
    let ghz = m.freq_mhz.map(|f| format!(" · {:.1} GHz", f / 1000.0)).unwrap_or_default();
    let cpu_sub = format!("{:.0}% busy · load {:.1}/{}{ghz}{temp}", m.cpu_util, m.load[0], m.ncpu);

    let used = m.mem_total.saturating_sub(m.mem_avail);
    let swap = m.swap_in_ps + m.swap_out_ps;
    let mem_sub = if swap >= 1.0 {
        format!("{} / {} · swapping {}/s", bytes(used as f64), bytes(m.mem_total as f64), bytes(swap * m.page_size as f64))
    } else {
        format!("{} / {} used", bytes(used as f64), bytes(m.mem_total as f64))
    };

    let io_sub = match m.disks.first() {
        Some(d) => format!("{} {:.0}% · R {}/s · W {}/s", d.name, d.util, bytes(d.read_bps), bytes(d.write_bps)),
        None => "no disks".into(),
    };

    let specs = [
        ("CPU", p.cpu, m.psi_cpu.is_some(), cpu_sub, 0usize, (15.0, 45.0)),
        ("Memory", p.mem, m.psi_mem.is_some(), mem_sub, 1, (5.0, 20.0)),
        ("Disk", p.io, m.psi_io.is_some(), io_sub, 2, (10.0, 35.0)),
    ];
    for (i, (name, stall, has, sub, idx, (mild, bad))) in specs.into_iter().enumerate() {
        let block = panel(name);
        let inner = block.inner(cols[i]);
        f.render_widget(block, cols[i]);
        let [top, subl, spark] = Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(1)]).areas(inner);
        let c = level_color(stall, mild, bad);
        let head = if has {
            Line::from(vec![
                Span::styled(format!("{stall:>3.0}%"), Style::new().fg(c).bold()),
                Span::styled(" of time waiting", Style::new().fg(DIM)),
            ])
        } else {
            Line::from(Span::styled("pressure info unavailable", Style::new().fg(DIM)))
        };
        f.render_widget(Paragraph::new(head), top);
        f.render_widget(Paragraph::new(Span::styled(sub, Style::new().fg(DIM))), subl);
        let w = spark.width as usize;
        // Map pressure through sqrt so small but real stalls are visible.
        let data: Vec<u64> = app.hist.iter().rev().take(w).rev().map(|h| (h[idx].clamp(0.0, 100.0).sqrt() * 10.0) as u64).collect();
        f.render_widget(Sparkline::default().data(&data).max(100).style(Style::new().fg(c)), spark);
    }
}

fn draw_findings(f: &mut Frame, app: &App, area: Rect) {
    let block = panel("Why");
    let mut lines: Vec<Line> = Vec::new();
    if app.findings.is_empty() {
        lines.push(Line::from(vec![Span::styled("✓ ", Style::new().fg(GREEN).bold()), Span::raw("No CPU, memory, disk or heat problems right now.")]));
        lines.push(Line::from(Span::styled("  If something still feels slow, it may be the app itself or the network. Leave this open and look again when it happens.", Style::new().fg(DIM))));
    }
    for (i, fd) in app.findings.iter().enumerate() {
        if i > 0 {
            lines.push(Line::raw(""));
        }
        let c = sev_color(fd.severity);
        let tag = match fd.severity {
            Severity::Bad => " BAD ",
            Severity::Mild => " SLOW ",
            Severity::Info => " NOTE ",
        };
        lines.push(Line::from(vec![
            Span::styled(tag, Style::new().fg(Color::Black).bg(c).bold()),
            Span::raw(" "),
            Span::styled(fd.title.clone(), Style::new().bold()),
        ]));
        lines.push(Line::raw(fd.detail.clone()));
        lines.push(Line::from(Span::styled(format!("→ {}", fd.advice), Style::new().fg(ACCENT))));
    }
    f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: true }), area);
}

fn draw_table(f: &mut Frame, app: &mut App, area: Rect) {
    let sort = app.effective_sort();
    let m = &app.m;
    let apps = app.sorted();
    let at = app.selected.as_ref().and_then(|s| apps.iter().position(|a| a.name == *s));
    let ncpu = m.ncpu as f64;
    let rows: Vec<Row> = apps
        .iter()
        .map(|a| {
            let cpu_c = level_color(a.cpu / ncpu, 15.0, 40.0);
            let mem_frac = a.rss as f64 * 100.0 / m.mem_total.max(1) as f64;
            let disk = if a.disk_wait > 0 {
                Span::styled("blocked", Style::new().fg(RED).bold())
            } else if !a.io_known {
                Span::styled("–", Style::new().fg(DIM))
            } else if a.read_bps + a.write_bps < 1024.0 {
                Span::styled("·", Style::new().fg(DIM))
            } else {
                Span::raw(format!("{}/s", bytes(a.read_bps + a.write_bps)))
            };
            let (wv, wl) = [(a.stall_cpu, "cpu"), (a.stall_mem, "mem"), (a.stall_io, "disk")].into_iter().max_by(|x, y| x.0.total_cmp(&y.0)).unwrap_or((0.0, ""));
            let wait = if wv >= 1.0 { Span::styled(format!("{wl} {wv:.0}%"), Style::new().fg(level_color(wv, 10.0, 30.0))) } else { Span::styled("·", Style::new().fg(DIM)) };
            let top = if a.stopped > 0 { "frozen (z to continue)".to_string() } else { a.top.join(", ") };
            Row::new(vec![
                Cell::from(a.name.clone()),
                Cell::from(Span::styled(format!("{}", a.procs), Style::new().fg(DIM))),
                Cell::from(Span::styled(format!("{:.0}%", a.cpu), Style::new().fg(cpu_c))),
                Cell::from(Span::styled(bytes(a.rss as f64), Style::new().fg(level_color(mem_frac, 25.0, 50.0)))),
                Cell::from(disk),
                Cell::from(wait),
                Cell::from(Span::styled(top, Style::new().fg(DIM))),
            ])
        })
        .collect();
    let header = Row::new(["Program", "Procs", "CPU", "Memory", "Disk", "Waiting", "Busiest processes"].map(|h| {
        let active = match sort {
            Sort::Cpu => h == "CPU",
            Sort::Memory => h == "Memory",
            Sort::Disk => h == "Disk",
            Sort::Impact => false,
        };
        let s = Style::new().fg(if active { ACCENT } else { DIM }).add_modifier(Modifier::BOLD);
        Cell::from(Span::styled(if active { format!("{h} ▼") } else { h.to_string() }, s))
    }));
    let title = format!("Programs · sorted by {}{}", app.sort.label(), if app.sort == Sort::Impact { format!(" ({})", sort.label()) } else { String::new() });
    let table = Table::new(
        rows,
        [
            Constraint::Length(22),
            Constraint::Length(6),
            Constraint::Length(7),
            Constraint::Length(10),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Min(10),
        ],
    )
    .header(header)
    .block(panel(&title))
    .row_highlight_style(Style::new().bg(Color::Rgb(45, 50, 70)).bold())
    .column_spacing(1);
    app.table.select(at);
    f.render_stateful_widget(table, area, &mut app.table);
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let key = |k: &str| Span::styled(format!(" {k} "), Style::new().fg(Color::Black).bg(DIM));
    let txt = |t: &str| Span::styled(format!(" {t}  "), Style::new().fg(DIM));
    if let Some((text, _)) = app.message.as_ref().filter(|(_, at)| at.elapsed() < Duration::from_secs(5)) {
        f.render_widget(Paragraph::new(Span::styled(format!(" {text}"), Style::new().fg(ACCENT).bold())), area);
        return;
    }
    let mut spans = vec![key("q"), txt("quit"), key("p"), txt("pause"), key("s"), txt("sort"), key("±"), txt("speed"), key("↑↓"), txt("select"), key("r"), txt("low priority"), key("z"), txt("freeze"), key("x"), txt("close"), key("?"), txt("help")];
    if !app.is_root && !app.m.io_visible {
        spans.push(Span::styled("run with sudo to see per-program disk usage", Style::new().fg(YELLOW)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_confirm(f: &mut Frame, area: Rect, plan: &Plan) {
    let w = 64.min(area.width.saturating_sub(4));
    let mut lines: Vec<Line> = crate::report::wrap(&plan.question(), w.saturating_sub(4).max(1) as usize).into_iter().map(Line::raw).collect();
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![Span::styled("y", Style::new().fg(RED).bold()), Span::raw(" yes    "), Span::styled("any other key", Style::new().fg(ACCENT).bold()), Span::raw(" no")]));
    let h = (lines.len() as u16 + 2).min(area.height);
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h };
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(panel("Are you sure?").border_style(Style::new().fg(YELLOW))), r);
}

fn draw_help(f: &mut Frame, area: Rect) {
    let w = 72.min(area.width.saturating_sub(4));
    let h = 22.min(area.height.saturating_sub(2));
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h };
    let dim = Style::new().fg(DIM);
    let lines = vec![
        Line::from(Span::styled("How to read this", Style::new().bold().fg(ACCENT))),
        Line::raw(""),
        Line::raw("\"Waiting\" is real slowness: the share of time programs were"),
        Line::raw("stuck because the CPU, RAM or disk couldn't keep up. The kernel"),
        Line::raw("measures it directly (PSI), so a busy CPU that nobody is waiting"),
        Line::raw("for isn't counted as a problem."),
        Line::raw(""),
        Line::from(Span::styled("The Programs table groups processes by app: all of a browser's", dim)),
        Line::from(Span::styled("processes count as one row. Anything started from a terminal stands alone.", dim)),
        Line::raw(""),
        Line::from(Span::styled("CPU % is per core: 400% means four full cores.", dim)),
        Line::from(Span::styled("Disk 'blocked' means a process is stuck waiting on storage.", dim)),
        Line::raw(""),
        Line::raw("↑↓ select a program, then r low priority · z freeze · x close"),
        Line::raw("q quit · p pause · s sort · +/- speed"),
        Line::raw(""),
        Line::from(Span::styled("press any key to close", dim)),
    ];
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(panel("Help").padding(Padding::uniform(1))), r);
}
