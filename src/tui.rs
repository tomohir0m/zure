//! Interactive terminal UI.

use crate::compare::Verdict;
use crate::config::Config;
use crate::engine::{self, BuildResult, Ev, LocateReport, Sink};
use crate::report::{self, sci, ulp};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

struct BRow {
    label: String,
    status: String,
    result: Option<BuildResult>,
    /// result is from the previous run
    stale: bool,
    /// why the last run left no result
    note: Option<String>,
}

/// Scrollable panes, in Tab order.
const VALUES: usize = 0;
const LOCATE: usize = 1;
const LOG: usize = 2;

struct App {
    cfg: Arc<Config>,
    rows: Vec<BRow>,
    state: TableState,
    logs: Vec<String>,
    locates: BTreeMap<String, LocateReport>,
    busy: Option<String>,
    noise: f64,
    rx: Receiver<Ev>,
    sink: Sink,
    focus: usize,
    /// top line, last max top and page height per pane
    scroll: [u16; 3],
    max: [u16; 3],
    page: [u16; 3],
    /// log follows its tail
    follow: bool,
    quit_armed: bool,
    tick: usize,
}

const SPIN: [&str; 4] = ["|", "/", "-", "\\"];

fn vcolor(v: Verdict) -> Style {
    match v {
        Verdict::Baseline => Style::new().fg(Color::Cyan),
        Verdict::Identical | Verdict::Within => Style::new().fg(Color::Green),
        Verdict::Noise => Style::new().fg(Color::Yellow),
        Verdict::Zure => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        Verdict::Failed => Style::new().fg(Color::Magenta),
    }
}

impl App {
    fn new(cfg: Config) -> Self {
        let (tx, rx) = channel();
        let sink: Sink = Arc::new(move |e| {
            let _ = tx.send(e);
        });
        let prev = engine::load_results(&cfg);
        let rows = (0..cfg.builds.len())
            .map(|i| {
                let label = cfg.label(i);
                let result = prev.as_ref().and_then(|p| p.builds.iter().find(|b| b.label == label).cloned());
                BRow { label, status: String::new(), result, stale: false, note: None }
            })
            .collect();
        let mut state = TableState::default();
        state.select(Some(0));
        App {
            noise: prev.as_ref().map_or(0.0, |p| p.noise_max),
            locates: prev.map(|p| p.locates).unwrap_or_default(),
            cfg: Arc::new(cfg),
            rows,
            state,
            logs: vec![],
            busy: None,
            rx,
            sink,
            focus: LOCATE,
            scroll: [0; 3],
            max: [0; 3],
            page: [1; 3],
            follow: true,
            quit_armed: false,
            tick: 0,
        }
    }

    fn log(&mut self, s: String) {
        for l in crate::build::plain(&s).lines() {
            self.logs.push(l.to_string());
        }
        let n = self.logs.len();
        if n > 500 {
            self.logs.drain(..n - 500);
        }
    }

    fn sel(&self) -> usize {
        self.state.selected().unwrap_or(0)
    }

    fn busy_note(&mut self) -> bool {
        match self.busy.clone() {
            Some(b) => {
                self.log(format!("busy: {b}"));
                true
            }
            None => false,
        }
    }

    fn run(&mut self) {
        if self.busy_note() {
            return;
        }
        self.busy = Some("run".into());
        for r in &mut self.rows {
            r.status = "queued".into();
            r.stale = r.result.is_some();
            r.note = None;
        }
        self.log("run: start".into());
        let (cfg, sink) = (self.cfg.clone(), self.sink.clone());
        std::thread::spawn(move || {
            let r = engine::run_all(&cfg, &sink);
            sink(Ev::Done(r.err().map(|e| format!("{e:#}"))));
        });
    }

    fn locate(&mut self) {
        if self.busy_note() {
            return;
        }
        let i = self.sel();
        if i == self.cfg.baseline() {
            self.log("baseline selected: pick a target build".into());
            return;
        }
        let label = self.rows[i].label.clone();
        self.busy = Some(format!("locate {label}"));
        self.rows[i].status = "locating".into();
        self.scroll[LOCATE] = 0;
        let (cfg, sink) = (self.cfg.clone(), self.sink.clone());
        std::thread::spawn(move || match engine::locate(&cfg, &label, &sink) {
            Ok(r) => {
                sink(Ev::Locate(r));
                sink(Ev::Done(None));
            }
            Err(e) => sink(Ev::Done(Some(format!("{e:#}")))),
        });
    }

    fn report(&mut self) {
        match engine::load_results(&self.cfg) {
            Some(r) => {
                let p = self.cfg.root.join("zure-report.md");
                match std::fs::write(&p, report::markdown(&self.cfg, &r)) {
                    Ok(_) => self.log(format!("report written: {}", p.display())),
                    Err(e) => self.log(format!("report: {e}")),
                }
            }
            None => self.log("no results yet: press r".into()),
        }
    }

    fn pump(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            match e {
                Ev::Log(s) => self.log(s),
                Ev::Status(l, s) => {
                    if let Some(r) = self.rows.iter_mut().find(|r| r.label == l) {
                        r.status = s;
                    }
                }
                Ev::Result(b) => {
                    if let Some(r) = self.rows.iter_mut().find(|r| r.label == b.label) {
                        r.status.clear();
                        r.result = Some(b);
                        r.stale = false;
                        r.note = None;
                    }
                }
                Ev::Noise(n) => self.noise = n,
                Ev::Locate(rep) => {
                    self.scroll[LOCATE] = 0;
                    self.locates.insert(rep.target.clone(), rep);
                }
                Ev::Done(err) => {
                    let what = self.busy.take().unwrap_or_default();
                    if let Some(e) = &err {
                        self.log(format!("error: {e}"));
                    }
                    self.log(format!("{what}: done"));
                    let run = what == "run";
                    for r in &mut self.rows {
                        if run && err.is_some() && (r.result.is_none() || r.stale) {
                            r.note = Some("not compared: the run stopped (see log)".into());
                        }
                        r.status.clear();
                    }
                    if self.rows.iter().any(|r| r.stale) {
                        self.log("grey rows: results from the previous run".into());
                    }
                }
            }
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let n = self.rows.len() as u16;
        let [title, table, detail, logs, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(n + 3),
            Constraint::Min(8),
            Constraint::Length(9),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let status = match &self.busy {
            Some(b) => format!("  {} {b}", SPIN[self.tick % 4]),
            None => String::new(),
        };
        f.render_widget(
            Line::from(vec![
                Span::styled(" zure ", Style::new().bg(Color::Red).fg(Color::White).bold()),
                Span::raw(format!(" {}  baseline: {}", self.cfg.name(), self.cfg.label(self.cfg.baseline()))),
                Span::styled(status, Style::new().fg(Color::Yellow)),
            ]),
            title,
        );

        self.draw_table(f, table);
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(detail);
        let r = &self.rows[self.sel()];
        let title = format!(" {} ", r.label);
        self.pane(f, left, VALUES, title, self.values_lines(), false);
        self.pane(f, right, LOCATE, " locate ".into(), self.locate_lines(), true);
        let text: Vec<Line> = self.logs.iter().map(|l| Line::raw(l.clone())).collect();
        self.pane(f, logs, LOG, " log ".into(), text, false);

        let help = if self.quit_armed {
            Line::from(" press q again to quit: running work is abandoned").style(Style::new().fg(Color::Yellow))
        } else {
            Line::from(" r run   l locate   p report   ↑↓ select   Tab focus   PgUp/PgDn/Home/End scroll   q quit")
                .style(Style::new().fg(Color::DarkGray))
        };
        f.render_widget(help, keys);
    }

    /// Render a bordered, scrollable pane; clamps its scroll to the content.
    fn pane(&mut self, f: &mut Frame, area: Rect, i: usize, title: String, lines: Vec<Line<'static>>, wrap: bool) {
        let (w, h) = (area.width.saturating_sub(2), area.height.saturating_sub(2));
        let mut p = Paragraph::new(lines);
        if wrap {
            p = p.wrap(Wrap { trim: false });
        }
        let n = u16::try_from(p.line_count(w)).unwrap_or(u16::MAX);
        self.max[i] = n.saturating_sub(h);
        self.page[i] = h.saturating_sub(1).max(1);
        if i == LOG && self.follow {
            self.scroll[i] = self.max[i];
        }
        self.scroll[i] = self.scroll[i].min(self.max[i]);
        let mut b = Block::bordered().title(title);
        if self.focus == i {
            b = b.border_style(Style::new().fg(Color::Yellow));
        }
        if self.max[i] > 0 {
            b = b.title_bottom(Line::from(format!(" {}/{} ", self.scroll[i] + h.min(n), n)).right_aligned());
        }
        f.render_widget(p.block(b).scroll((self.scroll[i], 0)), area);
    }

    fn scroll_by(&mut self, d: i32) {
        let i = self.focus;
        let v = (self.scroll[i] as i32 + d).clamp(0, self.max[i] as i32) as u16;
        self.scroll[i] = v;
        if i == LOG {
            self.follow = v >= self.max[i];
        }
    }

    fn draw_table(&mut self, f: &mut Frame, area: Rect) {
        let header = Row::new(["build", "status", "max_abs", "max_rel", "max_ulp", "differ", "verdict"])
            .style(Style::new().bold().fg(Color::Gray));
        let rows: Vec<Row> = self
            .rows
            .iter()
            .map(|r| {
                let (abs, rel, u, nd, v) = match &r.result {
                    Some(b) => match &b.diff {
                        Some(d) => (
                            sci(d.max_abs),
                            sci(d.max_rel),
                            ulp(d.max_ulp),
                            format!("{}/{}", d.n_differ, d.n_values),
                            Some(b.verdict),
                        ),
                        None => ("-".into(), "-".into(), "-".into(), "-".into(), Some(b.verdict)),
                    },
                    None => (String::new(), String::new(), String::new(), String::new(), None),
                };
                let st = if r.status.is_empty() || r.status == "done" {
                    String::new()
                } else if r.status == "failed" {
                    r.status.clone()
                } else {
                    format!("{} {}", SPIN[self.tick % 4], r.status)
                };
                let vcell = match v {
                    Some(v) if r.stale => Cell::from(v.text()).style(Style::new().fg(Color::DarkGray)),
                    Some(v) => Cell::from(v.text()).style(vcolor(v)),
                    None => Cell::from(""),
                };
                let row_style = if r.stale { Style::new().fg(Color::DarkGray) } else { Style::new() };
                Row::new(vec![
                    Cell::from(r.label.clone()),
                    Cell::from(st).style(Style::new().fg(Color::Yellow)),
                    Cell::from(abs),
                    Cell::from(rel),
                    Cell::from(u),
                    Cell::from(nd),
                    vcell,
                ])
                .style(row_style)
            })
            .collect();
        let w = self.rows.iter().map(|r| r.label.len()).max().unwrap_or(10).max(10) as u16;
        let noise = if self.noise > 0.0 { format!(" noise floor {} ", sci(self.noise)) } else { String::new() };
        let t = Table::new(
            rows,
            [
                Constraint::Length(w + 1),
                Constraint::Length(14),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(13),
                Constraint::Min(18),
            ],
        )
        .header(header)
        .block(Block::bordered().title(" builds ").title_bottom(noise))
        .row_highlight_style(Style::new().bg(Color::DarkGray))
        .highlight_symbol("▶ ");
        f.render_stateful_widget(t, area, &mut self.state);
    }

    fn values_lines(&self) -> Vec<Line<'static>> {
        let r = &self.rows[self.sel()];
        let mut lines: Vec<Line<'static>> = Vec::new();
        match &r.result {
            None => lines.push(Line::raw(r.note.clone().unwrap_or_else(|| "no result".into()))),
            Some(b) => {
                if let Some(n) = &r.note {
                    lines.push(Line::raw(n.clone()).fg(Color::Yellow));
                }
                if r.stale {
                    lines.push(Line::raw("previous run").fg(Color::DarkGray));
                }
                if let Some(e) = &b.error {
                    lines.extend(e.lines().map(|l| Line::raw(l.to_string()).fg(Color::Magenta)));
                }
                if b.verdict == Verdict::Baseline {
                    lines.push(Line::raw("reference build"));
                }
                if let Some(d) = &b.diff {
                    if let Some(s) = &d.structural {
                        lines.push(Line::raw(format!("structure: {s}")).fg(Color::Red));
                    }
                    lines.push(Line::raw(format!(
                        "{} values, {} differ, {} beyond tol, {} noise",
                        d.n_values, d.n_differ, d.n_fail, d.n_noise
                    )));
                    if let Some(ff) = &d.first_fail {
                        lines.push(Line::raw(format!("first fail: {} line {} col {}", ff.output, ff.line, ff.col)));
                    }
                    lines.push(Line::raw(""));
                    for w in &d.worst {
                        lines.push(Line::raw(format!("{}:{}:{}", w.output, w.line, w.col)).fg(Color::Cyan));
                        lines.push(Line::raw(format!("  base {:.15e}", w.base)));
                        lines.push(Line::raw(format!("  targ {:.15e}", w.target)));
                        lines.push(Line::raw(format!("  rel {}  ulp {}", sci(w.rel), ulp(w.ulp))).fg(Color::DarkGray));
                    }
                }
            }
        }
        lines
    }

    fn locate_lines(&self) -> Vec<Line<'static>> {
        let r = &self.rows[self.sel()];
        match self.locates.get(&r.label) {
            Some(l) => report::locate_text(l)
                .lines()
                .map(|s| {
                    if let Some(rest) = s.strip_prefix("growth: ") {
                        return growth_line(rest);
                    }
                    let line = Line::raw(s.to_string());
                    if s.starts_with('→') {
                        line.fg(Color::Red).bold()
                    } else if s.starts_with("hint") {
                        line.fg(Color::Yellow)
                    } else {
                        line
                    }
                })
                .collect(),
            None => vec![Line::raw("press l to locate the origin of the zure").fg(Color::DarkGray)],
        }
    }
}

/// The growth sparkline colored by height: small differences green, large ones and NaN/Inf red.
fn growth_line(rest: &str) -> Line<'static> {
    let n = rest.find(' ').unwrap_or(rest.len());
    let mut spans = vec![Span::raw("growth: ")];
    for c in rest[..n].chars() {
        let color = match report::BARS.iter().position(|b| *b == c) {
            Some(0..=1) => Color::Green,
            Some(2..=4) => Color::Yellow,
            Some(_) => Color::Red,
            None if c == '×' => Color::Red,
            None => Color::DarkGray,
        };
        spans.push(Span::raw(c.to_string()).fg(color));
    }
    spans.push(Span::raw(rest[n..].to_string()).fg(Color::DarkGray));
    Line::from(spans)
}

pub fn run(cfg: Config) -> Result<()> {
    let mut app = App::new(cfg);
    if app.rows.iter().all(|r| r.result.is_none()) {
        app.run();
    }
    let mut term = ratatui::init();
    let res = main_loop(&mut term, &mut app);
    ratatui::restore();
    res
}

fn main_loop(term: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    loop {
        app.pump();
        term.draw(|f| app.draw(f))?;
        app.tick += 1;
        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        let Event::Key(k) = event::read()? else { continue };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        let n = app.rows.len();
        if matches!(k.code, KeyCode::Char('q') | KeyCode::Esc) {
            if app.busy.is_none() || app.quit_armed {
                return Ok(());
            }
            app.quit_armed = true;
            continue;
        }
        app.quit_armed = false;
        let page = app.page[app.focus] as i32;
        match k.code {
            KeyCode::Char('r') => app.run(),
            KeyCode::Char('l') => app.locate(),
            KeyCode::Char('p') => app.report(),
            KeyCode::Down | KeyCode::Char('j') => {
                app.state.select(Some((app.sel() + 1) % n));
                app.scroll[VALUES] = 0;
                app.scroll[LOCATE] = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.state.select(Some((app.sel() + n - 1) % n));
                app.scroll[VALUES] = 0;
                app.scroll[LOCATE] = 0;
            }
            KeyCode::Tab => app.focus = (app.focus + 1) % 3,
            KeyCode::BackTab => app.focus = (app.focus + 2) % 3,
            KeyCode::PageDown => app.scroll_by(page),
            KeyCode::PageUp => app.scroll_by(-page),
            KeyCode::Home => app.scroll_by(-(u16::MAX as i32)),
            KeyCode::End => app.scroll_by(u16::MAX as i32),
            _ => {}
        }
    }
}

#[cfg(test)]
mod snapshot {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Cell as BCell;
    use std::fmt::Write as _;
    use std::path::Path;

    fn hex(c: Color, fg: bool) -> Option<&'static str> {
        Some(match c {
            Color::Reset => return if fg { Some("#d4d4d4") } else { None },
            Color::Red => if fg { "#f07178" } else { "#b03a48" },
            Color::Green => "#a5d6a7",
            Color::Yellow => "#ffcb6b",
            Color::Cyan => "#89ddff",
            Color::Magenta => "#c792ea",
            Color::Gray => "#b0b8c4",
            Color::DarkGray => if fg { "#6b7380" } else { "#343b46" },
            Color::White => "#ffffff",
            _ => "#d4d4d4",
        })
    }

    fn esc(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    /// Render the dashboard to SVG: ZURE_SNAP=<zure.toml> [ZURE_SNAP_LOG=<file>] cargo test snapshot -- --ignored
    #[test]
    #[ignore]
    fn render_svg() {
        let Ok(cfg) = std::env::var("ZURE_SNAP") else { return };
        let mut app = App::new(Config::load(Path::new(&cfg)).unwrap());
        if let Ok(p) = std::env::var("ZURE_SNAP_LOG") {
            app.log(std::fs::read_to_string(p).unwrap());
        }
        let zure = |r: &BRow| r.result.as_ref().is_some_and(|b| b.verdict == Verdict::Zure);
        let sel = (app.rows.iter().position(|r| zure(r) && app.locates.contains_key(&r.label)))
            .or_else(|| app.rows.iter().position(|r| app.locates.contains_key(&r.label)))
            .unwrap_or(0);
        app.state.select(Some(sel));
        let (w, h) = (118u16, 40u16);
        let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        let (cw, lh) = (8.4f64, 18.0f64);
        let mut s = String::new();
        let _ = write!(
            s,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="{0}" height="{1}" viewBox="0 0 {0} {1}" font-family="Menlo,Consolas,'DejaVu Sans Mono',monospace" font-size="14"><rect width="100%" height="100%" rx="8" fill="#1e2128"/>"##,
            w as f64 * cw + 24.0,
            h as f64 * lh + 24.0
        );
        let key = |c: &BCell| (c.fg, c.bg, c.modifier.contains(Modifier::BOLD));
        for y in 0..h {
            let mut x = 0u16;
            while x < w {
                let k = key(&buf[(x, y)]);
                let x0 = x;
                let mut text = String::new();
                while x < w && key(&buf[(x, y)]) == k {
                    text.push_str(buf[(x, y)].symbol());
                    x += 1;
                }
                let (px, py) = (12.0 + x0 as f64 * cw, 12.0 + y as f64 * lh);
                let n = (x - x0) as f64;
                if let Some(bg) = hex(k.1, false) {
                    let _ = write!(s, r#"<rect x="{px:.1}" y="{py:.1}" width="{:.1}" height="{lh}" fill="{bg}"/>"#, n * cw);
                }
                // trim: browsers drop edge spaces before applying textLength
                let lead = text.chars().take_while(|c| *c == ' ').count();
                let body = text.trim();
                if body.is_empty() {
                    continue;
                }
                let (px, n) = (px + lead as f64 * cw, body.chars().count() as f64);
                let fg = hex(k.0, true).unwrap();
                let bold = if k.2 { r#" font-weight="bold""# } else { "" };
                let _ = write!(
                    s,
                    r#"<text x="{px:.1}" y="{:.1}" fill="{fg}"{bold} xml:space="preserve" textLength="{:.1}" lengthAdjust="spacingAndGlyphs">{}</text>"#,
                    py + 13.5,
                    n * cw,
                    esc(body)
                );
            }
        }
        s.push_str("</svg>\n");
        let out = std::env::var("ZURE_SNAP_OUT").unwrap_or_else(|_| "docs/tui.svg".into());
        std::fs::create_dir_all(Path::new(&out).parent().unwrap()).unwrap();
        std::fs::write(out, s).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_colors() {
        let l = growth_line("▁▄█×  rel 1.0e-16 → inf");
        let c: Vec<_> = l.spans.iter().map(|s| s.style.fg).collect();
        assert_eq!(c[1..], [Some(Color::Green), Some(Color::Yellow), Some(Color::Red), Some(Color::Red), Some(Color::DarkGray)]);
        assert_eq!(l.spans[5].content, "  rel 1.0e-16 → inf");
    }
}
