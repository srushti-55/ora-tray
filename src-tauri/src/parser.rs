//! Quick-capture parser: one line of free text in, `{ text, person, due_at }` out.
//!
//! ```text
//! "I'll send the deck to Yash by Friday 5pm"
//!   -> text: "Send the deck", person: Some("Yash"), due_at: <upcoming Friday 17:00 local>
//! ```
//!
//! Design:
//! * [`parse_capture`] is a **pure function** of `(input, now)`. "Now" carries the user's
//!   timezone, so tests pin both the clock and the UTC offset and are fully reproducible.
//! * Matching works on spans of the original string. A phrase is recognised and *claimed*;
//!   the task text is whatever is left over. So a word is never used twice
//!   ("to Friday" is a date, not a person named Friday).
//! * The rules lean toward *not* guessing. Ambiguous words ("sat", "sun", "wed", "may")
//!   only count as dates in an unambiguous context. Names need a capital letter.
//!
//! Defaults (all local time):
//! * a date with no time ("Friday", "tomorrow", "Dec 12") -> 17:00 (end of the working day)
//! * `EOD` -> 17:00 today, or 23:59 if it is already past 17:00
//! * `EOW` -> Friday 17:00
//! * `tonight` -> 20:00; `next week` -> Monday 09:00
//! * a time with no date ("5pm") -> the next time that clock time occurs
//! * a bare weekday that is today -> today if that time is still ahead, else next week

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Weekday};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};

use crate::db::{Db, NewPromise, Promise};

/// Maximum accepted length of a quick-capture line, in characters.
pub const MAX_INPUT_CHARS: usize = 500;
pub const SOURCE_QUICK_CAPTURE: &str = "quick-capture";

const DEFAULT_TIME: (u32, u32) = (17, 0);
const EOD_TIME: (u32, u32) = (17, 0);
const LATE_EOD_TIME: (u32, u32) = (23, 59);
const TONIGHT_TIME: (u32, u32) = (20, 0);
const WEEK_START_TIME: (u32, u32) = (9, 0);

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Result of parsing one quick-capture line. `due_at` is Unix seconds (UTC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParsedCapture {
    pub text: String,
    pub person: Option<String>,
    pub due_at: Option<i64>,
}

/// Parse a quick-capture line relative to `now` (which also fixes the timezone).
pub fn parse_capture<Tz: TimeZone>(input: &str, now: &DateTime<Tz>) -> ParsedCapture {
    let mut scan = Scanner::new(input);

    let when = scan.take_when();
    let person = scan.take_person();
    let due_at = when.and_then(|w| w.resolve(now)).map(|dt| dt.timestamp());

    ParsedCapture {
        text: clean_text(&scan.remaining_text()),
        person,
        due_at,
    }
}

/// Snooze choices offered by the tray panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnoozeOption {
    /// One hour from now.
    Hour,
    /// Tomorrow at 09:00.
    Tomorrow,
    /// Next Monday at 09:00.
    NextWeek,
}

/// When a promise snoozed at `now` with `option` becomes due again.
pub fn snooze_target<Tz: TimeZone>(option: SnoozeOption, now: &DateTime<Tz>) -> DateTime<Tz> {
    let today = now.date_naive();
    let nine = hm(WEEK_START_TIME);
    match option {
        SnoozeOption::Hour => now.clone() + Duration::hours(1),
        SnoozeOption::Tomorrow => local_at(&now.timezone(), today + Duration::days(1), nine),
        SnoozeOption::NextWeek => {
            local_at(&now.timezone(), today + Duration::days(days_until(today.weekday(), Weekday::Mon, true)), nine)
        }
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// What the Quick Capture bar runs: Hinglish time words ("kal tak", "parso", "shaam ko")
/// are normalised to English first, the same way the import extractor does, then parsed.
/// Pure, like `parse_capture`.
pub fn parse_quick_capture<Tz: TimeZone>(input: &str, now: &DateTime<Tz>) -> ParsedCapture {
    parse_capture(&crate::extractor::hinglish_to_english(input), now)
}

/// Live preview while typing. Cheap (a few µs), so it runs on every keystroke.
#[tauri::command]
pub fn preview_quick_capture(input: String) -> ParsedCapture {
    parse_quick_capture(truncate_chars(&input, MAX_INPUT_CHARS), &Local::now())
}

/// Parse and store a promise. Errors are user-facing strings.
#[tauri::command]
pub fn save_quick_capture(app: AppHandle, db: State<'_, Db>, input: String) -> Result<Promise, String> {
    if input.chars().count() > MAX_INPUT_CHARS {
        return Err(format!("Keep it under {MAX_INPUT_CHARS} characters."));
    }
    let parsed = parse_quick_capture(&input, &Local::now());
    if parsed.text.is_empty() {
        return Err("Type what you promised, e.g. \"Send deck to Yash Friday 5pm\".".into());
    }
    let promise = db
        .create_promise(NewPromise {
            text: parsed.text,
            person: parsed.person,
            due_at: parsed.due_at,
            source: SOURCE_QUICK_CAPTURE.into(),
        })
        .map_err(|e| e.to_string())?;
    crate::tray::promises_changed(&app);
    Ok(promise)
}

// ---------------------------------------------------------------------------
// Patterns
// ---------------------------------------------------------------------------

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).expect("valid regex"));
    };
}

const MONTHS: &str = r"jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|june?|july?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?";

re!(RE_RELATIVE, r"(?i)\bin\s+(an?|\d{1,4})\s*(minutes?|mins?|m|hours?|hrs?|h|days?|d|weeks?|wks?|w)\b");
re!(RE_HALF_HOUR, r"(?i)\bin\s+half\s+an?\s+hour\b");
re!(RE_EOD, r"(?i)\b(?:eod|cob|end\s+of\s+(?:the\s+)?day|close\s+of\s+business)\b");
re!(RE_EOW, r"(?i)\b(?:eow|end\s+of\s+(?:the\s+)?week)\b");
re!(RE_NEXT_WEEK, r"(?i)\bnext\s+week\b");
re!(RE_DAY_WORD, r"(?i)\b(day\s+after\s+tomorrow|today|tonight|tomorrow|tomorow|tmrw|tmr)\b");
re!(
    RE_WEEKDAY,
    r"(?i)\b(?:(next|this|coming)\s+)?(monday|tuesday|wednesday|thursday|friday|saturday|sunday|mon|tues?|wed|thu(?:rs?)?|fri|sat|sun)\b\.?"
);
re!(RE_MONTH_DAY, &format!(r"(?i)\b({MONTHS})\.?\s+(\d{{1,2}})(?:st|nd|rd|th)?\b"));
re!(RE_DAY_MONTH, &format!(r"(?i)\b(?:the\s+)?(\d{{1,2}})(?:st|nd|rd|th)?\s+(?:of\s+)?({MONTHS})\b\.?"));
re!(RE_TIME_AMPM, r"(?i)(?:\bat\s+|@\s*)?\b(\d{1,2})(?:[:.](\d{2}))?\s*([ap])\.?m\b\.?");
re!(RE_TIME_24H, r"(?i)(?:\bat\s+|@\s*)?\b([01]?\d|2[0-3]):([0-5]\d)\b");
re!(RE_TIME_AT_BARE, r"(?i)\b(?:at|@)\s*(\d{1,2})\b");
re!(RE_TIME_WORD, r"(?i)\b(?:in\s+the\s+|this\s+)?(noon|midday|midnight|morning|afternoon|evening)\b");
// Case-sensitive on purpose: a name must start with a capital letter.
re!(
    RE_PERSON,
    r"\b(?:[Tt]o|[Ff]or|[Ww]ith)\s+([\p{Lu}][\p{L}'’-]*(?:\s+[\p{Lu}][\p{L}'’-]*)?)"
);
re!(RE_MENTION, r"(?:^|\s)@([\p{L}][\p{L}\p{N}_.-]*)");
re!(RE_LEADING_FILLER, r"(?i)^(?:i\s*['’]ll|i\s+will|i\s+promise(?:d)?\s+to|promise(?:d)?\s+to|remind\s+me\s+to|need\s+to|todo:?|to-do:?)\s+");

/// Words that may precede a date/time phrase and belong to it ("due by Friday").
const CONNECTORS: &[&str] = &["by", "on", "at", "before", "due", "until", "till", "around", "@"];

/// Weekday abbreviations that are also common English words: only dates with context.
const AMBIGUOUS_WEEKDAYS: &[&str] = &["sat", "sun", "wed"];

/// Capitalised words that are never a person's name.
pub(crate) const NOT_NAMES: &[&str] = &[
    "i", "me", "you", "him", "her", "them", "us", "we", "the", "a", "an", "my", "our", "eod", "eow",
    "cob", "today", "tonight", "tomorrow", "noon", "midnight", "monday", "tuesday", "wednesday",
    "thursday", "friday", "saturday", "sunday", "mon", "tue", "tues", "wed", "thu", "thur", "thurs",
    "fri", "sat", "sun", "january", "february", "march", "april", "may", "june", "july", "august",
    "september", "october", "november", "december", "jan", "feb", "mar", "apr", "jun", "jul", "aug",
    "sep", "sept", "oct", "nov", "dec", "next", "this",
];

// ---------------------------------------------------------------------------
// Scanner: finds phrases and claims their spans
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateSpec {
    Today,
    Tonight,
    Tomorrow,
    DayAfterTomorrow,
    Weekday { day: Weekday, strictly_after_today: bool },
    NextWeek,
    Eod,
    Eow,
    Calendar { month: u32, day: u32 },
    InDays(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Date(DateSpec),
    Time(NaiveTime),
    /// An exact offset from now ("in 2 hours"): wins over any date/time.
    Offset(Duration),
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    start: usize,
    end: usize,
    kind: Kind,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct When {
    date: Option<DateSpec>,
    time: Option<NaiveTime>,
    offset: Option<Duration>,
}

struct Scanner<'a> {
    input: &'a str,
    claimed: Vec<(usize, usize)>,
}

impl<'a> Scanner<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, claimed: Vec::new() }
    }

    fn overlaps(&self, start: usize, end: usize) -> bool {
        self.claimed.iter().any(|&(s, e)| start < e && s < end)
    }

    fn claim(&mut self, start: usize, end: usize) {
        let start = self.absorb_connectors(start);
        self.claimed.push((start, end));
    }

    /// Extend `start` backwards over connector words like "due by" / "on" / "at".
    fn absorb_connectors(&self, mut start: usize) -> usize {
        for _ in 0..2 {
            let before = self.input[..start].trim_end();
            let word_start = after_last_whitespace(before);
            let word = &before[word_start..];
            if !word.is_empty()
                && CONNECTORS.iter().any(|c| c.eq_ignore_ascii_case(word))
                && !self.overlaps(word_start, before.len())
            {
                start = word_start;
            } else {
                break;
            }
        }
        start
    }

    /// The word before byte offset `start`, lowercased.
    fn word_before(&self, start: usize) -> String {
        let before = self.input[..start].trim_end();
        let word_start = after_last_whitespace(before);
        before[word_start..].to_lowercase()
    }

    fn candidates(&self) -> Vec<Candidate> {
        let s = self.input;
        let mut out = Vec::new();
        let mut push = |start, end, kind| out.push(Candidate { start, end, kind });

        for c in RE_HALF_HOUR.find_iter(s) {
            push(c.start(), c.end(), Kind::Offset(Duration::minutes(30)));
        }
        for c in RE_RELATIVE.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            let n_raw = c[1].to_ascii_lowercase();
            let n: i64 = if n_raw == "a" || n_raw == "an" { 1 } else { n_raw.parse().unwrap_or(0) };
            if n == 0 {
                continue;
            }
            let unit = c[2].to_ascii_lowercase();
            let kind = match unit.chars().next() {
                Some('m') => Kind::Offset(Duration::minutes(n)),
                Some('h') => Kind::Offset(Duration::hours(n)),
                Some('d') => Kind::Date(DateSpec::InDays(n)),
                Some('w') => Kind::Date(DateSpec::InDays(n * 7)),
                _ => continue,
            };
            push(m.start(), m.end(), kind);
        }
        for m in RE_EOD.find_iter(s) {
            push(m.start(), m.end(), Kind::Date(DateSpec::Eod));
        }
        for m in RE_EOW.find_iter(s) {
            push(m.start(), m.end(), Kind::Date(DateSpec::Eow));
        }
        for m in RE_NEXT_WEEK.find_iter(s) {
            push(m.start(), m.end(), Kind::Date(DateSpec::NextWeek));
        }
        for c in RE_DAY_WORD.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            let word = c[1].to_ascii_lowercase();
            let spec = match word.as_str() {
                "today" => DateSpec::Today,
                w if w.starts_with("day") => DateSpec::DayAfterTomorrow,
                "tonight" => DateSpec::Tonight,
                _ => DateSpec::Tomorrow,
            };
            push(m.start(), m.end(), Kind::Date(spec));
        }
        for c in RE_WEEKDAY.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            let modifier = c.get(1).map(|g| g.as_str().to_ascii_lowercase());
            let name = c[2].to_ascii_lowercase();
            if AMBIGUOUS_WEEKDAYS.contains(&name.as_str())
                && modifier.is_none()
                && !CONNECTORS.contains(&self.word_before(m.start()).as_str())
            {
                continue; // "sat with Yash" is not Saturday
            }
            let Some(day) = parse_weekday(&name) else { continue };
            let strictly_after_today = modifier.as_deref() == Some("next");
            push(m.start(), m.end(), Kind::Date(DateSpec::Weekday { day, strictly_after_today }));
        }
        for c in RE_MONTH_DAY.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            if let (Some(month), Ok(day)) = (parse_month(&c[1]), c[2].parse::<u32>()) {
                // "may 3" in "I may 3x the budget"-like text is rare; require a valid day.
                if valid_month_day(month, day) {
                    push(m.start(), m.end(), Kind::Date(DateSpec::Calendar { month, day }));
                }
            }
        }
        for c in RE_DAY_MONTH.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            if let (Ok(day), Some(month)) = (c[1].parse::<u32>(), parse_month(&c[2]))
                && valid_month_day(month, day)
            {
                push(m.start(), m.end(), Kind::Date(DateSpec::Calendar { month, day }));
            }
        }
        for c in RE_TIME_AMPM.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            let hour: u32 = c[1].parse().unwrap_or(99);
            let minute: u32 = c.get(2).map_or(Ok(0), |g| g.as_str().parse()).unwrap_or(99);
            let pm = c[3].eq_ignore_ascii_case("p");
            if !(1..=12).contains(&hour) || minute > 59 {
                continue;
            }
            let hour24 = match (hour, pm) {
                (12, false) => 0,
                (12, true) => 12,
                (h, true) => h + 12,
                (h, false) => h,
            };
            push(m.start(), m.end(), Kind::Time(hm((hour24, minute))));
        }
        for c in RE_TIME_24H.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            let (Ok(h), Ok(mi)) = (c[1].parse(), c[2].parse()) else { continue };
            push(m.start(), m.end(), Kind::Time(hm((h, mi))));
        }
        for c in RE_TIME_AT_BARE.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            let Ok(h) = c[1].parse::<u32>() else { continue };
            // "at 5" almost always means 5pm; "at 9" means 9am; "at 14" is 24h.
            let hour24 = match h {
                1..=7 => h + 12,
                0 | 8..=23 => h,
                _ => continue,
            };
            push(m.start(), m.end(), Kind::Time(hm((hour24, 0))));
        }
        for c in RE_TIME_WORD.captures_iter(s) {
            let m = c.get(0).expect("group 0");
            let t = match c[1].to_ascii_lowercase().as_str() {
                "noon" | "midday" => (12, 0),
                "midnight" => LATE_EOD_TIME,
                "morning" => (9, 0),
                "afternoon" => (14, 0),
                _ => (18, 0), // evening
            };
            push(m.start(), m.end(), Kind::Time(hm(t)));
        }
        out
    }

    /// Pick the first date, the first time and/or an exact offset; claim their spans.
    fn take_when(&mut self) -> Option<When> {
        let mut cands = self.candidates();
        // Earliest first; on ties, the longest phrase wins ("next Friday" over "Friday").
        cands.sort_by_key(|c| (c.start, std::cmp::Reverse(c.end)));

        let mut when = When::default();
        for c in cands {
            if self.overlaps(c.start, c.end) {
                continue;
            }
            match c.kind {
                Kind::Offset(d) if when.offset.is_none() && when.date.is_none() && when.time.is_none() => {
                    when.offset = Some(d);
                }
                Kind::Date(spec) if when.date.is_none() && when.offset.is_none() => {
                    when.date = Some(spec);
                }
                Kind::Time(t) if when.time.is_none() && when.offset.is_none() => {
                    when.time = Some(t);
                }
                _ => continue,
            }
            self.claim(c.start, c.end);
        }
        (when != When::default()).then_some(when)
    }

    fn take_person(&mut self) -> Option<String> {
        // Explicit @mention wins.
        for c in RE_MENTION.captures_iter(self.input) {
            let g = c.get(1).expect("group 1");
            let at = g.start() - 1;
            if self.overlaps(at, g.end()) {
                continue;
            }
            let name = g.as_str().trim_end_matches(['.', '-', '_']);
            if name.is_empty() || NOT_NAMES.contains(&name.to_lowercase().as_str()) {
                continue;
            }
            self.claimed.push((at, at + 1 + name.len()));
            return Some(capitalize(name));
        }

        for c in RE_PERSON.captures_iter(self.input) {
            let whole = c.get(0).expect("group 0");
            let names = c.get(1).expect("group 1");
            // Keep leading capitalised words that are unclaimed and not date words.
            let mut end = names.start();
            for word in names.as_str().split_whitespace() {
                let w_start = self.input[end..].find(word).map_or(end, |i| end + i);
                let w_end = w_start + word.len();
                if self.overlaps(w_start, w_end) || NOT_NAMES.contains(&word.to_lowercase().as_str()) {
                    break;
                }
                end = w_end;
            }
            if end == names.start() || self.overlaps(whole.start(), end) {
                continue;
            }
            let name = self.input[names.start()..end].trim_end_matches(['\'', '’', '-']).to_string();
            self.claimed.push((whole.start(), end));
            return Some(name);
        }
        None
    }

    fn remaining_text(&self) -> String {
        let mut spans = self.claimed.clone();
        spans.sort_unstable();
        let mut out = String::with_capacity(self.input.len());
        let mut pos = 0;
        for (s, e) in spans {
            if s > pos {
                out.push_str(&self.input[pos..s]);
                out.push(' ');
            }
            pos = pos.max(e);
        }
        out.push_str(&self.input[pos.min(self.input.len())..]);
        out
    }
}

impl When {
    fn resolve<Tz: TimeZone>(self, now: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        if let Some(offset) = self.offset {
            return Some(now.clone() + offset);
        }
        let tz = now.timezone();
        let today = now.date_naive();
        let at = |date: NaiveDate, time: NaiveTime| local_at(&tz, date, time);
        let default = hm(DEFAULT_TIME);

        let Some(date) = self.date else {
            // Time only: the next occurrence of that clock time.
            let t = self.time?;
            let candidate = at(today, t);
            return Some(if candidate > *now { candidate } else { at(today + Duration::days(1), t) });
        };

        Some(match date {
            DateSpec::Today => match self.time {
                Some(t) => at(today, t),
                None => later_today_or_late(&at, today, default, now),
            },
            DateSpec::Tonight => {
                let t = self.time.map_or(hm(TONIGHT_TIME), |t| {
                    // "tonight at 9" means 21:00.
                    if t < hm((12, 0)) { t + Duration::hours(12) } else { t }
                });
                at(today, t)
            }
            DateSpec::Tomorrow => at(today + Duration::days(1), self.time.unwrap_or(default)),
            DateSpec::DayAfterTomorrow => at(today + Duration::days(2), self.time.unwrap_or(default)),
            DateSpec::Weekday { day, strictly_after_today } => {
                let t = self.time.unwrap_or(default);
                let mut ahead = days_until(today.weekday(), day, false);
                if ahead == 0 && (strictly_after_today || at(today, t) <= *now) {
                    ahead = 7;
                }
                at(today + Duration::days(ahead), t)
            }
            DateSpec::NextWeek => at(
                today + Duration::days(days_until(today.weekday(), Weekday::Mon, true)),
                self.time.unwrap_or(hm(WEEK_START_TIME)),
            ),
            DateSpec::Eod => match self.time {
                Some(t) => at(today, t),
                None => later_today_or_late(&at, today, hm(EOD_TIME), now),
            },
            DateSpec::Eow => {
                let t = self.time.unwrap_or(hm(EOD_TIME));
                let ahead = days_until(today.weekday(), Weekday::Fri, false);
                if ahead == 0 && at(today, t) <= *now {
                    at(today, hm(LATE_EOD_TIME))
                } else {
                    at(today + Duration::days(ahead), t)
                }
            }
            DateSpec::Calendar { month, day } => {
                let t = self.time.unwrap_or(default);
                let this_year = NaiveDate::from_ymd_opt(today.year(), month, day);
                let date = match this_year {
                    Some(d) if d >= today => d,
                    // Already passed this year (or Feb 29 in a non-leap year): next occurrence.
                    _ => (1..=8)
                        .find_map(|y| NaiveDate::from_ymd_opt(today.year() + y, month, day))?,
                };
                at(date, t)
            }
            DateSpec::InDays(n) => at(today + Duration::days(n), self.time.unwrap_or(now.time())),
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Byte offset just past the last whitespace char in `s` (0 if none). UTF-8 safe.
fn after_last_whitespace(s: &str) -> usize {
    s.char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8())
}

fn hm((h, m): (u32, u32)) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).expect("valid constant time")
}

/// Resolve a wall-clock time in `tz`. In a DST gap, use the first valid instant after it.
fn local_at<Tz: TimeZone>(tz: &Tz, date: NaiveDate, time: NaiveTime) -> DateTime<Tz> {
    let naive = NaiveDateTime::new(date, time);
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| tz.from_local_datetime(&(naive + Duration::hours(1))).earliest())
        .unwrap_or_else(|| tz.from_utc_datetime(&naive))
}

/// `time` today if still ahead, otherwise 23:59 today ("EOD" said at 18:00 means tonight).
fn later_today_or_late<Tz: TimeZone>(
    at: &impl Fn(NaiveDate, NaiveTime) -> DateTime<Tz>,
    today: NaiveDate,
    time: NaiveTime,
    now: &DateTime<Tz>,
) -> DateTime<Tz> {
    let t = at(today, time);
    if t > *now { t } else { at(today, hm(LATE_EOD_TIME)) }
}

/// Days from `from` to the next `to`. 0 if same day, unless `strict`, then 7.
fn days_until(from: Weekday, to: Weekday, strict: bool) -> i64 {
    let d = (i64::from(to.num_days_from_monday()) - i64::from(from.num_days_from_monday())).rem_euclid(7);
    if d == 0 && strict { 7 } else { d }
}

fn parse_weekday(s: &str) -> Option<Weekday> {
    Some(match s.get(..3)? {
        "mon" => Weekday::Mon,
        "tue" => Weekday::Tue,
        "wed" => Weekday::Wed,
        "thu" => Weekday::Thu,
        "fri" => Weekday::Fri,
        "sat" => Weekday::Sat,
        "sun" => Weekday::Sun,
        _ => return None,
    })
}

fn parse_month(s: &str) -> Option<u32> {
    let s = s.to_ascii_lowercase();
    Some(match s.get(..3)? {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    })
}

fn valid_month_day(month: u32, day: u32) -> bool {
    // 2024 is a leap year, so Feb 29 counts as valid here.
    NaiveDate::from_ymd_opt(2024, month, day).is_some()
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Collapse whitespace, drop filler ("I'll", "remind me to") and dangling connectors/punctuation.
fn clean_text(raw: &str) -> String {
    let mut text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    text = RE_LEADING_FILLER.replace(&text, "").into_owned();

    const TRAILING: &[&str] = &["by", "on", "at", "to", "for", "with", "due", "and", "before", "until", "till", "from"];
    loop {
        let trimmed = text.trim_matches(|c: char| c.is_whitespace() || ",;:-–—@".contains(c));
        let last_word = trimmed.rsplit(' ').next().unwrap_or("");
        if !last_word.is_empty() && TRAILING.iter().any(|w| w.eq_ignore_ascii_case(last_word)) && trimmed.len() > last_word.len() {
            text = trimmed[..trimmed.len() - last_word.len()].to_string();
        } else if trimmed.len() != text.len() {
            text = trimmed.to_string();
        } else {
            break;
        }
    }
    capitalize(&text)
}

fn truncate_chars(s: &str, max: usize) -> &str {
    s.char_indices().nth(max).map_or(s, |(i, _)| &s[..i])
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    /// IST, UTC+05:30. A non-whole-hour offset catches naive UTC mistakes.
    fn tz() -> FixedOffset {
        FixedOffset::east_opt(5 * 3600 + 1800).unwrap()
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<FixedOffset> {
        tz().with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    /// Wednesday 2026-12-09 10:00 local.
    fn wed_10am() -> DateTime<FixedOffset> {
        at(2026, 12, 9, 10, 0)
    }

    fn parse_at(input: &str, now: DateTime<FixedOffset>) -> ParsedCapture {
        parse_capture(input, &now)
    }

    fn parse(input: &str) -> ParsedCapture {
        parse_at(input, wed_10am())
    }

    fn due(input: &str) -> Option<DateTime<FixedOffset>> {
        due_at(input, wed_10am())
    }

    fn due_at(input: &str, now: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
        parse_at(input, now)
            .due_at
            .map(|ts| tz().timestamp_opt(ts, 0).unwrap())
    }

    // ---- The headline example ----------------------------------------------

    #[test]
    fn full_sentence_extracts_all_three_parts() {
        let p = parse("Send deck to Yash Friday 5pm");
        assert_eq!(p.text, "Send deck");
        assert_eq!(p.person.as_deref(), Some("Yash"));
        assert_eq!(p.due_at, Some(at(2026, 12, 11, 17, 0).timestamp()));
    }

    #[test]
    fn filler_and_connectors_are_stripped() {
        let p = parse("I'll send the report to Priya by Monday");
        assert_eq!(p.text, "Send the report");
        assert_eq!(p.person.as_deref(), Some("Priya"));
        assert_eq!(due("I'll send the report to Priya by Monday"), Some(at(2026, 12, 14, 17, 0)));

        assert_eq!(parse("finish slides due by tomorrow").text, "Finish slides");
        assert_eq!(parse("remind me to call the bank at 3pm").text, "Call the bank");
    }

    // ---- Relative days ------------------------------------------------------

    #[test]
    fn tomorrow_and_today() {
        assert_eq!(due("call mum tomorrow"), Some(at(2026, 12, 10, 17, 0)));
        assert_eq!(due("call mum tmrw 9am"), Some(at(2026, 12, 10, 9, 0)));
        assert_eq!(due("call mum today"), Some(at(2026, 12, 9, 17, 0)));
        assert_eq!(parse("call mum tomorrow").text, "Call mum");
        assert_eq!(due("pay rent day after tomorrow"), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(parse("pay rent day after tomorrow").text, "Pay rent");
    }

    #[test]
    fn quick_capture_understands_hinglish_dates() {
        let now = wed_10am();
        let tz = tz();
        let due = |s: &str| parse_quick_capture(s, &now).due_at.map(|t| tz.timestamp_opt(t, 0).unwrap());
        assert_eq!(due("report kal tak"), Some(at(2026, 12, 10, 17, 0)));
        assert_eq!(parse_quick_capture("report kal tak", &now).text, "Report");
        assert_eq!(due("contract parso tak"), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(due("deck kal subah"), Some(at(2026, 12, 10, 9, 0)));
        assert_eq!(due("invoice aaj raat tak"), Some(at(2026, 12, 9, 20, 0)));
        // English input is unchanged.
        assert_eq!(parse_quick_capture("Send deck to Yash Friday 5pm", &now), parse("Send deck to Yash Friday 5pm"));
    }

    #[test]
    fn today_after_default_time_means_tonight() {
        assert_eq!(due_at("ship it today", at(2026, 12, 9, 18, 30)), Some(at(2026, 12, 9, 23, 59)));
    }

    #[test]
    fn tonight() {
        assert_eq!(due("watch the demo tonight"), Some(at(2026, 12, 9, 20, 0)));
        assert_eq!(due("watch the demo tonight at 9"), Some(at(2026, 12, 9, 21, 0)));
    }

    // ---- Weekdays -----------------------------------------------------------

    #[test]
    fn weekday_resolves_to_upcoming_day() {
        assert_eq!(due("Friday 5pm"), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(due("fri"), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(due("on monday"), Some(at(2026, 12, 14, 17, 0)));
        assert_eq!(due("tuesday"), Some(at(2026, 12, 15, 17, 0)));
    }

    #[test]
    fn same_weekday_is_today_if_still_ahead_else_next_week() {
        // Now is Wednesday 10:00.
        assert_eq!(due("wednesday 3pm"), Some(at(2026, 12, 9, 15, 0)));
        assert_eq!(due("wednesday 9am"), Some(at(2026, 12, 16, 9, 0)));
        assert_eq!(due("next wednesday"), Some(at(2026, 12, 16, 17, 0)));
    }

    #[test]
    fn next_weekday_is_never_today() {
        assert_eq!(due("next friday"), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(due_at("next friday", at(2026, 12, 11, 8, 0)), Some(at(2026, 12, 18, 17, 0)));
    }

    #[test]
    fn ambiguous_weekday_abbreviations_need_context() {
        let p = parse("sat with Yash about the budget");
        assert_eq!(p.due_at, None);
        assert_eq!(p.person.as_deref(), Some("Yash"));
        assert_eq!(p.text, "Sat about the budget");

        assert_eq!(due("lunch on sat"), Some(at(2026, 12, 12, 17, 0)));
        assert_eq!(due("brunch this sun"), Some(at(2026, 12, 13, 17, 0)));
    }

    // ---- Relative offsets ---------------------------------------------------

    #[test]
    fn in_n_units() {
        assert_eq!(due("in 2 hours"), Some(at(2026, 12, 9, 12, 0)));
        assert_eq!(due("review PR in 30 mins"), Some(at(2026, 12, 9, 10, 30)));
        assert_eq!(due("in 45m"), Some(at(2026, 12, 9, 10, 45)));
        assert_eq!(due("in an hour"), Some(at(2026, 12, 9, 11, 0)));
        assert_eq!(due("in half an hour"), Some(at(2026, 12, 9, 10, 30)));
        assert_eq!(due("in 3 days"), Some(at(2026, 12, 12, 10, 0)));
        assert_eq!(due("in 3 days at 5pm"), Some(at(2026, 12, 12, 17, 0)));
        assert_eq!(due("in 2 weeks"), Some(at(2026, 12, 23, 10, 0)));
        assert_eq!(parse("review PR in 30 mins").text, "Review PR");
    }

    #[test]
    fn offset_wins_over_other_times() {
        assert_eq!(due("in 2 hours at 5pm"), Some(at(2026, 12, 9, 12, 0)));
    }

    #[test]
    fn in_zero_units_is_not_a_date() {
        assert_eq!(due("in 0 hours"), None);
    }

    // ---- EOD / EOW / next week ---------------------------------------------

    #[test]
    fn eod() {
        assert_eq!(due("send invoice EOD"), Some(at(2026, 12, 9, 17, 0)));
        assert_eq!(due("send invoice by end of day"), Some(at(2026, 12, 9, 17, 0)));
        assert_eq!(due("send invoice cob"), Some(at(2026, 12, 9, 17, 0)));
        assert_eq!(parse("send invoice by EOD").text, "Send invoice");
    }

    #[test]
    fn eod_after_five_means_end_of_tonight() {
        assert_eq!(due_at("send invoice eod", at(2026, 12, 9, 19, 0)), Some(at(2026, 12, 9, 23, 59)));
    }

    #[test]
    fn eow_and_next_week() {
        assert_eq!(due("wrap up EOW"), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(due_at("wrap up EOW", at(2026, 12, 12, 10, 0)), Some(at(2026, 12, 18, 17, 0)));
        assert_eq!(due_at("wrap up end of week", at(2026, 12, 11, 18, 0)), Some(at(2026, 12, 11, 23, 59)));
        assert_eq!(due("plan roadmap next week"), Some(at(2026, 12, 14, 9, 0)));
    }

    // ---- Clock times --------------------------------------------------------

    #[test]
    fn time_only_uses_next_occurrence() {
        assert_eq!(due("standup notes 5pm"), Some(at(2026, 12, 9, 17, 0)));
        assert_eq!(due("gym 9am"), Some(at(2026, 12, 10, 9, 0)));
        assert_eq!(due("call at 17:30"), Some(at(2026, 12, 9, 17, 30)));
        assert_eq!(due("call @ 5:15 pm"), Some(at(2026, 12, 9, 17, 15)));
        assert_eq!(due("call 5 p.m."), Some(at(2026, 12, 9, 17, 0)));
        assert_eq!(due("lunch at noon"), Some(at(2026, 12, 9, 12, 0)));
    }

    #[test]
    fn bare_at_hour_heuristic() {
        assert_eq!(due("call at 5"), Some(at(2026, 12, 9, 17, 0))); // 1..=7 -> pm
        assert_eq!(due("call at 9"), Some(at(2026, 12, 10, 9, 0))); // 9am already passed
        assert_eq!(due("call at 14"), Some(at(2026, 12, 9, 14, 0)));
    }

    #[test]
    fn twelve_am_and_pm() {
        assert_eq!(due("tomorrow 12am"), Some(at(2026, 12, 10, 0, 0)));
        assert_eq!(due("tomorrow 12pm"), Some(at(2026, 12, 10, 12, 0)));
    }

    #[test]
    fn invalid_clock_times_are_ignored() {
        assert_eq!(due("13pm"), None);
        assert_eq!(due("25:00"), None);
        assert_eq!(parse("buy 3 apples").due_at, None);
    }

    // ---- Calendar dates -----------------------------------------------------

    #[test]
    fn month_day_this_year_or_next() {
        assert_eq!(due("gift Dec 25"), Some(at(2026, 12, 25, 17, 0)));
        assert_eq!(due("gift 25th December 10am"), Some(at(2026, 12, 25, 10, 0)));
        assert_eq!(due("taxes jan 3"), Some(at(2027, 1, 3, 17, 0)));
        assert_eq!(due("renew on the 1st of March"), Some(at(2027, 3, 1, 17, 0)));
        assert_eq!(parse("renew on the 1st of March").text, "Renew");
    }

    #[test]
    fn leap_day_rolls_to_next_leap_year() {
        assert_eq!(due("party feb 29"), Some(at(2028, 2, 29, 17, 0)));
    }

    #[test]
    fn impossible_calendar_dates_are_left_in_text() {
        let p = parse("Feb 30 nonsense");
        assert_eq!(p.due_at, None);
        assert_eq!(p.text, "Feb 30 nonsense");
    }

    // ---- People -------------------------------------------------------------

    #[test]
    fn person_needs_preposition_and_capital() {
        assert_eq!(parse("Email Tom about the budget").person, None); // not "tomorrow" either
        assert_eq!(parse("Email Tom about the budget").due_at, None);
        assert_eq!(parse("send notes to the team").person, None);
        assert_eq!(parse("lunch with Yash Patel tomorrow 1pm").person.as_deref(), Some("Yash Patel"));
        assert_eq!(parse("lunch with Yash Patel tomorrow 1pm").text, "Lunch");
        assert_eq!(parse("grab a gift for Zoë").person.as_deref(), Some("Zoë"));
    }

    #[test]
    fn person_stops_at_date_words() {
        let p = parse("send to Yash Friday");
        assert_eq!(p.person.as_deref(), Some("Yash"));
        assert_eq!(p.due_at, Some(at(2026, 12, 11, 17, 0).timestamp()));

        let p = parse("move it to Friday");
        assert_eq!(p.person, None);
        assert_eq!(p.text, "Move it");
    }

    #[test]
    fn mention_syntax() {
        let p = parse("@yash send notes eow");
        assert_eq!(p.person.as_deref(), Some("Yash"));
        assert_eq!(p.text, "Send notes");
        assert_eq!(p.due_at, Some(at(2026, 12, 11, 17, 0).timestamp()));
        assert_eq!(parse("email a@b.com").person, None);
    }

    // ---- Edge cases ---------------------------------------------------------

    #[test]
    fn plain_text_passes_through() {
        let p = parse("Pay rent");
        assert_eq!(p, ParsedCapture { text: "Pay rent".into(), person: None, due_at: None });
    }

    #[test]
    fn empty_and_whitespace_input() {
        for input in ["", "   ", "\t\n"] {
            assert_eq!(parse(input), ParsedCapture { text: String::new(), person: None, due_at: None });
        }
    }

    #[test]
    fn only_a_date_leaves_empty_text() {
        let p = parse("tomorrow 5pm");
        assert_eq!(p.text, "");
        assert!(p.due_at.is_some());
    }

    #[test]
    fn case_insensitive_and_extra_whitespace() {
        assert_eq!(due("  SEND   deck   FRIDAY   5PM  "), Some(at(2026, 12, 11, 17, 0)));
        assert_eq!(parse("  SEND   deck   FRIDAY   5PM  ").text, "SEND deck");
    }

    #[test]
    fn first_date_wins_and_later_ones_stay_in_text() {
        let p = parse("move standup from monday to friday");
        assert_eq!(p.due_at, Some(at(2026, 12, 14, 17, 0).timestamp()));
        assert!(p.text.contains("friday"));
    }

    #[test]
    fn year_rollover_for_tomorrow_and_weekday() {
        let nye = at(2026, 12, 31, 12, 0); // Thursday
        assert_eq!(due_at("tomorrow", nye), Some(at(2027, 1, 1, 17, 0)));
        assert_eq!(due_at("monday", nye), Some(at(2027, 1, 4, 17, 0)));
    }

    #[test]
    fn unicode_input_does_not_panic() {
        let p = parse("📦 ship 🚀 to Zoë — tomorrow ✅");
        assert_eq!(p.person.as_deref(), Some("Zoë"));
        assert!(p.due_at.is_some());
        let p = parse("call\u{3000}by\u{3000}friday"); // ideographic spaces
        assert_eq!(p.due_at, Some(at(2026, 12, 11, 17, 0).timestamp()));
        assert_eq!(p.text, "Call");
        let long = "é".repeat(2 * MAX_INPUT_CHARS);
        assert_eq!(truncate_chars(&long, MAX_INPUT_CHARS).chars().count(), MAX_INPUT_CHARS);
    }

    // ---- Snooze -------------------------------------------------------------

    #[test]
    fn snooze_targets() {
        let now = wed_10am();
        assert_eq!(snooze_target(SnoozeOption::Hour, &now), at(2026, 12, 9, 11, 0));
        assert_eq!(snooze_target(SnoozeOption::Tomorrow, &now), at(2026, 12, 10, 9, 0));
        assert_eq!(snooze_target(SnoozeOption::NextWeek, &now), at(2026, 12, 14, 9, 0));
        let monday = at(2026, 12, 14, 8, 0);
        assert_eq!(snooze_target(SnoozeOption::NextWeek, &monday), at(2026, 12, 21, 9, 0));
    }
}
