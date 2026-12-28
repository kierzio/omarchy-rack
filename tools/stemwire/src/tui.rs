//! Four-fader terminal mixer.

use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use stemwire_ladspa::shm::{Shm, MAX_GAIN_MDB, MIN_GAIN_MDB};
use stemwire_ladspa::{STEMS, STEM_NAMES};

use crate::control::{to_db, PRESETS};

const COLORS: [Color; STEMS] = [Color::Magenta, Color::Yellow, Color::Blue, Color::Green];
const METER_FLOOR_DB: f32 = -60.0;

pub struct App {
    pub selected: usize,
    /// Meters are only shown while the engine is running.
    pub live: bool,
    seen_callbacks: u64,
    last_advance: Option<Instant>,
}

impl App {
    pub fn new(shm: &Shm) -> Self {
        Self {
            selected: 0,
            live: false,
            seen_callbacks: shm.callbacks(),
            last_advance: None,
        }
    }

    pub fn tick(&mut self, shm: &Shm, now: Instant) {
        let count = shm.callbacks();
        if count != self.seen_callbacks {
            self.seen_callbacks = count;
            self.last_advance = Some(now);
        }
        self.live = self
            .last_advance
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(500));
    }

    /// Returns false when the user quits.
    pub fn key(&mut self, key: KeyEvent, shm: &Shm) -> bool {
        let s = self.selected;
        let nudge = |db: f32| shm.set_gain_db(s, (shm.gain_db(s) + db).max(-60.0));
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return false,
            KeyCode::Char('q') | KeyCode::Esc => return false,
            KeyCode::Left | KeyCode::Char('h') => self.selected = (s + STEMS - 1) % STEMS,
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => self.selected = (s + 1) % STEMS,
            KeyCode::Up | KeyCode::Char('k') => nudge(1.0),
            KeyCode::Down | KeyCode::Char('j') => nudge(-1.0),
            KeyCode::PageUp | KeyCode::Char('K') => nudge(6.0),
            KeyCode::PageDown | KeyCode::Char('J') => nudge(-6.0),
            KeyCode::Char('0') => shm.set_gain_db(s, 0.0),
            KeyCode::Char('m') => shm.set_muted(s, !shm.muted(s)),
            KeyCode::Char('s') => shm.set_soloed(s, !shm.soloed(s)),
            KeyCode::Char('b') => shm.set_bypass(!shm.bypass()),
            KeyCode::Char(c @ '1'..='5') => PRESETS[c as usize - '1' as usize].apply(shm),
            _ => {}
        }
        true
    }

    pub fn draw(&self, frame: &mut Frame, shm: &Shm) {
        let [header, faders, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(2),
        ])
        .areas(frame.area());

        let engine = if self.live {
            Span::styled(
                format!("● live {} Hz", shm.sample_rate()),
                Style::new().fg(Color::Green),
            )
        } else {
            Span::styled("○ engine idle", Style::new().fg(Color::DarkGray))
        };
        let mut title = vec![engine];
        if shm.bypass() {
            title.push(Span::styled(
                "   BYPASS",
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(title)).block(Block::bordered().title(" stemwire ")),
            header,
        );

        let columns: [Rect; STEMS] =
            Layout::horizontal([Constraint::Ratio(1, 4); STEMS]).areas(faders);
        for (s, area) in columns.into_iter().enumerate() {
            self.draw_stem(frame, shm, s, area);
        }

        frame.render_widget(
            Paragraph::new(vec![
                Line::from(
                    "←/→ select  ↑/↓ ±1 dB  PgUp/PgDn ±6 dB  0 reset  m mute  s solo  b bypass",
                ),
                Line::from("1 flat  2 karaoke  3 drums-only  4 bass-isolate  5 acapella  q quit"),
            ])
            .style(Style::new().fg(Color::DarkGray)),
            footer,
        );
    }

    fn draw_stem(&self, frame: &mut Frame, shm: &Shm, s: usize, area: Rect) {
        let selected = s == self.selected;
        let border = if selected {
            Style::new().fg(COLORS[s]).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::DarkGray)
        };
        let marker = if selected { "▶ " } else { "" };
        let block = Block::bordered()
            .border_style(border)
            .title(format!(" {marker}{} ", STEM_NAMES[s].to_uppercase()));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [body, info] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).areas(inner);
        let height = body.height as usize;
        let (min, max) = (MIN_GAIN_MDB as f32 / 1000.0, MAX_GAIN_MDB as f32 / 1000.0);
        let gain = shm.gain_db(s);
        let knob =
            (((gain - min) / (max - min)) * height.saturating_sub(1) as f32).round() as usize;
        let (rms, peak) = if self.live {
            (shm.rms(s), shm.peak(s))
        } else {
            (0.0, 0.0)
        };
        let cells = |v: f32| {
            let norm = ((to_db(v) - METER_FLOOR_DB) / -METER_FLOOR_DB).clamp(0.0, 1.0);
            (norm * height as f32).round() as usize
        };
        let (level, hold) = (cells(rms), cells(peak));
        let lines: Vec<Line> = (0..height)
            .rev()
            .map(|row| {
                let fader = if row == knob { "━█━" } else { " │ " };
                let meter = if row < level {
                    "██"
                } else if hold > 0 && row + 1 == hold {
                    "▔▔"
                } else {
                    "··"
                };
                Line::from(vec![
                    Span::styled(fader, border),
                    Span::raw("   "),
                    Span::styled(meter, Style::new().fg(COLORS[s])),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).centered(), body);

        let flag = |on: bool, text: &'static str, color: Color| {
            let style = if on {
                Style::new().fg(Color::Black).bg(color)
            } else {
                Style::new().fg(Color::DarkGray)
            };
            Span::styled(text, style)
        };
        let readout = if gain <= min {
            "-inf dB".into()
        } else {
            format!("{gain:+.1} dB")
        };
        let rms_text = if rms > 1e-6 {
            format!("rms {:.0}", to_db(rms))
        } else {
            "rms —".into()
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(readout),
                Line::from(vec![
                    flag(shm.muted(s), " M ", Color::Red),
                    Span::raw(" "),
                    flag(shm.soloed(s), " S ", Color::Yellow),
                ]),
                Line::from(rms_text),
            ])
            .centered(),
            info,
        );
    }
}

pub fn run(shm: &Shm) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let mut app = App::new(shm);
    let result = (|| -> Result<()> {
        loop {
            app.tick(shm, Instant::now());
            terminal.draw(|f| app.draw(f, shm))?;
            if event::poll(Duration::from_millis(33))? {
                if let Event::Key(key) = event::read()? {
                    if key.kind != KeyEventKind::Release && !app.key(key, shm) {
                        return Ok(());
                    }
                }
            }
        }
    })();
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn keys_drive_shared_state_and_screen_renders() {
        let path = std::env::temp_dir().join(format!("stemwire-tui-{}", std::process::id()));
        let shm = Shm::open(&path).unwrap();
        let mut app = App::new(&shm);
        let press = |app: &mut App, code| app.key(KeyEvent::new(code, KeyModifiers::NONE), &shm);

        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('m'));
        assert_eq!((shm.gain_db(1), shm.muted(1)), (-1.0, true));
        press(&mut app, KeyCode::Char('2'));
        assert!(shm.muted(0) && !shm.muted(1));
        assert_eq!(shm.gain_db(1), 0.0);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char('s'));
        assert!(shm.soloed(0));
        assert!(!press(&mut app, KeyCode::Char('q')));

        for size in [(100, 30), (20, 8)] {
            let mut term = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
            term.draw(|f| app.draw(f, &shm)).unwrap();
            if size.0 == 100 {
                let text: String = term
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                for label in ["VOCALS", "DRUMS", "BASS", "OTHER", "engine idle"] {
                    assert!(text.contains(label), "missing {label}");
                }
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}
