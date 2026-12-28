//! `kernel-warp top`: a live hybrid-core dashboard. Read-only.

use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Row, Table};
use ratatui::{DefaultTerminal, Frame};

use crate::telemetry::{self, CpuTimes, SchedExtStatus, Snapshot};
use crate::topology::{CoreKind, Topology};

const REFRESH: Duration = Duration::from_millis(1000);
const BAR_WIDTH: usize = 20;
const CELL_WIDTH: u16 = BAR_WIDTH as u16 + 16;

struct View {
    status: SchedExtStatus,
    utilization: Vec<(usize, f64)>,
    snapshot: Option<Snapshot>,
    note: String,
}

impl View {
    fn sample(previous: &mut Vec<CpuTimes>) -> Result<Self> {
        let current = telemetry::read_cpu_times()?;
        let utilization = telemetry::utilization(previous, &current);
        *previous = current;

        let status = SchedExtStatus::read();
        let (snapshot, note) = match telemetry::read_snapshot(&status) {
            Ok(Some(s)) => (Some(s), String::new()),
            Ok(None) => (
                None,
                "Latency stats appear while kernel-warp is the active scheduler.".into(),
            ),
            Err(e) => (
                None,
                format!("Cannot read scheduler maps ({e}); try `sudo kernel-warp top`."),
            ),
        };
        Ok(Self {
            status,
            utilization,
            snapshot,
            note,
        })
    }
}

pub fn run() -> Result<()> {
    let topology = Topology::detect()?;
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, &topology);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, topology: &Topology) -> Result<()> {
    let mut previous = telemetry::read_cpu_times()?;
    std::thread::sleep(Duration::from_millis(100));
    loop {
        let view = View::sample(&mut previous)?;
        terminal.draw(|frame| draw(frame, topology, &view))?;

        let deadline = Instant::now() + REFRESH;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if !event::poll(left)? {
                break;
            }
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let ctrl_c = key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL);
                    if ctrl_c || matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                        return Ok(());
                    }
                }
                Event::Resize(..) => {
                    terminal.draw(|f| draw(f, topology, &view))?;
                }
                _ => {}
            }
        }
    }
}

fn load_color(pct: f64) -> Color {
    match pct {
        p if p >= 85.0 => Color::Red,
        p if p >= 50.0 => Color::Yellow,
        _ => Color::Green,
    }
}

fn core_cell(cpu: usize, pct: f64) -> Vec<Span<'static>> {
    let filled = ((pct / 100.0 * BAR_WIDTH as f64).round() as usize).min(BAR_WIDTH);
    vec![
        Span::raw(format!("{cpu:>3} ")),
        Span::styled("|".repeat(filled), Style::new().fg(load_color(pct))),
        Span::raw(" ".repeat(BAR_WIDTH - filled)),
        Span::raw(format!(" {pct:>5.1}%   ")),
    ]
}

/// Lay CPUs out column-major in as many columns as fit.
fn core_grid(ids: &[usize], util: &[(usize, f64)], width: u16) -> Vec<Line<'static>> {
    let columns = usize::from(width / CELL_WIDTH).max(1);
    let rows = ids.len().div_ceil(columns);
    (0..rows)
        .map(|row| {
            let spans: Vec<Span> = ids
                .iter()
                .skip(row)
                .step_by(rows)
                .flat_map(|&id| {
                    let pct = util
                        .iter()
                        .find(|(cpu, _)| *cpu == id)
                        .map_or(0.0, |&(_, u)| u);
                    core_cell(id, pct)
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

fn draw(frame: &mut Frame, topology: &Topology, view: &View) {
    let inner_width = frame.area().width.saturating_sub(2);
    let p_ids = topology.ids_of(CoreKind::Performance);
    let e_ids = topology.ids_of(CoreKind::Efficiency);
    let p_lines = core_grid(&p_ids, &view.utilization, inner_width);
    let e_lines = core_grid(&e_ids, &view.utilization, inner_width);
    let title = |label: &str, ids: &[usize]| {
        let mean = telemetry::mean_utilization(&view.utilization, ids).unwrap_or(0.0);
        format!(" {label} ({} CPUs, avg {mean:.1}%) ", ids.len())
    };

    let [header, p_area, e_area, stats] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(p_lines.len() as u16 + 2),
        Constraint::Length(if e_ids.is_empty() {
            0
        } else {
            e_lines.len() as u16 + 2
        }),
        Constraint::Min(7),
    ])
    .areas(frame.area());

    let status = &view.status;
    let head = Line::from(vec![
        Span::raw("sched_ext: "),
        Span::raw(status.state.clone().unwrap_or_else(|| "unsupported".into())),
        Span::raw("   ops: "),
        Span::styled(
            status
                .ops
                .clone()
                .unwrap_or_else(|| "(default scheduler)".into()),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "   rejected: {}",
            status.nr_rejected.map_or("-".into(), |n| n.to_string())
        )),
    ]);
    frame.render_widget(
        Paragraph::new(head).block(Block::bordered().title(" kernel-warp top  (q quits) ")),
        header,
    );
    frame.render_widget(
        Paragraph::new(p_lines).block(Block::bordered().title(title("P-cores", &p_ids))),
        p_area,
    );
    if !e_ids.is_empty() {
        frame.render_widget(
            Paragraph::new(e_lines).block(Block::bordered().title(title("E-cores", &e_ids))),
            e_area,
        );
    }

    let block = Block::bordered().title(" Wake-to-run latency ");
    let Some(snapshot) = &view.snapshot else {
        frame.render_widget(Paragraph::new(view.note.clone()).block(block), stats);
        return;
    };
    let rows = snapshot.latency.iter().map(|l| {
        Row::new([
            l.class.to_string(),
            l.samples.to_string(),
            format!("{:.1}", l.avg_us),
            format!("<{}", l.p50_us),
            format!("<{}", l.p99_us),
            l.max_us.to_string(),
        ])
    });
    let c = &snapshot.counters;
    let footer = format!(
        "direct {}  preempts {}  bg->P {}  latency->E {}  starvation rescues {}",
        c.direct, c.preempt_kicks, c.overflow_to_pcore, c.spill_to_ecore, c.starvation_rescues
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(10),
        ],
    )
    .header(
        Row::new(["class", "samples", "avg us", "p50 us", "p99 us", "max us"])
            .style(Style::new().add_modifier(Modifier::BOLD)),
    )
    .block(block.title_bottom(footer));
    frame.render_widget(table, stats);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf_loader::{NR_BUCKETS, NR_CLASSES};
    use crate::topology::{Cpu, DetectionSource};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render(snapshot: Option<Snapshot>) -> String {
        let cpu = |id, kind| Cpu {
            id,
            kind,
            thread_siblings: vec![id],
            capacity: None,
            max_freq_khz: None,
        };
        let topology = Topology {
            source: DetectionSource::Homogeneous,
            cpus: vec![cpu(0, CoreKind::Performance), cpu(1, CoreKind::Efficiency)],
        };
        let view = View {
            status: SchedExtStatus {
                ops: Some("kernel_warp".into()),
                ..Default::default()
            },
            utilization: vec![(0, 90.0), (1, 10.0)],
            snapshot,
            note: "no stats".into(),
        };
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, &topology, &view)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn renders_cores_and_ops_name() {
        let screen = render(None);
        for needle in ["P-cores", "E-cores", "kernel_warp", "90.0%", "no stats"] {
            assert!(screen.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn renders_latency_table() {
        let snapshot = telemetry::decode_snapshot(&[1; 20], &[[0; NR_BUCKETS]; NR_CLASSES]);
        let screen = render(Some(snapshot));
        for needle in ["audio-rt", "interactive", "background", "p99 us"] {
            assert!(screen.contains(needle), "missing {needle}");
        }
    }
}
