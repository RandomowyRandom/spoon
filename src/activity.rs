//! How active each repository is, and so which ones Spoon keeps fetched.
//!
//! A repository has two numbers from 0 to 1: how much the user does in it, and how
//! much other people do to it. Three parts of the first and one of the second make
//! its score. The more active half of the known repositories is fetched in the
//! background, the higher the score the oftener, and again when Spoon's window comes
//! back to the front.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A count of the user's acts halves in this time, so last week matters less than today.
const HALF_LIFE: f32 = 3.0 * 86_400.0;
/// The weighed sum of the user's acts at which their number is one half.
const MINE_HALF: f32 = 10.0;
/// The same for what other people did.
const OTHERS_HALF: f32 = 30.0;
/// The pause between background fetches of the most active repository, and of the least.
const PAUSE: (f32, f32) = (120.0, 1_800.0);
/// Coming back to the window fetches a repository again once its last fetch is this old.
const STALE: i64 = 60;

/// The time now, in seconds since 1970.
pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Something the user did in a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Event {
    /// Switched to its tab.
    Visit,
    /// Came back to Spoon with its tab in front.
    Focus,
    Fetch,
    Pull,
    Push,
    Commit,
    Checkout,
    /// Anything else done to it: staging, a merge, a new branch.
    Other,
}

impl Event {
    /// How much one such act says about the repository being in use.
    fn weight(self) -> f32 {
        match self {
            Event::Pull | Event::Push | Event::Commit => 3.0,
            Event::Fetch | Event::Checkout => 2.0,
            Event::Visit => 1.0,
            Event::Other => 0.5,
            Event::Focus => 0.25,
        }
    }

    /// The act behind a finished operation, by the operation's title.
    pub fn of(title: &str) -> Self {
        match title {
            "Fetch" => Event::Fetch,
            "Pull" => Event::Pull,
            "Push" => Event::Push,
            "Commit" => Event::Commit,
            "Checkout" => Event::Checkout,
            _ => Event::Other,
        }
    }
}

/// What other people did to a repository in the last two weeks, as its remote
/// branches show it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Others {
    pub commits: u32,
    /// Merged pull requests among those commits.
    pub pulls: u32,
    pub authors: u32,
}

impl Others {
    /// Counts them in a log of `author's address, unit separator, subject` lines.
    /// `me` is the user's own address: their commits are not other people's.
    pub fn from_log(log: &str, me: &str) -> Self {
        let pull = |subject: &str| {
            // GitHub's merge commit, or a squashed one: `Fix the lid (#42)`.
            let squashed = subject.rsplit_once("(#").and_then(|(_, tail)| tail.strip_suffix(')'));
            subject.starts_with("Merge pull request #") || squashed.is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        };
        let theirs: Vec<(&str, &str)> = log.lines().filter_map(|line| line.split_once('\u{1f}')).filter(|(author, _)| !author.eq_ignore_ascii_case(me)).collect();
        let authors: std::collections::BTreeSet<String> = theirs.iter().map(|(author, _)| author.to_lowercase()).collect();
        Self { commits: theirs.len() as u32, pulls: theirs.iter().filter(|(_, subject)| pull(subject)).count() as u32, authors: authors.len() as u32 }
    }

    /// From 0 (nobody else) towards 1: a pull request counts as three commits, a person as two.
    pub fn score(self) -> f32 {
        let sum = (self.commits + 3 * self.pulls + 2 * self.authors) as f32;
        sum / (sum + OTHERS_HALF)
    }
}

/// What is kept about one repository.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    /// How often the user did each thing, an act counting for less as it ages. The
    /// counts are as they stood at `at`.
    pub acts: BTreeMap<Event, f32>,
    pub at: i64,
    pub others: Others,
    /// When it was last fetched, by the user or in the background.
    pub fetched: i64,
}

impl Stats {
    /// What a count of `at` is still worth at `now`.
    fn aged(&self, now: i64) -> f32 {
        0.5f32.powf((now - self.at).max(0) as f32 / HALF_LIFE)
    }

    pub fn record(&mut self, event: Event, now: i64) {
        let aged = self.aged(now);
        self.acts.values_mut().for_each(|count| *count *= aged);
        self.acts.retain(|_, count| *count >= 0.01);
        *self.acts.entry(event).or_default() += 1.0;
        self.at = now;
    }

    /// How much the user does here, from 0 towards 1.
    pub fn mine(&self, now: i64) -> f32 {
        let sum = self.acts.iter().map(|(event, count)| event.weight() * count).sum::<f32>() * self.aged(now);
        sum / (sum + MINE_HALF)
    }

    /// The repository's activity: three parts the user's, one part other people's.
    pub fn score(&self, now: i64) -> f32 {
        (3.0 * self.mine(now) + self.others.score()) / 4.0
    }
}

/// The pause in seconds between two background fetches of a repository with `score`:
/// from half an hour at 0 to two minutes at 1, shrinking by the same share for every
/// step up (a quarter less for each tenth).
pub fn pause(score: f32) -> i64 {
    (PAUSE.1 * (PAUSE.0 / PAUSE.1).powf(score.clamp(0.0, 1.0))) as i64
}

/// Whether a repository last fetched at `last` is to be fetched now: its pause is
/// over, or the window just came back (`refocus`) and that fetch is over a minute old.
pub fn due(score: f32, last: i64, now: i64, refocus: bool) -> bool {
    now - last >= if refocus { STALE } else { pause(score) }
}

/// The stats of every repository, kept in `activity.json` beside the preferences.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Activity {
    pub repos: BTreeMap<String, Stats>,
}

impl Activity {
    fn file() -> Option<PathBuf> {
        crate::prefs::config_dir().map(|dir| dir.join("activity.json"))
    }

    pub fn load() -> Self {
        Self::file().and_then(|path| std::fs::read_to_string(path).ok()).and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::file().ok_or("no config directory: APPDATA / HOME is not set")?;
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| format!("cannot save activity to {}: {e}", path.display()))
    }

    pub fn of(&self, repo: &Path) -> Option<&Stats> {
        self.repos.get(&repo.display().to_string())
    }

    pub fn of_mut(&mut self, repo: &Path) -> &mut Stats {
        self.repos.entry(repo.display().to_string()).or_default()
    }

    /// `known` with each one's score, most active first.
    pub fn ranked(&self, known: &[PathBuf], now: i64) -> Vec<(PathBuf, f32)> {
        let mut ranked: Vec<(PathBuf, f32)> = known.iter().map(|repo| (repo.clone(), self.of(repo).map_or(0.0, |stats| stats.score(now)))).collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        ranked.dedup_by(|a, b| a.0 == b.0);
        ranked
    }

    /// The repositories kept fetched: the more active half of `known`, rounded up. One
    /// that nobody touches is not kept, whatever its place.
    pub fn kept(&self, known: &[PathBuf], now: i64) -> Vec<(PathBuf, f32)> {
        let ranked = self.ranked(known, now);
        let half = ranked.len().div_ceil(2);
        ranked.into_iter().take(half).filter(|(_, score)| *score > 0.0).collect()
    }
}
