//! What the AI has used: each project's building time and tokens (saved by its runs in
//! `usage.json`, so they add up across restarts), and the session's total since the app opened.
//! A local model isn't billed per token, so the app counts tokens and time, never money.

use std::path::Path;
use std::time::{Duration, Instant};

use craft_anything_engine::workspace::ProjectUsage;

use crate::i18n::{tr, trf};

/// A project's usage as the app shows it: what its runs saved, plus the time since the run going
/// now last saved (it saves at each agent turn and when it ends).
#[derive(Debug, Clone, Default)]
pub struct ProjectClock {
    pub saved: ProjectUsage,
    /// A run is working: since when its time isn't in `saved` yet.
    pub since: Option<Instant>,
    /// usage.json is there but couldn't be read: `saved` is empty and what was used isn't known.
    pub unreadable: bool,
}

impl ProjectClock {
    pub fn load(root: &Path) -> ProjectClock {
        let mut clock = ProjectClock::default();
        clock.read(root);
        clock
    }

    fn read(&mut self, root: &Path) {
        let read = ProjectUsage::read(root);
        self.unreadable = read.is_unreadable();
        self.saved = read.known().unwrap_or_default();
    }

    /// The run saved its usage (an agent turn ended, or the run did): read it again.
    pub fn saved_again(&mut self, root: &Path, still_working: bool) {
        self.read(root);
        self.since = still_working.then(Instant::now);
    }

    pub fn working(&self) -> bool {
        self.since.is_some()
    }

    /// Building time so far, the run going now included.
    pub fn elapsed(&self) -> Duration {
        Duration::from_millis(self.saved.work_ms) + self.since.map_or(Duration::ZERO, |s| s.elapsed())
    }

    /// Whether there's anything to show: time, use, or a record that couldn't be read.
    pub fn shown(&self) -> bool {
        self.unreadable || self.working() || !self.elapsed().is_zero()
    }

    /// "12m 05s", or "Unknown" when the record couldn't be read.
    pub fn time_words(&self) -> String {
        if self.unreadable { tr("Unknown") } else { duration_words(self.elapsed()) }
    }

    /// The token count, if there's one to show. An unreadable record is an unknown count, never 0.
    pub fn tokens(&self) -> Option<String> {
        if self.unreadable {
            return Some(tr("Unknown"));
        }
        (self.saved.tokens() > 0 || self.saved.tokens_incomplete).then(|| token_total(&self.saved, false))
    }

    /// The tooltip for these rows (`counts` as in [`explain`]).
    pub fn explain(&self, counts: &str) -> String {
        if self.unreadable {
            return tr("This project's usage record couldn't be read, so what its builds spent isn't known.");
        }
        explain(&self.saved, counts)
    }
}

/// "830", "12k", "1.2M".
pub fn tokens_short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{}k", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

/// "830 tokens", "12k tokens", "1.2M tokens".
pub fn tokens_words(n: u64) -> String {
    trf("{n} tokens", &[("n", &tokens_short(n))])
}

/// Use a lower bound for a partial count, and say when the count is entirely unknown.
fn reported_tokens(n: u64, incomplete: bool, units: bool) -> String {
    if n == 0 && incomplete {
        return tr("Unknown");
    }
    // A partial count is a lower bound: truncate before the millions formatter rounds.
    let count = match (incomplete, n) {
        (true, 1_000_000..) => format!("{}.{}M+", n / 1_000_000, n / 100_000 % 10),
        (true, _) => format!("{}+", tokens_short(n)),
        (false, _) => tokens_short(n),
    };
    if units { trf("{n} tokens", &[("n", &count)]) } else { count }
}

pub fn token_total(u: &ProjectUsage, units: bool) -> String {
    reported_tokens(u.tokens(), u.tokens_incomplete, units)
}

/// What one run's turns used, for the line beside Try again.
#[derive(Debug, Clone, Default)]
pub struct RunTally {
    used: ProjectUsage,
    turns: u32,
}

impl RunTally {
    pub fn add_turn(&mut self, input: u64, output: u64, tokens_unknown: bool) {
        self.turns += 1;
        self.used.tokens_incomplete |= tokens_unknown;
        self.used.add_turn(input, output);
    }

    /// "This run used 12k tokens.", or nothing before its first turn ends.
    pub fn words(&self) -> Option<String> {
        if self.turns == 0 {
            return None;
        }
        if self.used.tokens() == 0 && self.used.tokens_incomplete {
            return Some(tr("This run's builder didn't report how many tokens it used."));
        }
        let tokens = token_total(&self.used, true);
        Some(trf("This run used {tokens}.", &[("tokens", &tokens)]))
    }
}

/// "45s", "12m 05s", "1h 04m".
pub fn duration_words(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// The tooltip for usage: what each number is, and what it counts (`counts`, e.g. "Every build
/// of this project." or "Since Craft Anything opened.").
pub fn explain(u: &ProjectUsage, counts: &str) -> String {
    let input = reported_tokens(u.input_tokens, u.tokens_incomplete, true);
    let output = reported_tokens(u.output_tokens, u.tokens_incomplete, true);
    let mut lines = vec![trf("{in} in, {out} out.", &[("in", &input), ("out", &output)])];
    lines.push(tr(counts));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_projects_clock_adds_the_running_time_to_what_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = ProjectClock::load(dir.path());
        assert!(!c.working() && c.elapsed().is_zero());
        ProjectUsage::update(dir.path(), |u| u.work_ms = 725_000).unwrap();
        c.saved_again(dir.path(), true);
        assert!(c.working() && c.elapsed() >= Duration::from_secs(725));
        c.saved_again(dir.path(), false);
        assert_eq!(c.elapsed(), Duration::from_secs(725));
    }

    /// An unreadable usage.json shows as unknown, never as 0 tokens.
    #[test]
    fn an_unreadable_usage_record_is_unknown_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        let c = ProjectClock::load(dir.path());
        assert!(!c.unreadable && !c.shown() && c.tokens().is_none(), "no file: nothing to show");

        std::fs::write(dir.path().join(craft_anything_engine::workspace::USAGE_FILE), b"{ not json").unwrap();
        let mut c = ProjectClock::load(dir.path());
        assert!(c.unreadable && c.shown());
        assert_eq!(c.tokens().as_deref(), Some("Unknown"));
        assert_eq!(c.time_words(), "Unknown");
        assert!(c.explain("x").contains("couldn't be read"));
        for shown in [c.tokens().unwrap(), c.time_words(), c.explain("x")] {
            assert!(!shown.contains('0'), "no amount stands in for it: {shown}");
        }

        // Fixed: read again, it's known.
        ProjectUsage::update(dir.path(), |_| {}).unwrap_err();
        std::fs::write(dir.path().join(craft_anything_engine::workspace::USAGE_FILE), br#"{"version":1,"input_tokens":12,"output_tokens":3}"#).unwrap();
        c.saved_again(dir.path(), false);
        assert!(!c.unreadable);
        assert_eq!(c.tokens().as_deref(), Some("15"));
    }

    #[test]
    fn an_unreported_turn_is_visible_and_reported_counts_are_lower_bounds() {
        let dir = tempfile::tempdir().unwrap();
        ProjectUsage::update(dir.path(), |u| u.tokens_incomplete = true).unwrap();
        let mut usage = ProjectUsage::read(dir.path()).known().unwrap();
        assert!(usage.used_anything());
        assert_eq!(token_total(&usage, true), "Unknown");
        assert!(explain(&usage, "x").starts_with("Unknown in, Unknown out."));
        usage.add_turn(17, 0);
        assert_eq!(token_total(&usage, true), "17+ tokens");
        assert_eq!(token_total(&usage, false), "17+");
        assert_eq!(reported_tokens(999, true, false), "999+");
        assert_eq!(reported_tokens(12_999, true, false), "12k+");
        assert_eq!(reported_tokens(1_000_000, true, false), "1.0M+");
        assert_eq!(reported_tokens(1_980_000, true, false), "1.9M+");
        assert!(explain(&usage, "x").starts_with("17+ tokens in, Unknown out."));
    }

    #[test]
    fn a_run_says_what_it_used_once_its_first_turn_ends() {
        assert!(RunTally::default().words().is_none(), "no turn ended: nothing to say");

        let mut tally = RunTally::default();
        tally.add_turn(9_000, 3_000, false);
        tally.add_turn(9_000, 3_000, false);
        let words = tally.words().unwrap();
        assert!(words.contains("24k tokens"), "{words}");
        assert!(!words.contains('$'), "a local model is never shown as money: {words}");

        let mut partial = RunTally::default();
        partial.add_turn(9_000, 3_000, false);
        partial.add_turn(0, 0, true);
        assert!(partial.words().unwrap().contains("12k+ tokens"), "an unreported turn makes the count a lower bound");

        let mut unknown = RunTally::default();
        unknown.add_turn(0, 0, true);
        let words = unknown.words().unwrap();
        assert!(words.contains("didn't report") && !words.contains('0'), "{words}");
    }

    #[test]
    fn plain_words_for_numbers() {
        assert_eq!(tokens_words(830), "830 tokens");
        assert_eq!(tokens_short(1_180_000), "1.2M");
        assert_eq!(duration_words(Duration::from_secs(45)), "45s");
        assert_eq!(duration_words(Duration::from_secs(725)), "12m 05s");
        assert_eq!(duration_words(Duration::from_secs(3840)), "1h 04m");
    }
}
