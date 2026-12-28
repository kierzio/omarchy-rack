//! Parametric EQ: RBJ biquads, the AutoEQ `ParametricEQ.txt` format, and the
//! built-in device profiles.

use std::f64::consts::PI;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::fir::{self, SAMPLE_RATE};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterKind {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

impl FilterKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Peak => "PK",
            Self::LowShelf => "LS",
            Self::HighShelf => "HS",
            Self::LowPass => "LP",
            Self::HighPass => "HP",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Filter {
    pub kind: FilterKind,
    pub fc: f64,
    pub gain_db: f64,
    pub q: f64,
}

/// Normalised biquad coefficients (`a0 == 1`).
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    pub b: [f64; 3],
    pub a: [f64; 3],
}

impl Filter {
    /// Audio EQ Cookbook (R. Bristow-Johnson) coefficients.
    pub fn biquad(&self, sample_rate: f64) -> Biquad {
        let amp = 10f64.powf(self.gain_db / 40.0);
        let w = 2.0 * PI * self.fc / sample_rate;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * self.q);
        let shelf = 2.0 * amp.sqrt() * alpha;
        let (b, a) = match self.kind {
            FilterKind::Peak => (
                [1.0 + alpha * amp, -2.0 * cos, 1.0 - alpha * amp],
                [1.0 + alpha / amp, -2.0 * cos, 1.0 - alpha / amp],
            ),
            FilterKind::LowShelf => (
                [
                    amp * ((amp + 1.0) - (amp - 1.0) * cos + shelf),
                    2.0 * amp * ((amp - 1.0) - (amp + 1.0) * cos),
                    amp * ((amp + 1.0) - (amp - 1.0) * cos - shelf),
                ],
                [
                    (amp + 1.0) + (amp - 1.0) * cos + shelf,
                    -2.0 * ((amp - 1.0) + (amp + 1.0) * cos),
                    (amp + 1.0) + (amp - 1.0) * cos - shelf,
                ],
            ),
            FilterKind::HighShelf => (
                [
                    amp * ((amp + 1.0) + (amp - 1.0) * cos + shelf),
                    -2.0 * amp * ((amp - 1.0) + (amp + 1.0) * cos),
                    amp * ((amp + 1.0) + (amp - 1.0) * cos - shelf),
                ],
                [
                    (amp + 1.0) - (amp - 1.0) * cos + shelf,
                    2.0 * ((amp - 1.0) - (amp + 1.0) * cos),
                    (amp + 1.0) - (amp - 1.0) * cos - shelf,
                ],
            ),
            FilterKind::LowPass => (
                [(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0],
                [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
            ),
            FilterKind::HighPass => (
                [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0],
                [1.0 + alpha, -2.0 * cos, 1.0 - alpha],
            ),
        };
        Biquad {
            b: b.map(|v| v / a[0]),
            a: a.map(|v| v / a[0]),
        }
    }
}

impl Biquad {
    pub fn magnitude_db(&self, f: f64, sample_rate: f64) -> f64 {
        let w = 2.0 * PI * f / sample_rate;
        let eval = |c: &[f64; 3]| {
            let re = c[0] + c[1] * w.cos() + c[2] * (2.0 * w).cos();
            let im = c[1] * w.sin() + c[2] * (2.0 * w).sin();
            re.hypot(im)
        };
        fir::gain_to_db(eval(&self.b) / eval(&self.a))
    }

    /// Filter a signal (direct form I).
    #[cfg(test)]
    pub fn process(&self, x: &[f32]) -> Vec<f32> {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        x.iter()
            .map(|&s| {
                let s = s as f64;
                let y = self.b[0] * s + self.b[1] * x1 + self.b[2] * x2
                    - self.a[1] * y1
                    - self.a[2] * y2;
                (x2, x1, y2, y1) = (x1, s, y1, y);
                y as f32
            })
            .collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParametricEq {
    pub preamp_db: Option<f64>,
    pub filters: Vec<Filter>,
}

impl ParametricEq {
    /// Combined cascade gain at `f` Hz, excluding preamp.
    pub fn response_db(&self) -> impl Fn(f64) -> f64 {
        let sr = SAMPLE_RATE as f64;
        let biquads: Vec<Biquad> = self.filters.iter().map(|f| f.biquad(sr)).collect();
        move |f| biquads.iter().map(|b| b.magnitude_db(f, sr)).sum()
    }

    /// Parse AutoEQ / Equalizer APO `ParametricEQ.txt` content.
    pub fn parse(text: &str) -> Result<Self> {
        let mut eq = Self::default();
        for (number, line) in text.lines().enumerate() {
            let line = line.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            parse_line(line, &mut eq).with_context(|| format!("line {}: {line:?}", number + 1))?;
            ensure!(eq.filters.len() <= 64, "more than 64 filters");
        }
        ensure!(
            eq.preamp_db.is_some() || !eq.filters.is_empty(),
            "no `Preamp:` or `Filter` lines found"
        );
        Ok(eq)
    }
}

fn number(token: Option<&str>, what: &str, min: f64, max: f64) -> Result<f64> {
    let token = token.with_context(|| format!("missing {what}"))?;
    let v: f64 = token
        .parse()
        .with_context(|| format!("invalid {what} {token:?}"))?;
    ensure!(
        v.is_finite() && (min..=max).contains(&v),
        "{what} {v} outside {min}..{max}"
    );
    Ok(v)
}

fn parse_line(line: &str, eq: &mut ParametricEq) -> Result<()> {
    let Some((key, rest)) = line.split_once(':') else {
        bail!("expected `Preamp:` or `Filter N:`");
    };
    let mut tokens = rest.split_whitespace();
    let key = key.trim().to_ascii_lowercase();
    if key == "preamp" {
        eq.preamp_db = Some(number(tokens.next(), "preamp", -60.0, 30.0)?);
        return Ok(());
    }
    ensure!(key.starts_with("filter"), "unknown directive {key:?}");
    match tokens.next().map(str::to_ascii_uppercase).as_deref() {
        Some("ON") => {}
        Some("OFF") => return Ok(()),
        _ => bail!("expected ON or OFF"),
    }
    let kind = match tokens.next().map(str::to_ascii_uppercase).as_deref() {
        Some("PK" | "PEQ" | "MODAL") => FilterKind::Peak,
        Some("LS" | "LSC" | "LSQ") => FilterKind::LowShelf,
        Some("HS" | "HSC" | "HSQ") => FilterKind::HighShelf,
        Some("LP" | "LPQ") => FilterKind::LowPass,
        Some("HP" | "HPQ") => FilterKind::HighPass,
        Some("NONE") => return Ok(()),
        other => bail!("unsupported filter type {other:?}"),
    };
    let (mut fc, mut gain, mut q) = (None, None, None);
    while let Some(token) = tokens.next() {
        match token.to_ascii_lowercase().as_str() {
            "fc" => fc = Some(number(tokens.next(), "Fc", 1.0, 23_900.0)?),
            "gain" => gain = Some(number(tokens.next(), "Gain", -60.0, 40.0)?),
            "q" => q = Some(number(tokens.next(), "Q", 0.05, 100.0)?),
            "hz" | "db" => {}
            other => bail!("unexpected token {other:?}"),
        }
    }
    let has_gain = !matches!(kind, FilterKind::LowPass | FilterKind::HighPass);
    if has_gain {
        ensure!(gain.is_some(), "missing Gain");
    }
    if kind == FilterKind::Peak {
        ensure!(q.is_some(), "missing Q");
    }
    eq.filters.push(Filter {
        kind,
        fc: fc.context("missing Fc")?,
        gain_db: if has_gain { gain.unwrap_or(0.0) } else { 0.0 },
        q: q.unwrap_or(std::f64::consts::FRAC_1_SQRT_2),
    });
    Ok(())
}

pub struct Builtin {
    pub name: &'static str,
    pub description: &'static str,
    pub provenance: &'static str,
    eq: &'static str,
}

impl Builtin {
    pub fn eq(&self) -> ParametricEq {
        if self.eq.is_empty() {
            return ParametricEq::default();
        }
        ParametricEq::parse(self.eq).expect("built-in profiles are covered by tests")
    }
}

pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "flat",
        description: "No correction",
        provenance: "identity",
        eq: "",
    },
    Builtin {
        name: "mackie-cr3",
        description: "Mackie CR3 desktop monitors",
        provenance: "ESTIMATE, hand-tuned from published review descriptions, not measured",
        eq: include_str!("../profiles/mackie-cr3.txt"),
    },
    Builtin {
        name: "sennheiser-hd280pro",
        description: "Sennheiser HD 280 Pro",
        provenance: "oratory1990 measurement via AutoEq (MIT)",
        eq: include_str!("../profiles/sennheiser-hd280pro.txt"),
    },
    Builtin {
        name: "sennheiser-hd458bt",
        description: "Sennheiser HD 458BT",
        provenance: "PROXY: oratory1990 HD 450BT (sibling model) via AutoEq (MIT)",
        eq: include_str!("../profiles/sennheiser-hd458bt.txt"),
    },
    Builtin {
        name: "austrian-audio-hix25bt",
        description: "Austrian Audio Hi-X25BT",
        provenance: "ESTIMATE, hand-tuned, no published measurement found",
        eq: include_str!("../profiles/austrian-audio-hix25bt.txt"),
    },
    Builtin {
        name: "airpods-pro-3",
        description: "Apple AirPods Pro 3",
        provenance: "ESTIMATE, hand-tuned from published review descriptions, not measured",
        eq: include_str!("../profiles/airpods-pro-3.txt"),
    },
];

pub fn builtin(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|b| b.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\u{feff}Preamp: -6.2 dB\r\n\
        # comment\r\n\
        Filter 1: ON LSC Fc 105 Hz Gain 6.5 dB Q 0.70\r\n\
        Filter 2: ON PK Fc 2417 Hz Gain -4.2 dB Q 0.56\r\n\
        Filter 3: OFF PK Fc 100 Hz Gain 9 dB Q 1\r\n\
        Filter 4: ON HSC Fc 10000 Hz Gain 3.0 dB Q 0.70\r\n\
        Filter 5: ON LS Fc 80 Hz Gain -2 dB\r\n\
        Filter 6: ON None\r\n";

    #[test]
    fn parses_autoeq_text() {
        let eq = ParametricEq::parse(SAMPLE).unwrap();
        assert_eq!(eq.preamp_db, Some(-6.2));
        assert_eq!(eq.filters.len(), 4);
        assert_eq!(
            eq.filters[1],
            Filter {
                kind: FilterKind::Peak,
                fc: 2417.0,
                gain_db: -4.2,
                q: 0.56
            }
        );
        assert_eq!(eq.filters[0].kind, FilterKind::LowShelf);
        assert_eq!(eq.filters[2].kind, FilterKind::HighShelf);
        assert!((eq.filters[3].q - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-9);
    }

    #[test]
    fn rejects_malformed_input() {
        for bad in [
            "",
            "hello",
            "Filter 1: ON PK Fc 100 Hz Gain 1 dB",
            "Filter 1: ON PK Gain 1 dB Q 1",
            "Filter 1: ON PK Fc abc Hz Gain 1 dB Q 1",
            "Filter 1: ON PK Fc 30000 Hz Gain 1 dB Q 1",
            "Filter 1: ON PK Fc 100 Hz Gain nan dB Q 1",
            "Filter 1: ON PK Fc 100 Hz Gain 1 dB Q 0",
            "Filter 1: ON XX Fc 100 Hz",
            "Filter 1: MAYBE PK",
        ] {
            assert!(ParametricEq::parse(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn biquad_shapes_have_expected_gains() {
        let at = |kind, gain_db, f| {
            Filter {
                kind,
                fc: 1000.0,
                gain_db,
                q: 0.707,
            }
            .biquad(48_000.0)
            .magnitude_db(f, 48_000.0)
        };
        assert!((at(FilterKind::Peak, 5.0, 1000.0) - 5.0).abs() < 1e-9);
        assert!((at(FilterKind::LowShelf, 4.0, 10.0) - 4.0).abs() < 0.01);
        assert!(at(FilterKind::LowShelf, 4.0, 20_000.0).abs() < 0.01);
        assert!((at(FilterKind::HighShelf, -4.0, 23_000.0) + 4.0).abs() < 0.01);
        assert!((at(FilterKind::LowPass, 0.0, 1000.0) + 3.01).abs() < 0.01);
        assert!(at(FilterKind::HighPass, 0.0, 30.0) < -55.0);
    }

    #[test]
    fn every_builtin_parses() {
        for b in BUILTINS {
            let eq = b.eq();
            assert_eq!(eq.filters.is_empty(), b.name == "flat", "{}", b.name);
        }
    }

    #[test]
    fn compiled_fir_matches_biquad_cascade() {
        let eq = builtin("sennheiser-hd280pro").unwrap().eq();
        let curve = eq.response_db();
        let h = fir::design(&curve, 16_384);
        let got = fir::magnitude_db(&h);
        for (k, &db) in got.iter().enumerate() {
            let f = fir::bin_hz(k, fir::DESIGN_FFT);
            if (20.0..20_000.0).contains(&f) {
                let want = curve(f).min(fir::MAX_BOOST_DB);
                assert!((db - want).abs() < 0.25, "{f} Hz: {db} vs {want}");
            }
        }
    }
}
