//! `timewarp ui`: a timeline scrubber over subvolumes and snapshots with diff
//! inspection. The UI is read-only.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{Local, NaiveDateTime, TimeZone};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};

use crate::btrfs::{self, Mount, Subvolume};
use crate::cli::{self, Status};
use crate::diff::{self, Change, ChangeKind, DiffLine, DiffReport, Stats};
use crate::util::{display_path, sanitize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Live,
    Snapshot,
    Tagged,
}

/// One point on the timeline.
#[derive(Debug, Clone)]
pub struct Item {
    pub title: String,
    pub kind: ItemKind,
    /// Seconds since the epoch; live subvolumes sort last.
    pub time: i64,
    pub when: String,
    /// Where the tree is reachable, if it is mounted anywhere.
    pub path: Option<PathBuf>,
    /// Live tree this was taken from, when known.
    pub origin: Option<PathBuf>,
}

fn parse_local(text: &str) -> Option<i64> {
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(Local.from_local_datetime(&naive).earliest()?.timestamp())
}

fn subvolume_item(subvolume: &Subvolume, mounts: &[Mount], device: &str) -> Item {
    Item {
        title: subvolume.path.clone(),
        kind: if subvolume.snapshot {
            ItemKind::Snapshot
        } else {
            ItemKind::Live
        },
        time: match &subvolume.created {
            Some(t) => parse_local(t).unwrap_or(0),
            None => i64::MAX,
        },
        when: subvolume.created.clone().unwrap_or_else(|| "live".into()),
        path: btrfs::resolve_subvolume_path(mounts, device, &subvolume.path),
        origin: None,
    }
}

/// Merge tagged snapshots and subvolumes into one chronological timeline.
pub fn timeline(status: &Status) -> Vec<Item> {
    let mut items: Vec<Item> = status
        .timewarp_snapshots
        .iter()
        .map(|s| Item {
            title: s.label.clone(),
            kind: ItemKind::Tagged,
            time: s.created.timestamp(),
            when: s
                .created
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            path: Some(s.path.clone()),
            origin: Some(s.source.clone()),
        })
        .collect();
    for fs in &status.filesystems {
        for subvolume in &fs.subvolumes {
            let item = subvolume_item(subvolume, &fs.mounts, &fs.device);
            // Tagged snapshots are already listed above.
            if !subvolume.path.contains(btrfs::SNAPSHOT_DIR) {
                items.push(item);
            }
        }
        // Without permission to list subvolumes, the mounts are still useful.
        if fs.subvolumes.is_empty() {
            items.extend(fs.mounts.iter().map(|m| Item {
                title: m.root.clone(),
                kind: ItemKind::Live,
                time: i64::MAX,
                when: "live".into(),
                path: Some(m.mount_point.clone()),
                origin: None,
            }));
        }
    }
    items.sort_by(|a, b| (a.time, &a.title).cmp(&(b.time, &b.title)));
    items
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Timeline,
    Changes,
    Text,
}

struct Comparison {
    old: PathBuf,
    new: PathBuf,
    report: DiffReport,
}

pub struct App {
    items: Vec<Item>,
    selected: usize,
    marked: Option<usize>,
    focus: Focus,
    comparison: Option<Comparison>,
    change: usize,
    text: Vec<DiffLine>,
    scroll: usize,
    pending: Option<Receiver<Result<Comparison, String>>>,
    message: String,
    quit: bool,
}

impl App {
    pub fn new(items: Vec<Item>) -> Self {
        Self {
            selected: items.len().saturating_sub(1),
            items,
            marked: None,
            focus: Focus::Timeline,
            comparison: None,
            change: 0,
            text: Vec::new(),
            scroll: 0,
            pending: None,
            message: "Space marks a base, Enter compares".into(),
            quit: false,
        }
    }

    /// The (old, new) pair Enter would compare.
    fn pair(&self) -> Result<(PathBuf, PathBuf), String> {
        let selected = self.items.get(self.selected).ok_or("nothing selected")?;
        let reach = |item: &Item| {
            item.path
                .clone()
                .ok_or_else(|| format!("{} is not mounted anywhere", item.title))
        };
        match self.marked.filter(|m| *m != self.selected) {
            Some(mark) => Ok((reach(&self.items[mark])?, reach(selected)?)),
            None => {
                let origin = selected
                    .origin
                    .clone()
                    .ok_or("mark another entry with Space to compare against")?;
                Ok((reach(selected)?, origin))
            }
        }
    }

    fn start_comparison(&mut self) {
        match self.pair() {
            Err(why) => self.message = why,
            Ok((old, new)) => {
                let (send, receive) = mpsc::channel();
                self.message = format!(
                    "comparing {} -> {} ...",
                    display_path(&old),
                    display_path(&new)
                );
                std::thread::spawn(move || {
                    let result = diff::diff_paths(&old, &new)
                        .map(|report| Comparison { old, new, report })
                        .map_err(|e| format!("{e:#}"));
                    // The receiver is gone if the user moved on.
                    let _ = send.send(result);
                });
                self.pending = Some(receive);
            }
        }
    }

    fn poll(&mut self) {
        let Some(receiver) = &self.pending else {
            return;
        };
        let outcome = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("comparison thread stopped".into()),
            Ok(outcome) => outcome,
        };
        self.pending = None;
        match outcome {
            Ok(comparison) => {
                let mut message = Stats::of(&comparison.report.changes).summary();
                if !comparison.report.errors.is_empty() {
                    message.push_str(&format!(
                        "; INCOMPLETE, {} unreadable entries",
                        comparison.report.errors.len()
                    ));
                }
                self.message = message;
                self.comparison = Some(comparison);
                self.change = 0;
                self.focus = Focus::Changes;
            }
            Err(why) => self.message = sanitize(&why),
        }
    }

    fn selected_change(&self) -> Option<(&Comparison, &Change)> {
        let comparison = self.comparison.as_ref()?;
        Some((comparison, comparison.report.changes.get(self.change)?))
    }

    fn open_change(&mut self) {
        let Some((comparison, change)) = self.selected_change() else {
            return;
        };
        let lines = match diff::content_diff(&comparison.old, &comparison.new, change) {
            Ok(Some(lines)) => lines,
            Ok(None) => vec![DiffLine::Note("no text content difference to show".into())],
            Err(err) => vec![DiffLine::Note(sanitize(&format!("{err:#}")))],
        };
        self.show_text(lines);
    }

    fn show_text(&mut self, lines: Vec<DiffLine>) {
        self.text = lines;
        self.scroll = 0;
        self.focus = Focus::Text;
    }

    fn show_rollback(&mut self) {
        let Some(item) = self.items.get(self.selected) else {
            return;
        };
        let (ItemKind::Tagged, Some(path), Some(origin)) = (item.kind, &item.path, &item.origin)
        else {
            self.message = "rollback instructions exist for timewarp snapshots".into();
            return;
        };
        let text = btrfs::read_mounts().and_then(|mounts| {
            let snapshot = btrfs::tagged_snapshots(std::slice::from_ref(origin))
                .into_iter()
                .find(|s| &s.path == path)
                .context("snapshot no longer exists")?;
            let subvolumes = btrfs::list_subvolumes(origin).unwrap_or_default();
            btrfs::rollback_instructions(&snapshot, &mounts, &subvolumes)
        });
        match text {
            Ok(text) => self.show_text(text.lines().map(|l| DiffLine::Note(sanitize(l))).collect()),
            Err(err) => self.message = format!("{err:#}"),
        }
    }

    fn step(&mut self, delta: isize) {
        let (value, len) = match self.focus {
            Focus::Timeline => (&mut self.selected, self.items.len()),
            Focus::Changes => (
                &mut self.change,
                self.comparison
                    .as_ref()
                    .map_or(0, |c| c.report.changes.len()),
            ),
            Focus::Text => (&mut self.scroll, self.text.len()),
        };
        *value = value
            .saturating_add_signed(delta)
            .min(len.saturating_sub(1));
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::PageUp => self.step(-15),
            KeyCode::PageDown => self.step(15),
            // Scrubbing always moves along the timeline.
            KeyCode::Left | KeyCode::Char('h') => {
                self.focus = Focus::Timeline;
                self.step(-1);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.focus = Focus::Timeline;
                self.step(1);
            }
            KeyCode::Char(' ') => {
                self.marked = (self.marked != Some(self.selected)).then_some(self.selected);
            }
            KeyCode::Char('r') => self.show_rollback(),
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Timeline if self.comparison.is_some() => Focus::Changes,
                    _ => Focus::Timeline,
                };
            }
            KeyCode::Enter => match self.focus {
                Focus::Timeline => self.start_comparison(),
                Focus::Changes => self.open_change(),
                Focus::Text => {}
            },
            KeyCode::Esc => {
                self.focus = match self.focus {
                    Focus::Text if self.comparison.is_some() => Focus::Changes,
                    _ => Focus::Timeline,
                };
            }
            _ => {}
        }
    }

    pub fn draw(&self, frame: &mut Frame) {
        let [scrubber, body, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(body);
        self.draw_scrubber(frame, scrubber);
        self.draw_timeline(frame, left);
        self.draw_detail(frame, right);
        let help = "h/l scrub  j/k move  space mark  enter compare/open  r rollback  \
                    tab pane  esc back  q quit";
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(sanitize(&self.message)),
                Line::styled(help, Style::new().fg(Color::DarkGray)),
            ]),
            footer,
        );
    }

    fn draw_scrubber(&self, frame: &mut Frame, area: Rect) {
        let width = area.width.saturating_sub(2) as usize;
        let count = self.items.len();
        let column = |i: usize| {
            if count < 2 {
                0
            } else {
                i * width.saturating_sub(1) / (count - 1)
            }
        };
        let mut cells = vec!['─'; width];
        for (i, item) in self.items.iter().enumerate() {
            if let Some(cell) = cells.get_mut(column(i)) {
                *cell = match item.kind {
                    ItemKind::Live => '○',
                    ItemKind::Snapshot => '◆',
                    ItemKind::Tagged => '●',
                };
            }
        }
        for (index, glyph) in [(self.marked, 'M'), (Some(self.selected), '▲')] {
            if let Some(cell) = index
                .filter(|i| *i < count)
                .and_then(|i| cells.get_mut(column(i)))
            {
                *cell = glyph;
            }
        }
        frame.render_widget(
            Paragraph::new(cells.into_iter().collect::<String>())
                .block(Block::bordered().title(" timeline: oldest to live ")),
            area,
        );
    }

    fn border(&self, focus: Focus, title: String) -> Block<'static> {
        let style = if self.focus == focus {
            Style::new().fg(Color::Cyan)
        } else {
            Style::new()
        };
        Block::bordered().border_style(style).title(title)
    }

    fn draw_timeline(&self, frame: &mut Frame, area: Rect) {
        let items = self.items.iter().enumerate().map(|(i, item)| {
            let (tag, color) = match item.kind {
                ItemKind::Live => ("live", Color::Green),
                ItemKind::Snapshot => ("snap", Color::Yellow),
                ItemKind::Tagged => ("tag ", Color::Magenta),
            };
            ListItem::new(Line::from(vec![
                Span::raw(if self.marked == Some(i) { "* " } else { "  " }),
                Span::styled(tag, Style::new().fg(color)),
                Span::raw(format!(" {:<19} {}", item.when, sanitize(&item.title))),
            ]))
        });
        let list = List::new(items)
            .block(self.border(Focus::Timeline, " subvolumes & snapshots ".into()))
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default().with_selected(Some(self.selected));
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn draw_detail(&self, frame: &mut Frame, area: Rect) {
        let height = area.height.saturating_sub(2) as usize;
        if self.focus == Focus::Text {
            let lines: Vec<Line> = self
                .text
                .iter()
                .skip(self.scroll)
                .take(height)
                .map(|line| match line {
                    DiffLine::Added(t) => {
                        Line::styled(format!("+{t}"), Style::new().fg(Color::Green))
                    }
                    DiffLine::Removed(t) => {
                        Line::styled(format!("-{t}"), Style::new().fg(Color::Red))
                    }
                    DiffLine::Context(t) => Line::raw(format!(" {t}")),
                    DiffLine::Hunk(t) => Line::styled(t.clone(), Style::new().fg(Color::Cyan)),
                    DiffLine::Header(t) | DiffLine::Note(t) => Line::raw(t.clone()),
                })
                .collect();
            frame.render_widget(
                Paragraph::new(lines).block(self.border(Focus::Text, " inspect ".into())),
                area,
            );
        } else if let Some(comparison) = &self.comparison {
            // Only build the visible window; reports can be enormous.
            let first = self.change.saturating_sub(height.saturating_sub(1));
            let items = comparison
                .report
                .changes
                .iter()
                .skip(first)
                .take(height)
                .map(|change| {
                    let color = match change.kind {
                        ChangeKind::Added => Color::Green,
                        ChangeKind::Removed => Color::Red,
                        ChangeKind::Modified => Color::Yellow,
                    };
                    ListItem::new(Line::styled(
                        change.render(crate::util::Palette::plain()),
                        Style::new().fg(color),
                    ))
                });
            let title = format!(" changes ({}) ", comparison.report.changes.len());
            let list = List::new(items)
                .block(self.border(Focus::Changes, title))
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
            let mut state = ListState::default().with_selected(Some(self.change - first));
            frame.render_stateful_widget(list, area, &mut state);
        } else {
            let detail = self.items.get(self.selected).map_or_else(
                || "No Btrfs subvolumes or snapshots found.".to_string(),
                |item| {
                    let path = item
                        .path
                        .as_deref()
                        .map_or_else(|| "(not mounted)".to_string(), display_path);
                    let origin = item
                        .origin
                        .as_deref()
                        .map(Path::to_string_lossy)
                        .unwrap_or_default();
                    format!(
                        "{}\n\ntime:   {}\npath:   {path}\norigin: {}",
                        sanitize(&item.title),
                        item.when,
                        sanitize(&origin)
                    )
                },
            );
            frame.render_widget(
                Paragraph::new(detail)
                    .wrap(Wrap { trim: false })
                    .block(Block::bordered().title(" details ")),
                area,
            );
        }
    }
}

/// Run the interactive UI until the user quits.
pub fn run() -> Result<()> {
    anyhow::ensure!(
        std::io::IsTerminal::is_terminal(&std::io::stdout()),
        "`timewarp ui` needs an interactive terminal"
    );
    let mut app = App::new(timeline(&cli::gather_status()?));
    let mut terminal = ratatui::try_init().context("cannot initialise the terminal")?;
    let result = (|| -> Result<()> {
        while !app.quit {
            app.poll();
            terminal.draw(|frame| app.draw(frame))?;
            if event::poll(Duration::from_millis(100))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                app.on_key(key);
            }
        }
        Ok(())
    })();
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::fs;
    use std::time::Instant;

    fn item(title: &str, path: &Path, time: i64) -> Item {
        Item {
            title: title.into(),
            kind: ItemKind::Snapshot,
            time,
            when: "2026-01-01 00:00:00".into(),
            path: Some(path.into()),
            origin: None,
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::from(code));
    }

    fn screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn mark_compare_and_inspect() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(a.path().join("f"), "before\n").unwrap();
        fs::write(b.path().join("f"), "after!\n").unwrap();
        let mut app = App::new(vec![item("one", a.path(), 1), item("two", b.path(), 2)]);
        assert!(screen(&app).contains("two"));

        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Enter);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.pending.is_some() && Instant::now() < deadline {
            app.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(screen(&app).contains("M f"));
        press(&mut app, KeyCode::Enter);
        let shown = screen(&app);
        assert!(shown.contains("-before") && shown.contains("+after!"));
        press(&mut app, KeyCode::Char('q'));
        assert!(app.quit);
    }

    #[test]
    fn empty_timeline_is_harmless() {
        let mut app = App::new(Vec::new());
        for code in [
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('r'),
            KeyCode::Tab,
        ] {
            press(&mut app, code);
        }
        assert!(screen(&app).contains("No Btrfs"));
    }
}
