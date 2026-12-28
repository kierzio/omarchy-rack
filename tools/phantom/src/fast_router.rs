//! Deterministic, offline intent parser.
//!
//! Two rules keep it safe:
//! * every pattern must match a whole clause, so a command word buried in a
//!   sentence does nothing;
//! * parsing is all-or-nothing, so one unrecognised or negated clause means no
//!   action at all.

use std::sync::LazyLock;

use regex_lite::{Captures, Regex};

use crate::tools::{
    GlowPattern, GpuProfile, MatrixMode, MediaCommand, PhantomAction, SnapDirection, Switch,
};

#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    pub clause: String,
    pub reason: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not understand {:?}: {}", self.clause, self.reason)
    }
}

impl std::error::Error for ParseError {}

const DEFAULT_STEP: f64 = 3.0;

fn re(pattern: &str) -> Regex {
    Regex::new(&format!("^(?:{pattern})$")).expect("static pattern")
}

type Build = fn(&Captures) -> Result<PhantomAction, String>;

/// Things that mean "the studio monitors / system audio".
const AUDIO: &str = "(?:(?:studio |monitor )?(?:mackies|mackie|speakers|speaker|monitors)|audio|sound|volume|output)";
/// Words that refer to the focused window.
const THIS: &str =
    "(?:it|that|this|window|this window|that window|active window|current window|focused window)";
const SCREEN: &str = "(?:screen|monitor|display)";

fn mute(state: Switch) -> PhantomAction {
    PhantomAction::MonitorMute { state }
}

fn dim(state: Switch) -> PhantomAction {
    PhantomAction::MonitorDim { state }
}

fn matrix(mode: MatrixMode) -> PhantomAction {
    PhantomAction::MonitorMatrix { mode }
}

fn media(action: MediaCommand, player: Option<&str>) -> PhantomAction {
    PhantomAction::Media {
        action,
        // Only named players narrow the target; "music" and "video" do not.
        player: player
            .filter(|p| matches!(*p, "spotify" | "firefox" | "chromium" | "mpv" | "vlc"))
            .map(str::to_string),
    }
}

fn gpu(word: &str) -> PhantomAction {
    let mode = match word {
        "ai" => GpuProfile::Ai,
        "rl" | "training" => GpuProfile::Rl,
        "game" | "gaming" => GpuProfile::Game,
        _ => GpuProfile::Daily,
    };
    PhantomAction::GpuMode { mode }
}

fn target(word: &str) -> String {
    static PRONOUN: LazyLock<Regex> = LazyLock::new(|| re(THIS));
    if PRONOUN.is_match(word) {
        "active".into()
    } else {
        word.trim_end_matches(" window").into()
    }
}

fn direction(word: &str) -> SnapDirection {
    match word {
        "left" => SnapDirection::Left,
        "right" => SnapDirection::Right,
        "up" | "top" => SnapDirection::Up,
        _ => SnapDirection::Down,
    }
}

fn selector(word: &str) -> String {
    match word {
        "vertical" | "tall" => "portrait",
        "centre" | "middle" => "center",
        "primary" | "big" | "4k" => "main",
        "other" => "next",
        "horizontal" => "landscape",
        w => w,
    }
    .to_string()
}

fn number(text: &str) -> Result<f64, String> {
    text.parse().map_err(|_| format!("bad number {text:?}"))
}

fn workspace(text: &str) -> Result<u32, String> {
    text.parse()
        .map_err(|_| format!("bad workspace number {text:?}"))
}

fn volume_step(
    up: bool,
    amount: Option<&str>,
    qualifier: Option<&str>,
) -> Result<PhantomAction, String> {
    let size = match (amount, qualifier) {
        (Some(n), _) => number(n)?.abs(),
        (None, Some("a bit" | "a little" | "slightly" | "a little bit")) => 1.5,
        (None, Some("a lot" | "way")) => 6.0,
        _ => DEFAULT_STEP,
    };
    Ok(PhantomAction::MonitorVolumeDelta {
        delta_db: if up { size } else { -size },
    })
}

static RULES: LazyLock<Vec<(Regex, Build)>> = LazyLock::new(|| {
    use PhantomAction as A;
    let amount = r"(?: (?:by )?(?P<n>\d+(?:\.\d+)?)(?: ?(?:db|decibels?))?)?";
    let qual = r"(?: (?P<q>a bit|a little bit|a little|slightly|a lot))?";
    let rules: Vec<(String, Build)> = vec![
        // Volume, absolute.
        (
            format!(r"(?:(?:set|turn|put|change) )?(?:{AUDIO}(?: volume| level)?) (?:to|at) (?P<n>-?\d+(?:\.\d+)?)(?: ?(?:db|decibels?))?"),
            |c| {
                let db = number(&c["n"])?;
                if db > 0.0 {
                    return Err(format!("volume is in dB at or below 0; did you mean -{db}?"));
                }
                Ok(A::MonitorVolumeDb { db })
            },
        ),
        // Volume, relative.
        (
            format!(r"(?:turn|crank|bring) (?:(?:{AUDIO}|it) )?(?P<d>up|down){qual}{amount}"),
            |c| volume_step(&c["d"] == "up", c.name("n").map(|m| m.as_str()), c.name("q").map(|m| m.as_str())),
        ),
        (
            format!(r"(?:turn|crank|bring) (?P<d>up|down) (?:{AUDIO}){qual}{amount}"),
            |c| volume_step(&c["d"] == "up", c.name("n").map(|m| m.as_str()), c.name("q").map(|m| m.as_str())),
        ),
        (
            format!(r"(?:{AUDIO}) (?P<d>up|down){qual}{amount}"),
            |c| volume_step(&c["d"] == "up", c.name("n").map(|m| m.as_str()), c.name("q").map(|m| m.as_str())),
        ),
        (
            format!(r"(?P<d>raise|increase|boost|lower|decrease|reduce) (?:{AUDIO}|it)(?: volume)?{qual}{amount}"),
            |c| volume_step(matches!(&c["d"], "raise" | "increase" | "boost"), c.name("n").map(|m| m.as_str()), c.name("q").map(|m| m.as_str())),
        ),
        (
            format!(r"(?:(?P<q>a bit|a little bit|a little|slightly|a lot|way) )?(?P<d>louder|quieter|softer){amount}"),
            |c| volume_step(&c["d"] == "louder", c.name("n").map(|m| m.as_str()), c.name("q").map(|m| m.as_str())),
        ),
        // Mute.
        (format!(r"unmute(?: {AUDIO})?|turn on {AUDIO}|turn {AUDIO} (?:back )?on|mute off"), |_| Ok(mute(Switch::Off))),
        (format!(r"mute(?: {AUDIO})?|silence(?: {AUDIO})?|shut up|turn off {AUDIO}|turn {AUDIO} off|mute on"), |_| Ok(mute(Switch::On))),
        (format!(r"toggle mute(?: {AUDIO})?"), |_| Ok(mute(Switch::Toggle))),
        // Dim.
        (format!(r"(?:undim|un-dim)(?: {AUDIO})?|dim off|(?:turn off|disable) dim|dim {AUDIO} off"), |_| Ok(dim(Switch::Off))),
        (format!(r"dim(?: {AUDIO})?(?: on)?|(?:turn on|enable) dim"), |_| Ok(dim(Switch::On))),
        (format!(r"toggle dim(?: {AUDIO})?"), |_| Ok(dim(Switch::Toggle))),
        // Matrix.
        (r"(?:(?:check|go|switch to|set|flip to|listen in) )?mono(?: check| mode)?|(?:do a )?mono check|check (?:it )?in mono".into(), |_| Ok(matrix(MatrixMode::Mono))),
        (r"(?:(?:go|switch|back) (?:back )?(?:to )?)?stereo(?: mode)?|unsolo|mono off".into(), |_| Ok(matrix(MatrixMode::Stereo))),
        (r"solo (?:the )?left(?: channel| speaker)?".into(), |_| Ok(matrix(MatrixMode::SoloL))),
        (r"solo (?:the )?right(?: channel| speaker)?".into(), |_| Ok(matrix(MatrixMode::SoloR))),
        (r"(?:(?:check|solo|switch to) )?(?:side|sides)(?: only| check| mode| signal)?".into(), |_| Ok(matrix(MatrixMode::Side))),
        (r"swap (?:channels|speakers|left right|stereo)".into(), |_| Ok(matrix(MatrixMode::Swap))),
        (r"(?:flip|invert) (?:polarity|phase)|polarity (?:check|flip)|phase check".into(), |_| Ok(matrix(MatrixMode::PolarityR))),
        // EQ.
        (r"(?:(?:turn on|enable) (?:room )?eq|(?:room )?eq on)".into(), |_| Ok(A::MonitorEq { enabled: true })),
        (r"(?:(?:turn off|disable|bypass) (?:room )?eq|(?:room )?eq (?:off|bypass))".into(), |_| Ok(A::MonitorEq { enabled: false })),
        // Local AI and GPU.
        (
            r"(?:kill|stop|shut down|shutdown|unload|quit) (?:ollama|qwen(?: ?4)?|llm|llama(?: server)?|ai(?: server| models?)?|local (?:ai|llm|models?)|language model)|free(?: up)? (?:vram|gpu(?: memory)?)".into(),
            |_| Ok(A::StopAi {}),
        ),
        (r"(?:(?:switch to|enter|enable|set|go to|go into) )?(?P<m>gaming|game|ai|rl|training|daily|normal) mode".into(), |c| Ok(gpu(&c["m"]))),
        (r"(?:set )?gpu(?: budget| mode)?(?: to)? (?P<m>gaming|game|ai|rl|training|daily|normal)".into(), |c| Ok(gpu(&c["m"]))),
        // Media.
        (r"(?:play ?pause|play/pause|toggle (?:playback|music|media|play))".into(), |_| Ok(media(MediaCommand::PlayPause, None))),
        (r"pause(?: (?P<p>music|spotify|firefox|chromium|mpv|vlc|video|media|song|track|playback|it))?".into(), |c| Ok(media(MediaCommand::Pause, c.name("p").map(|m| m.as_str())))),
        (r"(?:play|resume|unpause)(?: (?P<p>music|spotify|firefox|chromium|mpv|vlc|video|media|song|track|playback|it))?".into(), |c| Ok(media(MediaCommand::Play, c.name("p").map(|m| m.as_str())))),
        (r"(?:(?:skip|next)(?: (?:this )?(?:track|song|one|video))?|skip forward)".into(), |_| Ok(media(MediaCommand::Next, None))),
        (r"(?:previous|last|prev)(?: (?:track|song))?|go back (?:a|one) (?:track|song)".into(), |_| Ok(media(MediaCommand::Prev, None))),
        (r"stop (?P<p>music|spotify|playback|media|video|song)".into(), |c| Ok(media(MediaCommand::Stop, Some(&c["p"])))),
        // Caffeine.
        (r"caffeinate(?: on)?|stay awake|keep (?:screen |computer |machine )?awake|(?:don't|do not) (?:sleep|idle)|caffeine(?: mode)? on".into(), |_| Ok(A::Caffeinate { state: Switch::On })),
        (r"decaffeinate|caffeinate off|caffeine(?: mode)? off|allow (?:sleep|idle)|(?:you can )?sleep normally".into(), |_| Ok(A::Caffeinate { state: Switch::Off })),
        // Lighting.
        (
            r"(?:glow|(?:set )?(?:case )?lights?(?: to)?) (?P<p>idle|finished|failed|best|dictating|transcribing|cool|warm|hot|critical|claude|locked)".into(),
            |c| {
                let pattern = serde_json::from_value::<GlowPattern>(c["p"].into())
                    .map_err(|e| e.to_string())?;
                Ok(A::GlowCue { pattern })
            },
        ),
        // Windows.
        (
            format!(r"(?:move|put|send|throw) (?P<t>.+?) (?:to|on|onto) (?:(?P<s>left|right|center|centre|middle|main|primary|big|4k|portrait|vertical|tall|landscape|horizontal|next|other) (?:hand )?{SCREEN}|{SCREEN} (?P<c>(?:dp|hdmi a|hdmi|edp)-?\d+))"),
            |c| {
                let monitor = match (c.name("s"), c.name("c")) {
                    (Some(s), _) => selector(s.as_str()),
                    (None, Some(name)) => name.as_str().replace(' ', "-").to_uppercase(),
                    (None, None) => return Err("no monitor named".into()),
                };
                Ok(A::HyprMoveToMonitor { target: target(&c["t"]), monitor })
            },
        ),
        (
            r"(?:move|put|send|throw) (?P<t>.+?) (?:to|on|onto) workspace (?P<n>\d+)".into(),
            |c| Ok(A::HyprMoveToWorkspace { target: target(&c["t"]), workspace: workspace(&c["n"])? }),
        ),
        (r"(?:(?:go|switch|jump|change)(?: over)? to |show |open )?workspace (?P<n>\d+)".into(), |c| Ok(A::HyprFocusWorkspace { workspace: workspace(&c["n"])? })),
        (format!(r"(?:toggle )?(?:full ?screen|maximi[sz]e)(?: {THIS})?|(?:make|go) (?:{THIS} )?full ?screen"), |_| Ok(A::HyprFullscreen {})),
        (format!(r"(?:toggle )?(?:float|floating|tile)(?: {THIS})?|make (?:{THIS} )?float(?:ing)?"), |_| Ok(A::HyprToggleFloat {})),
        (format!(r"(?:snap|tile|dock)(?: {THIS})?(?: to)? (?P<d>left|right|up|down|top|bottom)(?: half| side)?"), |c| Ok(A::HyprSnap { direction: direction(&c["d"]) })),
        (
            r"(?:focus(?: on)?|switch to|jump to|bring up) (?P<t>[^ ]+(?: [^ ]+){0,2})".into(),
            |c| Ok(A::HyprFocusWindow { app: c["t"].trim_end_matches(" window").into() }),
        ),
    ];
    rules.into_iter().map(|(p, b)| (re(&p), b)).collect()
});

/// Lowercase, strip filler words and punctuation, and turn number words into
/// digits.
pub fn normalize(clause: &str) -> String {
    static FILLER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:please|the|my|for me|right now|real quick|thanks|thank you)\b")
            .expect("static pattern")
    });
    static LEAD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:(?:hey|ok|okay)(?: |$))?(?:phantom(?: |$))?(?:(?:can|could|would) you(?: |$))?(?:also(?: |$))?")
            .expect("static pattern")
    });
    let lower = clause.to_lowercase().replace('’', "'").replace('−', "-");
    let cleaned: String = lower
        .chars()
        .map(|c| if ",!?\"()".contains(c) { ' ' } else { c })
        .collect();
    let words = digits(&cleaned);
    let joined = words.join(" ");
    let joined = joined.trim_end_matches('.');
    let stripped = FILLER.replace_all(joined, " ");
    let squeezed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    LEAD.replace(&squeezed, "").into_owned()
}

fn small_number(word: &str) -> Option<u32> {
    const ONES: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    ONES.iter().position(|w| *w == word).map(|i| i as u32)
}

fn tens(word: &str) -> Option<u32> {
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    TENS.iter()
        .position(|w| *w == word)
        .map(|i| (i as u32 + 2) * 10)
}

/// "minus twenty-four" → "-24". A lone "one" stays a word ("skip this one").
fn digits(text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for raw in text.split_whitespace() {
        match raw.split_once('-') {
            Some((a, b)) if tens(a).is_some() && small_number(b).is_some() => {
                words.push(a.into());
                words.push(b.into());
            }
            _ => words.push(raw.into()),
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let bare = words[i].trim_end_matches('.');
        let next = words.get(i + 1).map(|w| w.trim_end_matches('.'));
        if let Some(t) = tens(bare) {
            match next.and_then(small_number).filter(|n| (1..10).contains(n)) {
                Some(n) => {
                    out.push((t + n).to_string());
                    i += 2;
                }
                None => {
                    out.push(t.to_string());
                    i += 1;
                }
            }
        } else if let Some(n) = small_number(bare).filter(|_| {
            bare != "one" || out.last().is_some_and(|p| p == "workspace" || p == "minus")
        }) {
            out.push(n.to_string());
            i += 1;
        } else {
            out.push(words[i].clone());
            i += 1;
        }
    }
    let mut signed: Vec<String> = Vec::new();
    for word in out {
        let numeric = word.starts_with(|c: char| c.is_ascii_digit());
        if numeric
            && signed
                .last()
                .is_some_and(|p| p == "minus" || p == "negative")
        {
            signed.pop();
            signed.push(format!("-{word}"));
        } else {
            signed.push(word);
        }
    }
    signed
}

/// Split an utterance into command clauses.
pub fn split_clauses(input: &str) -> Vec<String> {
    static SPLIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\s*(?:[;,]\s*(?:and\s+)?(?:then\s+)?|[.!?]+\s+(?:and\s+)?(?:then\s+)?|\s+and\s+then\s+|\s+and\s+|\s+then\s+)",
        )
        .expect("static pattern")
    });
    // "left and right" names one thing and must survive splitting.
    static PAIR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\bleft and right(?: channels?| speakers?)?").expect("static pattern")
    });
    let protected = PAIR.replace_all(input, "left right");
    SPLIT
        .split(&protected)
        .map(|c| c.trim().trim_matches(|ch| ".,;!?".contains(ch)).trim())
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .collect()
}

/// A notification consumes the rest of the utterance, punctuation and all.
fn notify_split(input: &str) -> (&str, Option<PhantomAction>) {
    static NOTIFY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?is)(?:^|[,;.]\s*(?:and\s+)?(?:then\s+)?|\s+and\s+(?:then\s+)?|\s+then\s+)(?:please\s+)?(?:notify(?:\s+me)?|send\s+(?:me\s+)?a\s+notification)(?:\s+(?:that|saying))?[:,]?\s+(?P<body>.+)$",
        )
        .expect("static pattern")
    });
    match NOTIFY.captures(input) {
        Some(c) => {
            let body = c["body"].trim().trim_matches('"').to_string();
            let head = &input[..c.get(0).map_or(0, |m| m.start())];
            (
                head,
                Some(PhantomAction::Notify {
                    title: "phantom".into(),
                    body,
                }),
            )
        }
        None => (input, None),
    }
}

fn negated(clause: &str) -> bool {
    clause
        .split_whitespace()
        .any(|w| matches!(w, "not" | "don't" | "dont" | "never" | "no"))
}

/// Whether any part of an utterance is phrased as a prohibition.
pub fn has_negation(input: &str) -> bool {
    negated(&normalize(input))
}

fn parse_clause(clause: &str) -> Result<PhantomAction, String> {
    for (pattern, build) in RULES.iter() {
        if let Some(captures) = pattern.captures(clause) {
            return build(&captures);
        }
    }
    Err(if negated(clause) {
        "negated commands are never executed".into()
    } else {
        "no matching command".into()
    })
}

/// Parse a whole utterance into validated actions, or nothing at all.
pub fn parse(input: &str) -> Result<Vec<PhantomAction>, ParseError> {
    let fail = |clause: &str, reason: String| ParseError {
        clause: clause.to_string(),
        reason,
    };
    if input.len() > 1000 {
        return Err(fail(
            "(input)",
            "utterance is too long to be a command".into(),
        ));
    }
    let (head, notification) = notify_split(input.trim());
    let mut actions = Vec::new();
    // The last app named, so "move firefox left, then fullscreen it" applies to
    // firefox rather than whatever happens to be focused.
    let mut referent: Option<String> = None;
    for clause in split_clauses(head) {
        let normal = normalize(&clause);
        if normal.is_empty() {
            continue;
        }
        let action = parse_clause(&normal).map_err(|r| fail(&clause, r))?;
        action
            .validate()
            .map_err(|e| fail(&clause, e.to_string()))?;
        match &action {
            PhantomAction::HyprMoveToMonitor { target, .. }
            | PhantomAction::HyprMoveToWorkspace { target, .. }
                if target != "active" =>
            {
                referent = Some(target.clone());
            }
            PhantomAction::HyprFocusWindow { .. } => referent = None,
            PhantomAction::HyprFullscreen {}
            | PhantomAction::HyprToggleFloat {}
            | PhantomAction::HyprSnap { .. }
                if normal.split(' ').any(|w| w == "it" || w == "that") =>
            {
                if let Some(app) = referent.take() {
                    actions.push(PhantomAction::HyprFocusWindow { app });
                }
            }
            _ => {}
        }
        actions.push(action);
    }
    if let Some(n) = notification {
        n.validate().map_err(|e| fail("notify", e.to_string()))?;
        actions.push(n);
    }
    if actions.is_empty() {
        return Err(fail(input, "no command found".into()));
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use PhantomAction as A;

    fn one(input: &str) -> A {
        let mut actions = parse(input).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(actions.len(), 1, "{input}: {actions:?}");
        actions.remove(0)
    }

    fn check(cases: &[(&str, A)]) {
        for (input, want) in cases {
            assert_eq!(&one(input), want, "{input}");
        }
    }

    fn step(delta_db: f64) -> A {
        A::MonitorVolumeDelta { delta_db }
    }

    #[test]
    fn smoke_dim_kill_pause() {
        assert_eq!(
            parse("dim the mackies, kill ollama, and pause the music").unwrap(),
            [
                dim(Switch::On),
                A::StopAi {},
                media(MediaCommand::Pause, None)
            ]
        );
    }

    #[test]
    fn smoke_portrait_and_mono() {
        assert_eq!(
            parse("put firefox on the portrait monitor and check mono").unwrap(),
            [
                A::HyprMoveToMonitor {
                    target: "firefox".into(),
                    monitor: "portrait".into()
                },
                matrix(MatrixMode::Mono)
            ]
        );
    }

    #[test]
    fn every_connector_splits() {
        for input in [
            "mute, then skip",
            "mute, and skip",
            "mute and skip",
            "mute; skip",
            "mute then skip",
            "mute and then skip",
            "Mute. Skip.",
        ] {
            assert_eq!(
                parse(input).unwrap(),
                [mute(Switch::On), media(MediaCommand::Next, None)],
                "{input}"
            );
        }
    }

    #[test]
    fn audio_synonyms() {
        check(&[
            ("unmute speakers", mute(Switch::Off)),
            ("Unmute the Mackies.", mute(Switch::Off)),
            ("silence the monitors", mute(Switch::On)),
            ("turn off the speakers", mute(Switch::On)),
            ("undim the mackies", dim(Switch::Off)),
            ("turn volume up", step(3.0)),
            ("turn the volume down a bit", step(-1.5)),
            ("turn it up by 2 db", step(2.0)),
            ("turn up the speakers", step(3.0)),
            ("louder", step(3.0)),
            ("a lot quieter", step(-6.0)),
            ("solo left", matrix(MatrixMode::SoloL)),
            ("solo the right channel", matrix(MatrixMode::SoloR)),
            ("mono check", matrix(MatrixMode::Mono)),
            ("back to stereo", matrix(MatrixMode::Stereo)),
            ("swap left and right", matrix(MatrixMode::Swap)),
            ("bypass the room EQ", A::MonitorEq { enabled: false }),
        ]);
    }

    #[test]
    fn greetings_and_politeness_are_ignored() {
        for input in [
            "Hey phantom, can you mute the speakers, please?",
            "Phantom. Mute.",
            "Okay, mute. Thank you.",
        ] {
            assert_eq!(parse(input).unwrap(), [mute(Switch::On)], "{input}");
        }
        assert!(parse("hey phantom").is_err());
    }

    #[test]
    fn numeric_extraction() {
        check(&[
            ("set volume to -24", A::MonitorVolumeDb { db: -24.0 }),
            (
                "set the volume to minus twenty-four dB",
                A::MonitorVolumeDb { db: -24.0 },
            ),
            ("volume to negative 18.5", A::MonitorVolumeDb { db: -18.5 }),
            ("Set volume to −30.", A::MonitorVolumeDb { db: -30.0 }),
            ("workspace 3", A::HyprFocusWorkspace { workspace: 3 }),
            (
                "go to workspace one",
                A::HyprFocusWorkspace { workspace: 1 },
            ),
            (
                "move this window to workspace twelve",
                A::HyprMoveToWorkspace {
                    target: "active".into(),
                    workspace: 12,
                },
            ),
        ]);
    }

    #[test]
    fn unsafe_numbers_are_refused() {
        for input in [
            "set volume to 24",
            "set volume to -200",
            "workspace 0",
            "turn it up by 90",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
    }

    #[test]
    fn ai_and_gpu_synonyms() {
        check(&[
            ("kill ollama", A::StopAi {}),
            ("free vram", A::StopAi {}),
            ("free up the VRAM", A::StopAi {}),
            ("gaming mode", gpu("game")),
            ("switch to AI mode", gpu("ai")),
            ("gpu daily", gpu("daily")),
        ]);
    }

    #[test]
    fn window_synonyms() {
        let to = |t: &str, m: &str| A::HyprMoveToMonitor {
            target: t.into(),
            monitor: m.into(),
        };
        check(&[
            ("move firefox to the left screen", to("firefox", "left")),
            ("send it to the other monitor", to("active", "next")),
            ("move foot to monitor DP-3", to("foot", "DP-3")),
            (
                "snap window left",
                A::HyprSnap {
                    direction: SnapDirection::Left,
                },
            ),
            ("full screen", A::HyprFullscreen {}),
            ("toggle floating", A::HyprToggleFloat {}),
            (
                "focus on firefox",
                A::HyprFocusWindow {
                    app: "firefox".into(),
                },
            ),
        ]);
    }

    #[test]
    fn media_synonyms() {
        check(&[
            ("pause spotify", media(MediaCommand::Pause, Some("spotify"))),
            ("skip track", media(MediaCommand::Next, None)),
            ("skip this one", media(MediaCommand::Next, None)),
            ("previous song", media(MediaCommand::Prev, None)),
            ("resume the music", media(MediaCommand::Play, None)),
            ("play pause", media(MediaCommand::PlayPause, None)),
        ]);
    }

    #[test]
    fn pronoun_keeps_its_referent() {
        assert_eq!(
            parse("move firefox to the left screen and fullscreen it").unwrap(),
            [
                A::HyprMoveToMonitor {
                    target: "firefox".into(),
                    monitor: "left".into()
                },
                A::HyprFocusWindow {
                    app: "firefox".into()
                },
                A::HyprFullscreen {},
            ]
        );
    }

    #[test]
    fn one_bad_clause_rejects_everything() {
        let err = parse("mute and order a pizza").unwrap_err();
        assert_eq!(err.clause, "order a pizza");
    }

    #[test]
    fn negations_and_prose_do_nothing() {
        for input in [
            "don't mute the speakers",
            "do not kill ollama",
            "never pause the music",
            "I was going to mute the speakers yesterday",
            "run rm -rf /",
            "$(reboot)",
            "",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
    }

    #[test]
    fn notification_keeps_its_body_intact() {
        assert_eq!(
            parse("mute, then notify me that lunch, and then coffee").unwrap(),
            [
                mute(Switch::On),
                A::Notify {
                    title: "phantom".into(),
                    body: "lunch, and then coffee".into()
                }
            ]
        );
    }

    #[test]
    fn parsing_is_fast_once_compiled() {
        let input = "dim the mackies, kill ollama, and pause the music";
        parse(input).unwrap();
        let start = std::time::Instant::now();
        for _ in 0..50 {
            parse(input).unwrap();
        }
        // Generous bound: debug builds are far slower than release.
        assert!(start.elapsed().as_millis() / 50 < 20);
    }
}
