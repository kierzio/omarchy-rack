//! The pit wall: a stacked, portrait-friendly live view of a race.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ratatui::Frame;
use ratatui::crossterm::event::{self, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Row, Table};
use tokio::signal::unix::{SignalKind, signal};

use crate::agents::{Event, LogKind, Phase};
use crate::race::{AgentRecord, Prepared, RunRecord, RunStatus, pick_blocker};
use crate::util::{Cancel, CancelHandle, fmt_duration, sanitize, truncate};

const LOG_LINES: usize = 400;
const MAX_PATCH: usize = 2 * 1024 * 1024;

/// How the user left the pit wall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    Merge(String),
    /// Cancel and delete worktrees and branches.
    Abort,
    /// Leave everything in place for a later `pick`.
    Keep,
}

struct Lane {
    record: AgentRecord,
    logs: VecDeque<(LogKind, String)>,
    started: Option<Instant>,
    /// Set once the agent stops; verification time is not counted.
    elapsed: Option<f64>,
}

enum View {
    Race,
    Diff { scroll: usize, lines: Vec<String> },
}

pub struct App {
    id: String,
    task: String,
    verify: Option<String>,
    run_dir: PathBuf,
    lanes: Vec<Lane>,
    selected: usize,
    view: View,
    started: Instant,
    total: Option<f64>,
    finished: bool,
    message: Option<String>,
}

impl App {
    pub fn new(record: &RunRecord, run_dir: PathBuf) -> Self {
        Self {
            id: record.id.clone(),
            task: sanitize(&record.task.replace('\n', " ")),
            verify: record.verify.as_deref().map(sanitize),
            run_dir,
            lanes: record
                .agents
                .iter()
                .map(|a| Lane {
                    record: a.clone(),
                    logs: VecDeque::new(),
                    started: None,
                    elapsed: None,
                })
                .collect(),
            selected: 0,
            view: View::Race,
            started: Instant::now(),
            total: None,
            finished: false,
            message: None,
        }
    }

    pub fn on_event(&mut self, event: Event) {
        match event {
            Event::Phase { agent, phase } => {
                let lane = &mut self.lanes[agent];
                lane.record.phase = phase;
                if phase == Phase::Running {
                    lane.started = Some(Instant::now());
                } else if lane.elapsed.is_none() {
                    lane.elapsed = lane.started.map(|s| s.elapsed().as_secs_f64());
                }
            }
            Event::Log { agent, kind, line } => {
                let logs = &mut self.lanes[agent].logs;
                logs.push_back((kind, line));
                if logs.len() > LOG_LINES {
                    logs.pop_front();
                }
            }
            Event::Stats { agent, stats } => self.lanes[agent].record.stats = stats,
            Event::Finished { agent, record } => {
                let lane = &mut self.lanes[agent];
                lane.elapsed = Some(record.duration_secs);
                lane.record = *record;
            }
        }
    }

    /// Install the judged record and select the winner.
    pub fn on_finished(&mut self, record: &RunRecord) {
        for (lane, agent) in self.lanes.iter_mut().zip(&record.agents) {
            lane.record = agent.clone();
            lane.elapsed = Some(agent.duration_secs);
        }
        self.finished = true;
        self.total = Some(self.started.elapsed().as_secs_f64());
        self.message = Some(match record.winner() {
            Some(w) => {
                if let Some(i) = self.lanes.iter().position(|l| l.record.name == w.name) {
                    self.selected = i;
                }
                format!("CHEQUERED FLAG: {} wins. Enter merges.", w.name)
            }
            None => "Race over: no eligible winner.".into(),
        });
    }

    fn load_patch(&self) -> Vec<String> {
        let record = &self.lanes[self.selected].record;
        let path = self.run_dir.join(format!("{}.patch", record.name));
        match std::fs::read(path) {
            Ok(bytes) if bytes.is_empty() => vec!["(no changes)".into()],
            Ok(bytes) => {
                let cut = bytes.len().min(MAX_PATCH);
                let mut lines: Vec<String> = String::from_utf8_lossy(&bytes[..cut])
                    .lines()
                    .map(sanitize)
                    .collect();
                if cut < bytes.len() {
                    lines.push("... (diff truncated; see the patch file)".into());
                }
                lines
            }
            Err(_) => vec!["The diff appears once this agent has stopped.".into()],
        }
    }

    fn select(&mut self, step: isize) {
        let n = self.lanes.len() as isize;
        self.selected = (self.selected as isize + step).rem_euclid(n.max(1)) as usize;
        if matches!(self.view, View::Diff { .. }) {
            self.view = View::Diff {
                scroll: 0,
                lines: self.load_patch(),
            };
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Exit> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Exit::Abort);
        }
        let in_diff = matches!(self.view, View::Diff { .. });
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc if in_diff => self.view = View::Race,
            KeyCode::Char('q') => return Some(Exit::Abort),
            KeyCode::Char('w') if self.finished => return Some(Exit::Keep),
            KeyCode::Char('d') | KeyCode::Tab => {
                self.view = if in_diff {
                    View::Race
                } else {
                    View::Diff {
                        scroll: 0,
                        lines: self.load_patch(),
                    }
                };
            }
            KeyCode::Enter => return self.try_merge(),
            KeyCode::Left | KeyCode::Char('h') => self.select(-1),
            KeyCode::Right | KeyCode::Char('l') => self.select(1),
            code => {
                if let View::Diff { scroll, lines } = &mut self.view {
                    let last = lines.len().saturating_sub(1);
                    *scroll = match code {
                        KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') => (*scroll + 1).min(last),
                        KeyCode::PageUp => scroll.saturating_sub(30),
                        KeyCode::PageDown | KeyCode::Char(' ') => (*scroll + 30).min(last),
                        KeyCode::Char('g') | KeyCode::Home => 0,
                        KeyCode::Char('G') | KeyCode::End => last,
                        _ => *scroll,
                    };
                } else {
                    match code {
                        KeyCode::Up | KeyCode::Char('k') => self.select(-1),
                        KeyCode::Down | KeyCode::Char('j') => self.select(1),
                        _ => {}
                    }
                }
            }
        }
        None
    }

    fn try_merge(&mut self) -> Option<Exit> {
        let record = &self.lanes[self.selected].record;
        let name = record.name.clone();
        let refusal = if !self.finished {
            Some("The race is still running.".to_string())
        } else if record.commit.is_none() {
            Some(format!("{name} produced no changes."))
        } else {
            pick_blocker(record)
                .map(|reason| format!("{reason}; `w` then `pick --force` to merge anyway."))
        };
        match refusal {
            Some(text) => {
                self.message = Some(text);
                None
            }
            None => Some(Exit::Merge(name)),
        }
    }

    fn elapsed(&self, lane: &Lane) -> f64 {
        lane.elapsed
            .or_else(|| lane.started.map(|s| s.elapsed().as_secs_f64()))
            .unwrap_or(0.0)
    }

    pub fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let footer_height = 2;
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(4),
            Constraint::Min(0),
            Constraint::Length(footer_height),
        ])
        .areas(area);
        self.draw_header(frame, header);
        match &self.view {
            View::Race => self.draw_race(frame, body),
            View::Diff { scroll, lines } => self.draw_diff(frame, body, *scroll, lines),
        }
        self.draw_footer(frame, footer);
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let total = self
            .total
            .unwrap_or_else(|| self.started.elapsed().as_secs_f64());
        let done = self
            .lanes
            .iter()
            .filter(|l| l.record.phase.is_final())
            .count();
        let title = Line::from(vec![
            " SWARM-ARENA ".bold().white().on_red(),
            " PIT WALL ".bold(),
            format!(
                " {}  ⏱ {}  {done}/{} in",
                self.id,
                fmt_duration(total),
                self.lanes.len()
            )
            .dim(),
        ]);
        let width = area.width as usize;
        let lines = vec![
            title,
            Line::from(vec![
                "TASK   ".yellow(),
                truncate(&self.task, width.saturating_sub(8)).into(),
            ]),
            Line::from(vec![
                "VERIFY ".yellow(),
                truncate(
                    self.verify.as_deref().unwrap_or("(none)"),
                    width.saturating_sub(8),
                )
                .into(),
            ]),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_race(&self, frame: &mut Frame, area: Rect) {
        let count = self.lanes.len() as u16;
        let tower_height = (count + 3).min(area.height / 2);
        let [tower, panes] =
            Layout::vertical([Constraint::Length(tower_height), Constraint::Min(0)]).areas(area);
        self.draw_tower(frame, tower);

        // With too little room for every pane, show only the selected one.
        if panes.height / count.max(1) < 6 {
            self.draw_lane(frame, panes, self.selected);
            return;
        }
        let areas = Layout::vertical(vec![Constraint::Fill(1); self.lanes.len()]).split(panes);
        for (i, rect) in areas.iter().enumerate() {
            self.draw_lane(frame, *rect, i);
        }
    }

    fn draw_tower(&self, frame: &mut Frame, area: Rect) {
        let mut order: Vec<usize> = (0..self.lanes.len()).collect();
        if self.finished {
            order.sort_by_key(|&i| self.lanes[i].record.rank);
        }
        // Keep the selection visible when there are more agents than rows.
        let visible = area.height.saturating_sub(3) as usize;
        let position = order.iter().position(|&i| i == self.selected).unwrap_or(0);
        let skip = (position + 1).saturating_sub(visible);
        let rows = order.into_iter().skip(skip).map(|i| {
            let lane = &self.lanes[i];
            let r = &lane.record;
            let row = Row::new(vec![
                Line::from(r.rank.map_or_else(|| "–".into(), |p| format!("P{p}"))),
                Line::from(r.name.clone()).bold(),
                Line::from(Span::styled(r.phase.label(), phase_style(r.phase))),
                Line::from(fmt_duration(self.elapsed(lane))),
                Line::from(badge(r)),
                Line::from(vec![
                    format!("+{}", r.diff.insertions).green(),
                    format!(" -{}", r.diff.deletions).red(),
                ]),
                Line::from(tokens(r.stats.input_tokens + r.stats.output_tokens)),
                Line::from(if self.finished {
                    format!("{:.1}", r.score)
                } else {
                    "–".into()
                }),
            ]);
            if i == self.selected {
                row.style(Style::new().add_modifier(Modifier::REVERSED))
            } else {
                row
            }
        });
        let table = Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(13),
                Constraint::Length(7),
                Constraint::Length(9),
                Constraint::Length(11),
                Constraint::Length(6),
                Constraint::Length(5),
            ],
        )
        .header(
            Row::new([
                "POS", "DRIVER", "STATE", "TIME", "VERIFY", "DIFF", "TOK", "PTS",
            ])
            .style(Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        )
        .block(Block::bordered().title(" TIMING TOWER "));
        frame.render_widget(table, area);
    }

    fn draw_lane(&self, frame: &mut Frame, area: Rect, index: usize) {
        let lane = &self.lanes[index];
        let r = &lane.record;
        let title = Line::from(vec![
            format!(" {} ", r.name).bold(),
            format!("{} ", r.stats.model.as_deref().unwrap_or(&r.label)).dim(),
            Span::styled(r.phase.label(), phase_style(r.phase)),
            format!(" {} ", fmt_duration(self.elapsed(lane))).into(),
            badge(r),
            " ".into(),
        ]);
        let mut stats = format!(
            " turns {} · tools {} · tok {}/{}",
            r.stats.turns,
            r.stats.tool_calls,
            tokens(r.stats.input_tokens),
            tokens(r.stats.output_tokens)
        );
        if let Some(cost) = r.stats.cost_usd {
            stats.push_str(&format!(" · ${cost:.4}"));
        }
        stats.push(' ');
        let mut block = Block::bordered()
            .title(title)
            .title_bottom(Line::from(stats).dim());
        if index == self.selected {
            block = block
                .border_type(BorderType::Thick)
                .border_style(Style::new().fg(Color::Cyan));
        }
        let height = block.inner(area).height as usize;
        let lines: Vec<Line> = lane
            .logs
            .iter()
            .skip(lane.logs.len().saturating_sub(height))
            .map(|(kind, text)| Line::styled(text.clone(), log_style(*kind)))
            .collect();
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn draw_diff(&self, frame: &mut Frame, area: Rect, scroll: usize, lines: &[String]) {
        let r = &self.lanes[self.selected].record;
        let block = Block::bordered()
            .border_type(BorderType::Thick)
            .title(format!(
                " DIFF · {} · {} files +{} -{} · {}/{} ",
                r.name,
                r.diff.files.len(),
                r.diff.insertions,
                r.diff.deletions,
                (scroll + 1).min(lines.len()),
                lines.len()
            ));
        let height = block.inner(area).height as usize;
        let shown: Vec<Line> = lines
            .iter()
            .skip(scroll)
            .take(height)
            .map(|l| Line::styled(l.clone(), diff_style(l)))
            .collect();
        frame.render_widget(Paragraph::new(shown).block(block), area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let keys = if matches!(self.view, View::Diff { .. }) {
            "j/k scroll · PgUp/PgDn · h/l driver · Enter merge · Esc back"
        } else if self.finished {
            "↑↓ select · d diff · Enter merge · w keep & quit · q discard & quit"
        } else {
            "↑↓ select · d diff · q abort race"
        };
        let lines = vec![
            Line::from(self.message.clone().unwrap_or_default())
                .yellow()
                .bold(),
            Line::from(keys).dim(),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }
}

fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn badge(r: &AgentRecord) -> Span<'static> {
    match &r.verify {
        Some(v) if v.passed => {
            let text = v
                .tests_passed
                .map_or_else(|| " PASS ".into(), |n| format!(" PASS {n} "));
            text.black().on_green().bold()
        }
        Some(_) => " FAIL ".white().on_red().bold(),
        None if r.phase == Phase::Verifying => " .... ".black().on_yellow(),
        None => "–".dim(),
    }
}

fn phase_style(phase: Phase) -> Style {
    let color = match phase {
        Phase::Pending => Color::DarkGray,
        Phase::Running => Color::Cyan,
        Phase::Verifying => Color::Yellow,
        Phase::Done => Color::Green,
        Phase::Failed => Color::Red,
        Phase::Cancelled => Color::Magenta,
    };
    Style::new().fg(color)
}

fn log_style(kind: LogKind) -> Style {
    match kind {
        LogKind::Info => Style::new().fg(Color::Blue),
        LogKind::Text => Style::new(),
        LogKind::Think => Style::new()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
        LogKind::Tool => Style::new().fg(Color::Cyan),
        LogKind::Output => Style::new().fg(Color::Gray),
        LogKind::Error => Style::new().fg(Color::Red),
    }
}

fn diff_style(line: &str) -> Style {
    if line.starts_with("diff --git") || line.starts_with("+++") || line.starts_with("---") {
        Style::new().add_modifier(Modifier::BOLD)
    } else if line.starts_with('+') {
        Style::new().fg(Color::Green)
    } else if line.starts_with('-') {
        Style::new().fg(Color::Red)
    } else if line.starts_with("@@") {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new()
    }
}

/// Run the race behind the pit wall until the user chooses how to leave.
pub async fn run(
    prepared: Prepared,
    handle: CancelHandle,
    cancel: Cancel,
) -> Result<(RunRecord, Exit)> {
    let mut app = App::new(&prepared.record, prepared.run_dir());
    if let Some(warning) = prepared.warnings.first() {
        app.message = Some(format!("warning: {warning}"));
    }
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let mut terminal = ratatui::try_init().context("cannot initialise the terminal")?;

    let stop = Arc::new(AtomicBool::new(false));
    let (key_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    let reader_stop = stop.clone();
    let reader = std::thread::spawn(move || {
        while !reader_stop.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => match event::read() {
                    Ok(e) => {
                        if key_tx.send(e).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    let mut race = tokio::spawn(prepared.execute(Some(tx), cancel));
    let result = async {
        let mut term = signal(SignalKind::terminate())?;
        let mut hup = signal(SignalKind::hangup())?;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let mut record: Option<RunRecord> = None;
        let exit = loop {
            tokio::select! {
                _ = tick.tick() => {
                    while let Ok(e) = events.try_recv() {
                        app.on_event(e);
                    }
                    terminal.draw(|f| app.draw(f))?;
                }
                input = keys.recv() => {
                    // A closed input stream means the terminal is gone.
                    let Some(input) = input else { break Exit::Abort };
                    if let event::Event::Key(key) = input
                        && let Some(exit) = app.on_key(key)
                    {
                        break exit;
                    }
                    terminal.draw(|f| app.draw(f))?;
                }
                joined = &mut race, if record.is_none() => {
                    let done = joined.context("race task failed")??;
                    while let Ok(e) = events.try_recv() {
                        app.on_event(e);
                    }
                    app.on_finished(&done);
                    record = Some(done);
                }
                _ = term.recv() => break Exit::Abort,
                _ = hup.recv() => break Exit::Abort,
            }
        };
        let record = match record {
            Some(r) => r,
            None => {
                handle.cancel();
                app.message = Some("Red flag: stopping agents…".into());
                let _ = terminal.draw(|f| app.draw(f));
                let mut r = race.await.context("race task failed")??;
                r.status = RunStatus::Aborted;
                r
            }
        };
        anyhow::Ok((record, exit))
    }
    .await;

    stop.store(true, Ordering::Relaxed);
    let _ = reader.join();
    ratatui::restore();
    if result.is_err() {
        // Do not leave agents running behind a broken UI.
        handle.cancel();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::VerifyResult;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn record() -> RunRecord {
        let agent = |name: &str, passed: bool| AgentRecord {
            name: name.into(),
            label: "command".into(),
            phase: Phase::Done,
            completed: true,
            commit: Some("abc".into()),
            verify: Some(VerifyResult {
                passed,
                ..Default::default()
            }),
            ..Default::default()
        };
        RunRecord {
            id: "20260101-000000-abcd".into(),
            created_at: String::new(),
            task: "add a feature".into(),
            verify: Some("cargo test".into()),
            repo: ".".into(),
            base_branch: None,
            base_commit: String::new(),
            status: RunStatus::Finished,
            pid: 0,
            agents: vec![agent("alpha", false), agent("bravo", true)],
            merged: None,
        }
    }

    fn screen(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    fn press(app: &mut App, code: KeyCode) -> Option<Exit> {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn renders_portrait_and_tiny_terminals() {
        let mut record = record();
        record.rank();
        let mut app = App::new(&record, PathBuf::from("/nonexistent"));
        app.on_event(Event::Log {
            agent: 0,
            kind: LogKind::Tool,
            line: "hello-from-alpha".into(),
        });
        let text = screen(&app, 95, 75);
        for needle in [
            "PIT WALL",
            "TIMING TOWER",
            "alpha",
            "bravo",
            "hello-from-alpha",
        ] {
            assert!(text.contains(needle), "missing {needle}");
        }
        for (w, h) in [(40, 12), (10, 3), (1, 1), (200, 20)] {
            screen(&app, w, h);
            press(&mut app, KeyCode::Char('d'));
            screen(&app, w, h);
            press(&mut app, KeyCode::Esc);
        }
    }

    #[test]
    fn keys_merge_only_eligible_finished_results() {
        let mut record = record();
        let mut app = App::new(&record, PathBuf::from("/nonexistent"));
        assert_eq!(press(&mut app, KeyCode::Enter), None, "still racing");
        record.rank();
        app.on_finished(&record);
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Exit::Merge("bravo".into()))
        );
        press(&mut app, KeyCode::Up);
        assert_eq!(press(&mut app, KeyCode::Enter), None, "failed verify");
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(press(&mut app, KeyCode::Char('q')), None, "q leaves diff");
        assert_eq!(press(&mut app, KeyCode::Char('w')), Some(Exit::Keep));
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Exit::Abort));
    }
}
