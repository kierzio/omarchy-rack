//! Terminal Bode magnitude plot.

use std::fmt::Write;

use crate::fir::{bin_hz, DESIGN_FFT};

const WIDTH: usize = 72;
const F_LO: f64 = 20.0;
const F_HI: f64 = 20_000.0;
const TICKS: [(f64, &str); 10] = [
    (20.0, "20"),
    (50.0, "50"),
    (100.0, "100"),
    (200.0, "200"),
    (500.0, "500"),
    (1000.0, "1k"),
    (2000.0, "2k"),
    (5000.0, "5k"),
    (10_000.0, "10k"),
    (20_000.0, "20k"),
];

fn column(f: f64) -> usize {
    ((f / F_LO).ln() / (F_HI / F_LO).ln() * (WIDTH - 1) as f64).round() as usize
}

/// Value per column: the largest excursion inside the column's band, so narrow
/// features are not skipped. `db` holds design-grid bins.
fn columns(db: &[f64]) -> Vec<f64> {
    let ratio = (F_HI / F_LO).powf(1.0 / (WIDTH - 1) as f64);
    let spacing = bin_hz(1, DESIGN_FFT);
    (0..WIDTH)
        .map(|c| {
            let centre = F_LO * ratio.powi(c as i32);
            let lo = (centre / ratio.sqrt() / spacing).ceil() as usize;
            let hi = (centre * ratio.sqrt() / spacing) as usize;
            let nearest = (centre / spacing).round() as usize;
            db[lo.min(nearest)..=hi.max(nearest).min(db.len() - 1)]
                .iter()
                .copied()
                .max_by(|a, b| a.abs().total_cmp(&b.abs()))
                .unwrap_or(0.0)
        })
        .collect()
}

/// Plot one or two responses (left `*`, right `+`, both `#`).
pub fn render(left: &[f64], right: Option<&[f64]>) -> String {
    let l = columns(left);
    let r = right.map(columns);
    let extreme = l
        .iter()
        .chain(r.iter().flatten())
        .fold(0.0f64, |m, v| m.max(v.abs()));
    // dB per text row, chosen so the plot stays about 17 to 25 rows tall.
    let step = [0.5, 1.0, 1.5, 2.0, 3.0, 6.0]
        .into_iter()
        .find(|s| extreme <= s * 12.0)
        .unwrap_or(12.0);
    let half = ((extreme / step).ceil() as i64).clamp(8, 12);
    let row_of = |v: f64| (v / step).round().clamp(-half as f64, half as f64) as i64;

    let mut out = String::new();
    for row in (-half..=half).rev() {
        let label = if row % 2 == 0 {
            format!("{:>+6.1}", row as f64 * step)
        } else {
            " ".repeat(6)
        };
        let mut line = String::with_capacity(WIDTH);
        for c in 0..WIDTH {
            let on_l = row_of(l[c]) == row;
            let on_r = r.as_ref().is_some_and(|r| row_of(r[c]) == row);
            line.push(match (on_l, on_r, r.is_some()) {
                (true, true, _) => '#',
                (true, false, _) => '*',
                (false, true, _) => '+',
                _ if row == 0 => '-',
                _ => ' ',
            });
        }
        let _ = writeln!(out, "{label} |{}", line.trim_end());
    }
    let mut axis = vec![b'-'; WIDTH];
    let mut labels = vec![b' '; WIDTH + 3];
    for (f, text) in TICKS {
        let c = column(f);
        axis[c] = b'+';
        let start = c.saturating_sub(text.len() / 2);
        labels[start..start + text.len()].copy_from_slice(text.as_bytes());
    }
    let _ = writeln!(out, "    dB +{}", String::from_utf8_lossy(&axis));
    let _ = writeln!(
        out,
        "        {} Hz",
        String::from_utf8_lossy(&labels).trim_end()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plots_a_flat_line_and_narrow_peaks() {
        let mut db = vec![0.0; DESIGN_FFT / 2 + 1];
        let flat = render(&db, None);
        assert!(flat.contains(&"*".repeat(WIDTH)));
        assert!(flat.contains("1k") && flat.contains("20k"));
        db[(1000.0 / bin_hz(1, DESIGN_FFT)) as usize] = 6.0;
        let peaked = render(&db, None);
        let row = peaked.lines().find(|l| l.starts_with("  +6.0")).unwrap();
        assert_eq!(row.matches('*').count(), 1);
    }
}
