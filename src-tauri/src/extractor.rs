//! Promise extraction behind one swappable trait.
//!
//! The importer, the Tauri commands and the UI only ever see `dyn PromiseExtractor`.
//! Swapping the deterministic [`RuleBasedExtractor`] for the local-LLM [`OllamaExtractor`]
//! (feature `ollama`) is a one-line change in [`from_env`]. No DB, command or React code moves.
//!
//! Contract (see CLAUDE.md §4):
//! * `extract` is a function of `(text, reference time)` only. "Now" is the message's own
//!   timestamp, so "kal tak" in a chat from last Tuesday means last Wednesday, not tomorrow.
//! * Every result carries a `confidence` in `0.0..=1.0` and the `matched_phrase` that
//!   triggered it, so the Review & Confirm UI can explain *why* something was picked up.

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, FixedOffset};
use regex::Regex;
use serde::Serialize;

use crate::parser;

/// Results below this confidence are dropped by callers (the importer) by default.
pub const MIN_CONFIDENCE: f32 = 0.5;

// ---------------------------------------------------------------------------
// The interface
// ---------------------------------------------------------------------------

/// One message to analyse.
#[derive(Debug, Clone, Copy)]
pub struct ExtractionInput<'a> {
    pub text: &'a str,
    /// When the message was written, in the user's timezone. Relative dates resolve against this.
    pub reference: DateTime<FixedOffset>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExtractedPromise {
    pub text: String,
    pub person: Option<String>,
    /// Unix seconds, UTC.
    pub due_at: Option<i64>,
    pub confidence: f32,
    /// The words that marked this as a commitment ("bhej dunga", "I'll", "get back to you").
    pub matched_phrase: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error("extractor unavailable: {0}")]
    Unavailable(String),
    #[error("extractor returned unusable output: {0}")]
    InvalidOutput(String),
}

pub trait PromiseExtractor: Send + Sync {
    /// Stable identifier, recorded in `promises.source` (e.g. "rules", "ollama:llama3.2").
    fn name(&self) -> &str;
    fn extract(&self, input: &ExtractionInput<'_>) -> Result<Vec<ExtractedPromise>, ExtractError>;
}

pub type SharedExtractor = Arc<dyn PromiseExtractor>;

/// Tauri-managed handle to the active extractor.
pub struct ExtractorState(pub SharedExtractor);

/// Pick the extractor at startup. Default: rules. With the `ollama` feature and
/// `ORA_EXTRACTOR=ollama`: Ollama, falling back to rules whenever the model is unreachable.
pub fn from_env() -> SharedExtractor {
    #[cfg(feature = "ollama")]
    if std::env::var("ORA_EXTRACTOR").is_ok_and(|v| v.eq_ignore_ascii_case("ollama")) {
        match OllamaExtractor::from_env() {
            Ok(ollama) => return Arc::new(FallbackExtractor::new(ollama, RuleBasedExtractor)),
            Err(e) => eprintln!("[ora] Ollama extractor disabled: {e}"),
        }
    }
    Arc::new(RuleBasedExtractor)
}

/// Try `primary`; on error, use `fallback`. Composes any two extractors.
pub struct FallbackExtractor<P, F> {
    primary: P,
    fallback: F,
}

impl<P: PromiseExtractor, F: PromiseExtractor> FallbackExtractor<P, F> {
    pub fn new(primary: P, fallback: F) -> Self {
        Self { primary, fallback }
    }
}

impl<P: PromiseExtractor, F: PromiseExtractor> PromiseExtractor for FallbackExtractor<P, F> {
    fn name(&self) -> &str {
        self.primary.name()
    }

    fn extract(&self, input: &ExtractionInput<'_>) -> Result<Vec<ExtractedPromise>, ExtractError> {
        self.primary.extract(input).or_else(|e| {
            eprintln!("[ora] {} failed ({e}); using {}", self.primary.name(), self.fallback.name());
            self.fallback.extract(input)
        })
    }
}

// ---------------------------------------------------------------------------
// Rule-based extractor (English + Hinglish)
// ---------------------------------------------------------------------------

/// Deterministic, offline, fast (µs per message). The default extractor.
///
/// Per sentence: strip acknowledgements ("ok", "haan", "sure"), drop questions and requests,
/// find a first-person commitment trigger, reject negations, then reuse the quick-capture
/// [`parser`] for the due date and recipient (Hinglish time words are first mapped to English:
/// "kal tak" → "by tomorrow", "parso" → "day after tomorrow", "shaam" → "evening").
#[derive(Debug, Default, Clone, Copy)]
pub struct RuleBasedExtractor;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Strength {
    Medium,
    Strong,
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).expect("valid regex"));
    };
}

// -- Triggers -------------------------------------------------------------------
// English first person: "I'll", "I will", "we'll", "I'm going to", "let me". Group 1 = next word.
re!(
    RE_EN_FIRST_PERSON,
    r"(?i)\b(?:i\s*['’]ll|i\s+will|i\s+shall|i\s*['’]m\s+going\s+to|i\s+am\s+going\s+to|i\s+promise\s+to|we\s*['’]ll|we\s+will|let\s+me)\s+(\w+)"
);
// Chat shorthand with the subject dropped: "Will send by EOD", "Will do the form tonight".
re!(RE_EN_WILL_START, r"(?i)^will\s+(\w+)((?:\s+\S+)*)");
re!(
    RE_EN_PHRASE,
    r"(?i)\b(?:get\s+back\s+to\s+you|revert\s+(?:back|by)|consider\s+it\s+done|on\s+it|i\s+can\s+(?:send|share|do|finish|have|get|deliver)|will\s+do)\b"
);
// Hinglish future, first person: "bhej dunga", "kar lunga", "bataungi", "karenge".
re!(
    RE_HI_FUTURE,
    r"(?i)\b(?:d|l|kar|bhej|bata|dekh|likh|bana|bol|bhar|nipta|sambhal|samjha|pahucha|pahuncha)(?:unga|ungi|oonga|oongi|enge)\b"
);
// Hinglish present-for-near-future: "bhejta hu", "share karta hu", "deti hoon".
re!(
    RE_HI_PRESENT,
    r"(?i)\b(?:bhej|kar|de|le|dekh|bata|likh|bana|nipta|bhar)(?:ta|ti)\s+(?:hu|hoon|hun|hoo|hu+n)\b"
);
// Hinglish obligation: "forward karna hai", "report bhejna hai".
re!(
    RE_HI_NEED,
    r"(?i)\b(?:karna|bhejna|dena|dekhna|likhna|banana|bharna)\s+(?:hai|h|he)\b"
);

// -- Filters --------------------------------------------------------------------
re!(
    RE_ACK,
    r"(?i)^(?:ok(?:ay)?|okk+|haan|haa|ha|ji|sure|yes|yeah|yep|yup|theek\s+hai|thik\s+hai|cool|alright|fine|great|noted|right|hmm+|acha|achha|accha)\b[\s,!.:;-]*"
);
re!(
    RE_REQUEST_START,
    r"(?i)^(?:please|pls|plz|kindly|can\s+you|could\s+you|would\s+you|will\s+you|do\s+you|did\s+you|are\s+you|kya|kab|kaun|kyun|kaise|tum|aap|tu)\b"
);
re!(
    RE_NEGATION,
    r"(?i)\b(?:won['’]?t|will\s+not|can['’]?t|cannot|can\s+not|not|never|nahi|nahin|nhi|mat)\b"
);
re!(
    RE_HEDGE,
    r"(?i)\b(?:maybe|might|probably|perhaps|possibly|hopefully|try|trying|shayad|koshish|agar|if\s+possible)\b"
);
re!(
    RE_ACTION,
    r"(?i)\b(?:send|share|call|ping|e?mail|review|check|fix|finish|update|submit|pay|forward|book|deliver|prepare|draft|confirm|schedule|set\s+up|follow\s+up|get\s+back|revert|bhej\w*|kar\w*|d(?:unga|ungi|enge)|bata\w*|likh\w*|bana\w*)\b"
);
re!(RE_URL, r"(?i)\bhttps?://\S+");
re!(RE_SENTENCE_END, r"[.!?]+(?:\s+|$)|\n+");
// "Yash ko bhej dunga" → person Yash.
re!(RE_HI_PERSON, r"\b([\p{Lu}][\p{L}]+)\s+ko\b");
re!(RE_LEADING_SUBJECT, r"(?i)^(?:will|we\s*['’]ll|we\s+will|let\s+me|main|mai|mein)\s+");
re!(RE_TRAILING_NOISE, r"(?i)(?:,\s*(?:promise|pakka|for\s+sure))?[\s,;:!.-]*$");

// -- Hinglish → English time words (applied in order) --------------------------
static HINGLISH_TIME: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"(?i)\bkal\s+subah\b", "tomorrow morning"),
        (r"(?i)\bkal\s+shaam\s+(?:tak|ko)?\b", "tomorrow evening"),
        (r"(?i)\bkal\s+tak\b", "by tomorrow"),
        (r"(?i)\bkal\b", "tomorrow"),
        (r"(?i)\bpar(?:s|so|son)o?\s+tak\b", "by day after tomorrow"),
        (r"(?i)\bpar(?:so|son)\b", "day after tomorrow"),
        (r"(?i)\baaj\s+raat\s+(?:tak|ko)\b", "by tonight"),
        (r"(?i)\baaj\s+shaam\s+(?:tak|ko)\b", "by this evening"),
        (r"(?i)\baaj\s+raat\b", "tonight"),
        (r"(?i)\baaj\s+shaam\b", "this evening"),
        (r"(?i)\baaj\b", "today"),
        (r"(?i)\bshaam\s+(?:tak|ko)\b", "by evening"),
        (r"(?i)\bshaam\b", "evening"),
        (r"(?i)\bsubah\b", "morning"),
        (r"(?i)\braat\s+(?:tak|ko)\b", "tonight"),
        (r"(?i)\bagle\s+hafte\b", "next week"),
        (r"(?i)\bis\s+hafte\b", "end of week"),
        (r"(?i)\b(\d{1,2})\s*baje\b", "at $1"),
        (r"(?i)\b(monday|tuesday|wednesday|thursday|friday|saturday|sunday)\s+(?:ko|tak)\b", "by $1"),
        (r"(?i)\btak\b", "by"),
    ]
    .into_iter()
    .map(|(p, r)| (Regex::new(p).expect("valid regex"), r))
    .collect()
});

fn hinglish_to_english(s: &str) -> String {
    HINGLISH_TIME
        .iter()
        .fold(s.to_owned(), |acc, (re, rep)| re.replace_all(&acc, *rep).into_owned())
}

struct Trigger {
    start: usize,
    end: usize,
    strength: Strength,
    /// English first-person triggers start the commitment clause ("Sure, I'll …" → "I'll …").
    starts_clause: bool,
}

/// Words that may precede a Hinglish verb group and belong in `matched_phrase`.
const PHRASE_LEAD_WORDS: &[&str] = &[
    "bhej", "kar", "de", "le", "share", "send", "forward", "call", "check", "update", "review",
    "submit", "pay", "email", "mail", "ping", "book", "confirm", "dekh", "bata", "likh",
];

impl RuleBasedExtractor {
    fn find_trigger(sentence: &str) -> Option<Trigger> {
        let mut best: Option<Trigger> = None;
        let mut consider = |t: Trigger| {
            let better = match &best {
                None => true,
                Some(b) => t.strength > b.strength || (t.strength == b.strength && t.start < b.start),
            };
            if better {
                best = Some(t);
            }
        };

        for c in RE_EN_FIRST_PERSON.captures_iter(sentence) {
            let m = c.get(0).expect("group 0");
            let next = c[1].to_ascii_lowercase();
            if next == "know" {
                continue; // "let me know" asks the other person to act
            }
            let strength = if m.as_str().to_ascii_lowercase().starts_with("let") || next == "be" {
                Strength::Medium
            } else {
                Strength::Strong
            };
            consider(Trigger { start: m.start(), end: m.end(), strength, starts_clause: true });
        }
        if let Some(c) = RE_EN_WILL_START.captures(sentence) {
            let m = c.get(0).expect("group 0");
            let has_object = c.get(2).is_some_and(|g| !g.as_str().trim().is_empty());
            let strength = if has_object { Strength::Strong } else { Strength::Medium };
            let end = c.get(1).map_or(m.end(), |g| g.end());
            consider(Trigger { start: 0, end, strength, starts_clause: true });
        }
        for m in RE_EN_PHRASE.find_iter(sentence) {
            let lower = m.as_str().to_ascii_lowercase();
            let strength = if lower.starts_with("get back") || lower.starts_with("consider") || lower.starts_with("revert") {
                Strength::Strong
            } else {
                Strength::Medium
            };
            consider(Trigger { start: m.start(), end: m.end(), strength, starts_clause: false });
        }
        for (re, strength) in [
            (&*RE_HI_FUTURE, Strength::Strong),
            (&*RE_HI_PRESENT, Strength::Strong),
            (&*RE_HI_NEED, Strength::Medium),
        ] {
            for m in re.find_iter(sentence) {
                consider(Trigger {
                    start: extend_with_lead_word(sentence, m.start()),
                    end: m.end(),
                    strength,
                    starts_clause: false,
                });
            }
        }
        best
    }

    fn extract_sentence(sentence: &str, reference: &DateTime<FixedOffset>) -> Option<ExtractedPromise> {
        // 1. Drop leading acknowledgements: "Haan, …", "Sure, …", "ok ok …".
        let mut s = sentence.trim();
        while let Some(m) = RE_ACK.find(s) {
            if m.end() == 0 {
                break;
            }
            s = s[m.end()..].trim_start();
        }
        if s.is_empty() || s.ends_with('?') || RE_REQUEST_START.is_match(s) {
            return None;
        }

        // 2. Commitment trigger, then hard rejections.
        let trigger = Self::find_trigger(s)?;
        if RE_NEGATION.is_match(s) {
            return None;
        }
        let matched_phrase = s[trigger.start..trigger.end].trim().to_owned();
        let hedged = RE_HEDGE.is_match(s);
        let has_action = RE_ACTION.is_match(s);

        // 3. Clause text → English time words → quick-capture parser (due date + "to X").
        let clause = if trigger.starts_clause { &s[trigger.start..] } else { s };
        let normalized = hinglish_to_english(clause);
        let parsed = parser::parse_capture(&normalized, reference);

        let mut text = parsed.text;
        let mut person = parsed.person;
        if person.is_none() {
            if let Some(c) = RE_HI_PERSON.captures(&text) {
                let name = c[1].to_owned();
                if !parser::NOT_NAMES.contains(&name.to_lowercase().as_str()) {
                    text = text.replacen(&c[0], "", 1);
                    person = Some(name);
                }
            }
        }
        let text = clean_text(&text);
        if text.is_empty() {
            return None;
        }

        // 4. Confidence: trigger strength, plus a deadline and a concrete action, minus hedging.
        let mut confidence: f32 = match trigger.strength {
            Strength::Strong => 0.65,
            Strength::Medium => 0.5,
        };
        if parsed.due_at.is_some() {
            confidence += 0.2;
        }
        if has_action {
            confidence += 0.1;
        }
        if hedged {
            // A hedge ("maybe", "shayad", "try") outweighs deadline + action bonuses.
            confidence -= 0.5;
        }
        if text.split_whitespace().count() <= 2 {
            confidence -= 0.15;
        }

        Some(ExtractedPromise {
            text,
            person,
            due_at: parsed.due_at,
            confidence: (confidence.clamp(0.05, 0.98) * 100.0).round() / 100.0,
            matched_phrase,
        })
    }
}

impl PromiseExtractor for RuleBasedExtractor {
    fn name(&self) -> &str {
        "rules"
    }

    fn extract(&self, input: &ExtractionInput<'_>) -> Result<Vec<ExtractedPromise>, ExtractError> {
        let without_urls = RE_URL.replace_all(input.text, " ");
        Ok(split_sentences(&without_urls)
            .filter_map(|s| Self::extract_sentence(s, &input.reference))
            .filter(|p| p.confidence >= MIN_CONFIDENCE)
            .collect())
    }
}

/// Include one preceding word in the phrase if it is part of the verb group ("bhej dunga").
fn extend_with_lead_word(s: &str, start: usize) -> usize {
    let before = s[..start].trim_end();
    let word_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let word = &before[word_start..];
    if PHRASE_LEAD_WORDS.iter().any(|w| w.eq_ignore_ascii_case(word)) {
        word_start
    } else {
        start
    }
}

fn split_sentences(text: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let mut last = 0;
    for m in RE_SENTENCE_END.find_iter(text) {
        // Keep a trailing '?' with its sentence so questions can be recognised.
        let keep = text[m.start()..m.end()].trim_end().trim_end_matches(['.', '!']);
        parts.push(&text[last..m.start() + keep.len()]);
        last = m.end();
    }
    parts.push(&text[last..]);
    parts.into_iter().map(str::trim).filter(|s| !s.is_empty())
}

fn clean_text(text: &str) -> String {
    let mut t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    t = RE_LEADING_SUBJECT.replace(&t, "").into_owned();
    t = RE_TRAILING_NOISE.replace(&t, "").into_owned();
    let t = t.trim_matches(|c: char| c.is_whitespace() || ",;:-".contains(c));
    let mut chars = t.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Ollama extractor (optional, local only)
// ---------------------------------------------------------------------------

#[cfg(feature = "ollama")]
pub use ollama::OllamaExtractor;

#[cfg(feature = "ollama")]
mod ollama {
    use super::*;
    use serde::Deserialize;

    pub const DEFAULT_URL: &str = "http://localhost:11434/api/generate";
    pub const DEFAULT_MODEL: &str = "llama3.2";

    /// Same trait, different engine: a local model via Ollama's `/api/generate`.
    /// Refuses any non-loopback URL, so message text can never leave the machine.
    pub struct OllamaExtractor {
        client: reqwest::blocking::Client,
        url: String,
        model: String,
        name: String,
    }

    impl OllamaExtractor {
        pub fn new(url: &str, model: &str) -> Result<Self, ExtractError> {
            let parsed = reqwest::Url::parse(url).map_err(|e| ExtractError::Unavailable(e.to_string()))?;
            let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"));
            if parsed.scheme() != "http" || !loopback {
                return Err(ExtractError::Unavailable(format!(
                    "refusing non-local Ollama URL {url}: Ora is offline-only"
                )));
            }
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .map_err(|e| ExtractError::Unavailable(e.to_string()))?;
            Ok(Self { client, url: url.to_owned(), model: model.to_owned(), name: format!("ollama:{model}") })
        }

        /// `ORA_OLLAMA_URL` / `ORA_OLLAMA_MODEL`, defaulting to localhost:11434 and llama3.2.
        pub fn from_env() -> Result<Self, ExtractError> {
            let url = std::env::var("ORA_OLLAMA_URL").unwrap_or_else(|_| DEFAULT_URL.into());
            let model = std::env::var("ORA_OLLAMA_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into());
            Self::new(&url, &model)
        }
    }

    #[derive(Deserialize)]
    struct GenerateResponse {
        response: String,
    }

    #[derive(Deserialize)]
    struct ModelOutput {
        #[serde(default)]
        promises: Vec<ModelPromise>,
    }

    #[derive(Deserialize)]
    struct ModelPromise {
        text: String,
        person: Option<String>,
        /// Local wall-clock time, "YYYY-MM-DDTHH:MM".
        due: Option<String>,
        confidence: Option<f32>,
        matched_phrase: Option<String>,
    }

    pub(crate) fn build_prompt(input: &ExtractionInput<'_>) -> String {
        format!(
            "You extract commitments (promises) that the AUTHOR of a message makes. Messages may \
             mix English and Hinglish. Ignore questions, requests to others, things already done, \
             negations, and commitments by third parties.\n\
             The message was written at {reference} (local time, weekday {weekday}).\n\
             Reply with JSON only: {{\"promises\":[{{\"text\":\"short imperative task\",\
             \"person\":\"recipient name or null\",\"due\":\"YYYY-MM-DDTHH:MM local or null\",\
             \"confidence\":0.0-1.0,\"matched_phrase\":\"exact words from the message\"}}]}}. \
             Use {{\"promises\":[]}} if there are none.\n\nMessage:\n\"\"\"\n{text}\n\"\"\"",
            reference = input.reference.format("%Y-%m-%dT%H:%M"),
            weekday = input.reference.format("%A"),
            text = input.text,
        )
    }

    /// Validate and convert raw model JSON. Pure, so it is unit-tested without a server.
    pub(crate) fn parse_model_output(
        raw: &str,
        input: &ExtractionInput<'_>,
    ) -> Result<Vec<ExtractedPromise>, ExtractError> {
        let out: ModelOutput =
            serde_json::from_str(raw).map_err(|e| ExtractError::InvalidOutput(e.to_string()))?;
        let tz = *input.reference.offset();
        let haystack = input.text.to_lowercase();
        Ok(out
            .promises
            .into_iter()
            .filter(|p| !p.text.trim().is_empty())
            .map(|p| {
                let due_at = p.due.as_deref().and_then(|d| {
                    chrono::NaiveDateTime::parse_from_str(d, "%Y-%m-%dT%H:%M")
                        .ok()
                        .and_then(|naive| naive.and_local_timezone(tz).single())
                        .map(|dt| dt.timestamp())
                });
                let phrase = p.matched_phrase.unwrap_or_default();
                let mut confidence = p.confidence.unwrap_or(0.5).clamp(0.0, 1.0);
                // Guard against hallucination: the cited phrase must occur in the message.
                if phrase.is_empty() || !haystack.contains(&phrase.to_lowercase()) {
                    confidence *= 0.5;
                }
                ExtractedPromise {
                    text: p.text.trim().to_owned(),
                    person: p.person.filter(|s| !s.trim().is_empty() && s != "null"),
                    due_at,
                    confidence: (confidence * 100.0).round() / 100.0,
                    matched_phrase: phrase,
                }
            })
            .collect())
    }

    impl PromiseExtractor for OllamaExtractor {
        fn name(&self) -> &str {
            &self.name
        }

        fn extract(&self, input: &ExtractionInput<'_>) -> Result<Vec<ExtractedPromise>, ExtractError> {
            let body = serde_json::json!({
                "model": self.model,
                "prompt": build_prompt(input),
                "format": "json",
                "stream": false,
                "options": { "temperature": 0 },
            });
            let resp: GenerateResponse = self
                .client
                .post(&self.url)
                .json(&body)
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .map_err(|e| ExtractError::Unavailable(e.to_string()))?
                .json()
                .map_err(|e| ExtractError::InvalidOutput(e.to_string()))?;
            parse_model_output(&resp.response, input)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use chrono::TimeZone;

        fn input(text: &str) -> ExtractionInput<'_> {
            let tz = FixedOffset::east_opt(19800).unwrap();
            ExtractionInput { text, reference: tz.with_ymd_and_hms(2026, 12, 7, 10, 0, 0).unwrap() }
        }

        #[test]
        fn rejects_non_local_urls() {
            assert!(OllamaExtractor::new("http://example.com:11434/api/generate", "m").is_err());
            assert!(OllamaExtractor::new("https://localhost:11434/api/generate", "m").is_err());
            assert!(OllamaExtractor::new(DEFAULT_URL, "m").is_ok());
        }

        #[test]
        fn parses_and_validates_model_json() {
            let i = input("Deck kal tak bhej dunga");
            let raw = r#"{"promises":[
                {"text":"Send the deck","person":null,"due":"2026-12-08T17:00","confidence":0.9,"matched_phrase":"bhej dunga"},
                {"text":"Invented","person":"null","due":"garbage","confidence":0.9,"matched_phrase":"not in text"},
                {"text":"  ","confidence":1.0}
            ]}"#;
            let out = parse_model_output(raw, &i).unwrap();
            assert_eq!(out.len(), 2);
            let tz = *i.reference.offset();
            assert_eq!(out[0].due_at, Some(tz.with_ymd_and_hms(2026, 12, 8, 17, 0, 0).unwrap().timestamp()));
            assert_eq!(out[0].confidence, 0.9);
            assert_eq!(out[1].person, None);
            assert_eq!(out[1].due_at, None);
            assert_eq!(out[1].confidence, 0.45); // hallucinated phrase halves confidence
            assert!(parse_model_output("not json", &i).is_err());
        }    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn tz() -> FixedOffset {
        FixedOffset::east_opt(5 * 3600 + 1800).unwrap()
    }

    fn at(d: u32, h: u32, m: u32) -> i64 {
        tz().with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap().timestamp()
    }

    /// Monday 2026-12-07 10:00 IST.
    fn extract(text: &str) -> Vec<ExtractedPromise> {
        let reference = tz().with_ymd_and_hms(2026, 12, 7, 10, 0, 0).unwrap();
        RuleBasedExtractor.extract(&ExtractionInput { text, reference }).unwrap()
    }

    fn one(text: &str) -> ExtractedPromise {
        let mut v = extract(text);
        assert_eq!(v.len(), 1, "expected exactly one promise in {text:?}, got {v:?}");
        v.remove(0)
    }

    #[test]
    fn english_commitments() {
        let p = one("I'll send the revised proposal by Friday.");
        assert_eq!(p.text, "Send the revised proposal");
        assert_eq!(p.due_at, Some(at(11, 17, 0)));
        assert_eq!(p.matched_phrase, "I'll send");
        assert!(p.confidence >= 0.9);

        assert_eq!(one("Sure, I'll review the contract tomorrow morning").due_at, Some(at(8, 9, 0)));
        assert_eq!(one("Will send the numbers by EOD").due_at, Some(at(7, 17, 0)));
        assert_eq!(one("Will send the numbers by EOD").text, "Send the numbers");
        let p = one("I'll get back to you on the vendor payment by 3pm");
        assert_eq!(p.text, "Get back to you on the vendor payment");
        assert_eq!(p.due_at, Some(at(7, 15, 0)));
        assert_eq!(one("We will deliver the printed brochures by Wednesday").due_at, Some(at(9, 17, 0)));
        assert_eq!(one("I'll set up the meeting with Priya for Thursday").person.as_deref(), Some("Priya"));
    }

    #[test]
    fn hinglish_commitments() {
        let p = one("Deck ka final version kal tak bhej dunga");
        assert_eq!(p.text, "Deck ka final version bhej dunga");
        assert_eq!(p.due_at, Some(at(8, 17, 0)));
        assert_eq!(p.matched_phrase, "bhej dunga");

        let p = one("Haan, pricing sheet shaam tak share karta hu");
        assert_eq!(p.due_at, Some(at(7, 18, 0)));
        assert_eq!(p.matched_phrase, "share karta hu");

        let p = one("Call notes Yash ko kal subah bhejta hu");
        assert_eq!(p.person.as_deref(), Some("Yash"));
        assert_eq!(p.due_at, Some(at(8, 9, 0)));
        assert_eq!(p.text, "Call notes bhejta hu");

        assert_eq!(one("Report parso tak kar dunga").due_at, Some(at(9, 17, 0)));
        assert_eq!(one("contract legal ko forward karna hai").matched_phrase, "forward karna hai");
        assert_eq!(one("Monday ko budget sheet update kar dunga, promise").text, "Budget sheet update kar dunga");
        assert_eq!(one("aaj raat tak nipta dunga").due_at, Some(at(7, 20, 0)));
        assert_eq!(one("5 baje call karunga").due_at, Some(at(7, 17, 0)));
    }

    #[test]
    fn non_commitments_are_filtered() {
        for text in [
            "ok",
            "haha",
            "👍",
            "Can you share the pricing sheet?",
            "Kya tum invoice bhej doge?",
            "Invoice already bhej diya tha last week",
            "Btw I won't be able to join standup tomorrow",
            "Report nahi bhej paunga aaj",
            "The designer will send revised mockups on Monday",
            "Yash will send it tomorrow",
            "Let me know if you need anything",
            "10 min mein aata hu",
            "Please send the deck by Friday",
            "Client ne contract sign kar diya 🎉",
            "https://www.figma.com/file/abc123/Q1-roadmap",
            "Kal ka plan?",
            "on it",
            "will do",
        ] {
            assert!(extract(text).is_empty(), "should not extract from {text:?}: {:?}", extract(text));
        }
    }

    #[test]
    fn hedges_lower_confidence_below_threshold() {
        assert!(extract("I'll try to look at the API docs later").is_empty());
        assert!(extract("Shayad kal bhej dunga").is_empty());
    }

    #[test]
    fn deadline_rescues_terse_acknowledgements() {
        let p = one("on it, by 5pm");
        assert!(p.confidence >= MIN_CONFIDENCE, "{p:?}");
    }

    #[test]
    fn multiple_sentences_yield_multiple_promises() {
        let v = extract("Thanks for the call! I'll send the deck tomorrow. Also invoice kal tak bhej dunga.");
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn relative_dates_use_message_time_not_now() {
        let reference = tz().with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let v = RuleBasedExtractor
            .extract(&ExtractionInput { text: "kal tak bhej dunga report", reference })
            .unwrap();
        assert_eq!(v[0].due_at, Some(tz().with_ymd_and_hms(2026, 1, 6, 17, 0, 0).unwrap().timestamp()));
    }

    /// The interface is object-safe and swappable: a fake extractor plugs in unchanged.
    #[test]
    fn extractors_are_swappable_behind_the_trait() {
        struct Fake;
        impl PromiseExtractor for Fake {
            fn name(&self) -> &str {
                "fake"
            }
            fn extract(&self, _: &ExtractionInput<'_>) -> Result<Vec<ExtractedPromise>, ExtractError> {
                Err(ExtractError::Unavailable("offline".into()))
            }
        }
        let chain: SharedExtractor = Arc::new(FallbackExtractor::new(Fake, RuleBasedExtractor));
        assert_eq!(chain.name(), "fake");
        let reference = tz().with_ymd_and_hms(2026, 12, 7, 10, 0, 0).unwrap();
        let out = chain.extract(&ExtractionInput { text: "I'll call you at 5pm", reference }).unwrap();
        assert_eq!(out.len(), 1, "fallback must take over when the primary fails");
    }
}
