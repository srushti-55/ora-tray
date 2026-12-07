//! Importers: WhatsApp chat exports (`.txt`) and emails (`.eml`) → messages → candidates.
//!
//! Pipeline: parse files into [`ImportedMessage`]s → run the active [`PromiseExtractor`] on
//! each (relative dates resolve against the *message's* timestamp) → dedupe → [`ImportReport`]
//! for the Review & Confirm UI. Nothing is written to the DB until the user confirms.
//!
//! The UI reads the user-picked files and sends their contents. The importer never opens
//! paths on the frontend's behalf, so no filesystem permission is exposed to the webview.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use mailparse::{DispositionType, MailHeaderMap, ParsedMail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};

use crate::db::{Db, NewPromise};
use crate::extractor::{ExtractError, ExtractionInput, ExtractorState, PromiseExtractor};

pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_FILES: usize = 1000;
const CONTEXT_CHARS: usize = 220;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// One user-picked file, as read by the UI.
#[derive(Debug, Clone, Deserialize)]
pub struct ImportFile {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Whatsapp,
    Email,
}

impl SourceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Whatsapp => "whatsapp",
            Self::Email => "email",
        }
    }
}

/// A single chat message or email, normalised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedMessage {
    pub kind: SourceKind,
    pub sender: String,
    /// The other party, when known: the other chat participant (1:1 chats) or the email's `To`.
    pub recipient: Option<String>,
    /// Unix seconds, UTC.
    pub sent_at: i64,
    pub subject: Option<String>,
    /// Plain text, with quoted replies/forwards already removed for emails.
    pub body: String,
    /// "whatsapp_chat.txt:4" / "03_reply_thread.eml".
    pub source_ref: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Candidate {
    pub text: String,
    /// Recipient named in the message itself ("to Yash", "Yash ko"). The UI otherwise derives
    /// one from `sender` / `recipient` and the "You are" choice.
    pub person: Option<String>,
    pub due_at: Option<i64>,
    pub confidence: f32,
    pub matched_phrase: String,
    pub sender: String,
    pub recipient: Option<String>,
    pub sent_at: i64,
    /// Provenance stored with the promise, e.g. "import:whatsapp/rules".
    pub source: String,
    pub source_ref: String,
    /// Original message snippet, so the user can judge the extraction.
    pub context: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImportReport {
    pub extractor: String,
    pub files: usize,
    pub messages_scanned: usize,
    pub skipped: Vec<Skipped>,
    /// Everyone who sent a scanned message, most active first (feeds the "You are" picker).
    pub senders: Vec<String>,
    pub candidates: Vec<Candidate>,
    pub duplicates_removed: usize,
}

// ---------------------------------------------------------------------------
// WhatsApp
// ---------------------------------------------------------------------------

// Android: "07/12/2026, 09:15 - Aarav: msg"   iOS: "[07/12/26, 9:15:02 PM] Aarav: msg"
static RE_WA_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[?(\d{1,2})[/.-](\d{1,2})[/.-](\d{2,4}),?\s+(\d{1,2})[:.](\d{2})(?:[:.](\d{2}))?(?:\s*([AaPp])\.?\s*[Mm]\.?)?\]?\s*(?:-\s+)?(.*)$",
    )
    .expect("valid regex")
});

/// Exported placeholders and system notices that are never someone's words.
const WA_NOISE: &[&str] = &[
    "<media omitted>",
    "image omitted",
    "video omitted",
    "audio omitted",
    "sticker omitted",
    "gif omitted",
    "document omitted",
    "contact card omitted",
    "this message was deleted",
    "you deleted this message",
    "missed voice call",
    "missed video call",
    "null",
];

struct RawWaLine {
    a: u32,
    b: u32,
    year: i32,
    hour: u32,
    minute: u32,
    second: u32,
    pm: Option<bool>,
    rest: String,
    line_no: usize,
}

/// Parse a WhatsApp export. Times are local wall-clock times in `tz`. Day/month order is
/// detected (any first field > 12 ⇒ DD/MM; any second field > 12 ⇒ MM/DD; default DD/MM).
pub fn parse_whatsapp<Tz: TimeZone>(content: &str, file_name: &str, tz: &Tz) -> Vec<ImportedMessage> {
    let mut raw: Vec<RawWaLine> = Vec::new();
    for (i, line) in content.lines().enumerate() {
        let line = strip_invisible(line);
        if let Some(c) = RE_WA_LINE.captures(&line) {
            let num = |k: usize| c.get(k).and_then(|g| g.as_str().parse::<u32>().ok());
            let year = c[3].parse::<i32>().unwrap_or(0);
            raw.push(RawWaLine {
                a: num(1).unwrap_or(0),
                b: num(2).unwrap_or(0),
                year: if year < 100 { 2000 + year } else { year },
                hour: num(4).unwrap_or(0),
                minute: num(5).unwrap_or(0),
                second: num(6).unwrap_or(0),
                pm: c.get(7).map(|g| g.as_str().eq_ignore_ascii_case("p")),
                rest: c[8].to_owned(),
                line_no: i + 1,
            });
        } else if let Some(last) = raw.last_mut() {
            // Multi-line message: continuation of the previous one.
            last.rest.push('\n');
            last.rest.push_str(&line);
        }
    }

    let month_first = !raw.iter().any(|r| r.a > 12) && raw.iter().any(|r| r.b > 12);

    let mut messages: Vec<ImportedMessage> = raw
        .into_iter()
        .filter_map(|r| {
            // "Sender: text". Lines without ": " are system notices (encryption banner, joins).
            let (sender, body) = r.rest.split_once(": ")?;
            let body = body.trim().trim_end_matches("<This message was edited>").trim();
            if body.is_empty() || WA_NOISE.contains(&body.to_lowercase().as_str()) {
                return None;
            }
            let (day, month) = if month_first { (r.b, r.a) } else { (r.a, r.b) };
            let hour = match r.pm {
                Some(true) if r.hour < 12 => r.hour + 12,
                Some(false) if r.hour == 12 => 0,
                _ => r.hour,
            };
            let naive = NaiveDateTime::new(
                NaiveDate::from_ymd_opt(r.year, month, day)?,
                NaiveTime::from_hms_opt(hour, r.minute, r.second)?,
            );
            let sent_at = tz.from_local_datetime(&naive).earliest()?.timestamp();
            Some(ImportedMessage {
                kind: SourceKind::Whatsapp,
                sender: sender.trim().to_owned(),
                recipient: None,
                sent_at,
                subject: None,
                body: body.to_owned(),
                source_ref: format!("{file_name}:{}", r.line_no),
            })
        })
        .collect();

    // In a 1:1 chat, each message is addressed to the other participant.
    let participants: Vec<String> = {
        let mut seen = Vec::new();
        for m in &messages {
            if !seen.contains(&m.sender) {
                seen.push(m.sender.clone());
            }
        }
        seen
    };
    if participants.len() == 2 {
        for m in &mut messages {
            m.recipient = participants.iter().find(|p| **p != m.sender).cloned();
        }
    }
    messages
}

fn strip_invisible(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\u{200e}' | '\u{200f}' | '\u{feff}'))
        .map(|c| if c == '\u{202f}' || c == '\u{a0}' { ' ' } else { c })
        .collect()
}

// ---------------------------------------------------------------------------
// Email
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEmail {
    pub from: String,
    pub to: Option<String>,
    pub subject: String,
    /// Unix seconds, from the `Date` header.
    pub date: Option<i64>,
    /// Plain-text body with quoted replies, forwards and signature removed.
    pub body: String,
    /// Why this email should not be scanned (newsletter, OTP, no-reply…), if so.
    pub skip_reason: Option<&'static str>,
}

static RE_OTP_SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:otp|one[-\s]time\s+(?:pass(?:word|code)|code)|verification\s+code|security\s+code|login\s+code)\b")
        .expect("valid regex")
});
static RE_NOREPLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:no-?reply|do-?not-?reply|mailer-daemon|notifications?@)").expect("valid regex")
});
static RE_ON_WROTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^on\s.+\bwrote:\s*$").expect("valid regex"));
static RE_SEPARATOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:-{2,}\s*(?:original\s+message|forwarded\s+message)\s*-{2,}|_{8,}|begin\s+forwarded\s+message:)")
        .expect("valid regex")
});
static RE_HTML_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").expect("valid regex"));

pub fn parse_eml(raw: &[u8]) -> Result<ParsedEmail, mailparse::MailParseError> {
    let mail = mailparse::parse_mail(raw)?;
    let headers = &mail.headers;
    let first = |name: &str| headers.get_first_value(name).filter(|v| !v.trim().is_empty());

    let from = first("From").map(|v| display_name(&v)).unwrap_or_else(|| "Unknown sender".into());
    let from_raw = first("From").unwrap_or_default();
    let to = first("To").map(|v| display_name(&v));
    let subject = first("Subject").unwrap_or_default();
    let date = first("Date").and_then(|d| mailparse::dateparse(&d).ok());

    let skip_reason = if first("List-Unsubscribe").is_some() || first("List-Id").is_some() {
        Some("newsletter / mailing list")
    } else if first("Precedence").is_some_and(|p| matches!(p.trim().to_lowercase().as_str(), "bulk" | "list" | "junk")) {
        Some("bulk mail")
    } else if first("Auto-Submitted").is_some_and(|a| !a.trim().eq_ignore_ascii_case("no")) {
        Some("automated message")
    } else if RE_OTP_SUBJECT.is_match(&subject) {
        Some("one-time code")
    } else if RE_NOREPLY.is_match(&from_raw) {
        Some("no-reply sender")
    } else {
        None
    };

    let body = plain_text_body(&mail).map(|b| strip_quoted(&b)).unwrap_or_default();
    Ok(ParsedEmail { from, to, subject, date, body, skip_reason })
}

/// "Aarav Mehta <aarav@acme.dev>" → "Aarav Mehta"; bare address → the address.
fn display_name(header: &str) -> String {
    match mailparse::addrparse(header).ok().and_then(|l| l.first().cloned()) {
        Some(mailparse::MailAddr::Single(s)) => s.display_name.filter(|n| !n.trim().is_empty()).unwrap_or(s.addr),
        Some(mailparse::MailAddr::Group(g)) => g.group_name,
        None => header.trim().to_owned(),
    }
}

/// Prefer the first `text/plain` part (depth-first). Fall back to tag-stripped HTML.
fn plain_text_body(mail: &ParsedMail<'_>) -> Option<String> {
    fn walk(m: &ParsedMail<'_>, plain: &mut Option<String>, html: &mut Option<String>) {
        if m.get_content_disposition().disposition == DispositionType::Attachment {
            return;
        }
        if m.subparts.is_empty() {
            let mime = m.ctype.mimetype.to_lowercase();
            if mime == "text/plain" && plain.is_none() {
                *plain = m.get_body().ok();
            } else if mime == "text/html" && html.is_none() {
                *html = m.get_body().ok();
            }
        } else {
            for p in &m.subparts {
                walk(p, plain, html);
            }
        }
    }
    let (mut plain, mut html) = (None, None);
    walk(mail, &mut plain, &mut html);
    plain.or_else(|| html.map(|h| html_to_text(&h)))
}

fn html_to_text(html: &str) -> String {
    let with_breaks = html.replace("</p>", "\n").replace("<br>", "\n").replace("<br/>", "\n").replace("<br />", "\n");
    RE_HTML_TAG
        .replace_all(&with_breaks, "")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
}

/// Remove quoted history so a reply or forward never re-extracts the promises it quotes:
/// `>` lines, everything from an "On … wrote:" header (one or two lines), Outlook
/// "-----Original Message-----" / "From: … Sent: …" blocks, forwarded-message separators,
/// and the "-- " signature.
pub fn strip_quoted(body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut out: Vec<&str> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with('>') {
            continue;
        }
        let next = lines.get(i + 1).map_or("", |l| l.trim());
        let two_line_on_wrote = t.to_lowercase().starts_with("on ")
            && next.to_lowercase().ends_with("wrote:")
            && t.len() + next.len() < 300;
        let outlook_header = t.starts_with("From:")
            && i > 0
            && lines[i - 1].trim().is_empty()
            && (next.starts_with("Sent:") || next.starts_with("Date:"));
        if RE_ON_WROTE.is_match(t) || two_line_on_wrote || RE_SEPARATOR.is_match(t) || outlook_header || *line == "-- " {
            break;
        }
        out.push(line);
    }
    out.join("\n").trim().to_owned()
}

/// Read every `.eml` file in a directory (non-recursive), sorted by name.
pub fn read_eml_dir(dir: &Path) -> std::io::Result<Vec<ImportFile>> {
    let mut paths: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("eml")))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let bytes = std::fs::read(&p)?;
            Ok(ImportFile {
                name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                content: String::from_utf8_lossy(&bytes).into_owned(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

/// Parse every file, run the extractor, dedupe. Pure apart from the extractor call.
pub fn build_report<Tz: TimeZone>(
    files: &[ImportFile],
    extractor: &dyn PromiseExtractor,
    tz: &Tz,
    now: i64,
) -> Result<ImportReport, ExtractError> {
    let mut messages = Vec::new();
    let mut skipped = Vec::new();

    for f in files {
        let lower = f.name.to_lowercase();
        if lower.ends_with(".txt") {
            let parsed = parse_whatsapp(&f.content, &f.name, tz);
            if parsed.is_empty() {
                skipped.push(Skipped { name: f.name.clone(), reason: "no WhatsApp messages found".into() });
            }
            messages.extend(parsed);
        } else if lower.ends_with(".eml") {
            match parse_eml(f.content.as_bytes()) {
                Ok(email) => match email.skip_reason {
                    Some(reason) => skipped.push(Skipped { name: f.name.clone(), reason: reason.into() }),
                    None => messages.push(ImportedMessage {
                        kind: SourceKind::Email,
                        sender: email.from,
                        recipient: email.to,
                        sent_at: email.date.unwrap_or(now),
                        subject: Some(email.subject),
                        body: email.body,
                        source_ref: f.name.clone(),
                    }),
                },
                Err(e) => skipped.push(Skipped { name: f.name.clone(), reason: format!("unreadable email: {e}") }),
            }
        } else {
            skipped.push(Skipped { name: f.name.clone(), reason: "unsupported file type (use .txt or .eml)".into() });
        }
    }

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut duplicates_removed = 0;
    for m in &messages {
        let Some(reference) = tz.timestamp_opt(m.sent_at, 0).single().map(|d| d.fixed_offset()) else {
            continue;
        };
        for p in extractor.extract(&ExtractionInput { text: &m.body, reference })? {
            // Same promise twice (e.g. re-sent or pasted again) → keep the first.
            let key = (normalize(&p.text), p.due_at);
            if !seen.insert(key) {
                duplicates_removed += 1;
                continue;
            }
            candidates.push(Candidate {
                text: p.text,
                person: p.person,
                due_at: p.due_at,
                confidence: p.confidence,
                matched_phrase: p.matched_phrase,
                sender: m.sender.clone(),
                recipient: m.recipient.clone(),
                sent_at: m.sent_at,
                source: format!("import:{}/{}", m.kind.as_str(), extractor.name()),
                source_ref: m.source_ref.clone(),
                context: snippet(m.subject.as_deref(), &m.body),
            });
        }
    }

    Ok(ImportReport {
        extractor: extractor.name().to_owned(),
        files: files.len(),
        messages_scanned: messages.len(),
        skipped,
        senders: senders_by_activity(&messages),
        candidates,
        duplicates_removed,
    })
}

fn normalize(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn snippet(subject: Option<&str>, body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = match subject {
        Some(s) if !s.is_empty() => format!("{s}: {flat}"),
        _ => flat,
    };
    if text.chars().count() > CONTEXT_CHARS {
        format!("{}…", text.chars().take(CONTEXT_CHARS).collect::<String>())
    } else {
        text
    }
}

fn senders_by_activity(messages: &[ImportedMessage]) -> Vec<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for m in messages {
        match counts.iter_mut().find(|(s, _)| *s == m.sender) {
            Some((_, n)) => *n += 1,
            None => counts.push((m.sender.clone(), 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts.into_iter().map(|(s, _)| s).collect()
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// Scan picked files and return candidates for review. Nothing is saved.
#[tauri::command]
pub async fn import_preview(
    extractor: State<'_, ExtractorState>,
    files: Vec<ImportFile>,
) -> Result<ImportReport, String> {
    if files.is_empty() {
        return Err("Pick a WhatsApp export (.txt) or some emails (.eml).".into());
    }
    if files.len() > MAX_FILES {
        return Err(format!("Too many files (max {MAX_FILES})."));
    }
    let total: usize = files.iter().map(|f| f.content.len()).sum();
    if let Some(big) = files.iter().find(|f| f.content.len() > MAX_FILE_BYTES) {
        return Err(format!("{} is larger than {} MB.", big.name, MAX_FILE_BYTES / 1024 / 1024));
    }
    if total > MAX_TOTAL_BYTES {
        return Err(format!("Selection is larger than {} MB.", MAX_TOTAL_BYTES / 1024 / 1024));
    }

    // Extraction may call a local model: keep it off the async workers and the UI thread.
    let extractor = extractor.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        build_report(&files, extractor.as_ref(), &chrono::Local, chrono::Utc::now().timestamp())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConfirmItem {
    pub text: String,
    pub person: Option<String>,
    pub due_at: Option<i64>,
    pub source: String,
}

/// Save the reviewed (and possibly edited) candidates in one transaction.
#[tauri::command]
pub fn import_confirm(app: AppHandle, db: State<'_, Db>, items: Vec<ConfirmItem>) -> Result<usize, String> {
    let mut batch = Vec::with_capacity(items.len());
    for item in items {
        let text = item.text.trim();
        if text.is_empty() {
            return Err("Every selected promise needs some text.".into());
        }
        if text.chars().count() > crate::parser::MAX_INPUT_CHARS {
            return Err(format!("\"{}…\" is too long.", text.chars().take(30).collect::<String>()));
        }
        // Provenance is ours to define: only accept import sources, bounded in length.
        let source = if item.source.starts_with("import:") && item.source.len() <= 64 {
            item.source
        } else {
            "import".to_owned()
        };
        batch.push(NewPromise {
            text: text.to_owned(),
            person: item.person.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()),
            due_at: item.due_at,
            source,
        });
    }
    let saved = db.create_promises(batch).map_err(|e| e.to_string())?;
    crate::tray::promises_changed(&app);
    Ok(saved.len())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extractor::RuleBasedExtractor;
    use chrono::FixedOffset;

    fn ist() -> FixedOffset {
        FixedOffset::east_opt(5 * 3600 + 1800).unwrap()
    }

    fn ts(d: u32, h: u32, m: u32) -> i64 {
        ist().with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap().timestamp()
    }

    fn test_data(rel: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("test-data").join(rel)
    }

    // ---- WhatsApp -----------------------------------------------------------

    #[test]
    fn whatsapp_android_format() {
        let chat = "07/12/2026, 09:02 - Messages and calls are end-to-end encrypted.\n\
                    07/12/2026, 09:15 - Aarav: Deck kal tak bhej dunga\n\
                    07/12/2026, 09:16 - Yash: <Media omitted>\n\
                    07/12/2026, 19:10 - Yash: Recap:\n- slides\n- budget\n";
        let msgs = parse_whatsapp(chat, "chat.txt", &ist());
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].sender, "Aarav");
        assert_eq!(msgs[0].sent_at, ts(7, 9, 15));
        assert_eq!(msgs[0].recipient.as_deref(), Some("Yash"));
        assert_eq!(msgs[0].source_ref, "chat.txt:2");
        assert_eq!(msgs[1].body, "Recap:\n- slides\n- budget");
    }

    #[test]
    fn whatsapp_ios_format_with_seconds_ampm_and_invisible_marks() {
        let chat = "[07/12/26, 9:15:02\u{202f}PM] Aarav: I'll call you at 5pm\n\
                    \u{200e}[07/12/26, 9:16:10\u{202f}PM] Yash: \u{200e}image omitted\n\
                    [08/12/26, 12:05:00 AM] Yash: ok";
        let msgs = parse_whatsapp(chat, "ios.txt", &ist());
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].sent_at, ts(7, 21, 15) + 2);
        assert_eq!(msgs[1].sent_at, ts(8, 0, 5));
    }

    #[test]
    fn whatsapp_us_month_first_is_detected() {
        let chat = "12/25/2026, 10:00 - Aarav: Will send gifts by EOD\n12/26/2026, 10:00 - Yash: thanks";
        let msgs = parse_whatsapp(chat, "us.txt", &ist());
        assert_eq!(msgs[0].sent_at, ts(25, 10, 0));
    }

    // ---- Email --------------------------------------------------------------

    #[test]
    fn email_headers_and_body() {
        let raw = std::fs::read(test_data("emails/01_proposal_followup.eml")).unwrap();
        let e = parse_eml(&raw).unwrap();
        assert_eq!(e.from, "Aarav Mehta");
        assert_eq!(e.to.as_deref(), Some("Neha Kapoor"));
        assert_eq!(e.subject, "Re: Proposal for Q1 rollout");
        assert_eq!(e.date, Some(ts(7, 11, 20)));
        assert!(e.body.contains("I'll send the revised proposal by Friday."));
        assert!(!e.body.contains("Best,\nAarav\n"));
        assert_eq!(e.skip_reason, None);
    }

    #[test]
    fn quoted_replies_are_stripped() {
        let gmail = "Sure, I'll review it.\n\nOn Mon, 7 Dec 2026 at 10:02, Aarav <a@b.c> wrote:\n> I'll share the deck.";
        assert_eq!(strip_quoted(gmail), "Sure, I'll review it.");

        let wrapped = "Done.\n\nOn Mon, 7 Dec 2026 at 10:02, Aarav Mehta <aarav@acme.dev>\nwrote:\n> old";
        assert_eq!(strip_quoted(wrapped), "Done.");

        let outlook = "Will do.\n\n-----Original Message-----\nFrom: X\nSent: Monday\n\nI'll book it.";
        assert_eq!(strip_quoted(outlook), "Will do.");

        let outlook_no_banner = "Ok.\n\nFrom: Aarav Mehta\nSent: Monday, December 7\nSubject: x\n\nI'll book it.";
        assert_eq!(strip_quoted(outlook_no_banner), "Ok.");

        let fwd = "FYI\n\n---------- Forwarded message ---------\nFrom: A\n\nI'll send it.";
        assert_eq!(strip_quoted(fwd), "FYI");

        let sig = "I'll send it.\n-- \nAarav | I'll always reply";
        assert_eq!(strip_quoted(sig), "I'll send it.");
    }

    #[test]
    fn multipart_prefers_plain_and_decodes_quoted_printable() {
        let e = parse_eml(&std::fs::read(test_data("emails/11_multipart.eml")).unwrap()).unwrap();
        assert!(e.body.contains("I will get back to you on pricing by Monday."));
        assert!(!e.body.contains("<p>"));

        let e = parse_eml(&std::fs::read(test_data("emails/12_quoted_printable.eml")).unwrap()).unwrap();
        assert_eq!(e.subject, "Print run — café menus");
        assert!(e.body.contains("The café menus look great. I'll call you at 5pm to finalise the print run."));
    }

    #[test]
    fn newsletters_otps_and_noreply_are_skipped() {
        let reason = |f: &str| parse_eml(&std::fs::read(test_data(f)).unwrap()).unwrap().skip_reason;
        assert_eq!(reason("emails/06_newsletter.eml"), Some("newsletter / mailing list"));
        assert_eq!(reason("emails/07_otp.eml"), Some("one-time code"));
        assert_eq!(reason("emails/03_reply_thread.eml"), None);
    }

    // ---- End to end on test-data/ --------------------------------------------

    fn report(files: Vec<ImportFile>) -> ImportReport {
        build_report(&files, &RuleBasedExtractor, &ist(), ts(9, 12, 0)).unwrap()
    }

    #[test]
    fn whatsapp_test_chat_end_to_end() {
        let content = std::fs::read_to_string(test_data("whatsapp_chat.txt")).unwrap();
        let r = report(vec![ImportFile { name: "whatsapp_chat.txt".into(), content }]);

        assert!(r.messages_scanned >= 40, "scanned {}", r.messages_scanned);
        assert_eq!(r.senders.len(), 2);
        let got: Vec<(&str, &str, Option<i64>)> = r
            .candidates
            .iter()
            .map(|c| (c.source_ref.as_str(), c.sender.as_str(), c.due_at))
            .collect();
        let want: Vec<(&str, &str, Option<i64>)> = vec![
            ("whatsapp_chat.txt:4", "Aarav", Some(ts(8, 17, 0))),   // kal tak bhej dunga
            ("whatsapp_chat.txt:7", "Aarav", Some(ts(7, 18, 0))),   // shaam tak share karta hu
            ("whatsapp_chat.txt:11", "Aarav", Some(ts(7, 17, 0))),  // Will review … by EOD
            ("whatsapp_chat.txt:15", "Yash", Some(ts(10, 17, 0))),  // I'll set up … for Thursday
            ("whatsapp_chat.txt:25", "Aarav", Some(ts(9, 17, 0))),  // parso tak kar dunga
            ("whatsapp_chat.txt:28", "Aarav", Some(ts(8, 9, 0))),   // kal subah bhejta hu
            ("whatsapp_chat.txt:33", "Aarav", Some(ts(8, 15, 0))),  // get back to you by 3pm
            ("whatsapp_chat.txt:37", "Aarav", Some(ts(8, 20, 0))),  // Will do the form tonight
            ("whatsapp_chat.txt:41", "Aarav", None),                // check kar lunga
            ("whatsapp_chat.txt:46", "Aarav", Some(ts(14, 17, 0))), // Monday ko … kar dunga
        ];
        assert_eq!(got, want);
        assert!(r.candidates.iter().all(|c| c.source == "import:whatsapp/rules"));
        assert_eq!(r.candidates[5].person.as_deref(), Some("Yash"));
        assert_eq!(r.candidates[0].recipient.as_deref(), Some("Yash"));
    }

    #[test]
    fn email_test_folder_end_to_end() {
        let files = read_eml_dir(&test_data("emails")).unwrap();
        assert_eq!(files.len(), 12);
        let r = report(files);

        let skipped: Vec<&str> = r.skipped.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(skipped, ["06_newsletter.eml", "07_otp.eml"]);
        assert_eq!(r.messages_scanned, 10);

        let got: Vec<(&str, Option<i64>)> =
            r.candidates.iter().map(|c| (c.source_ref.as_str(), c.due_at)).collect();
        assert_eq!(
            got,
            vec![
                ("01_proposal_followup.eml", Some(ts(11, 17, 0))),
                ("02_vendor_delivery.eml", Some(ts(9, 17, 0))),
                ("03_reply_thread.eml", Some(ts(8, 9, 0))), // only Yash's reply, not the quote
                ("05_outlook_reply.eml", Some(ts(10, 17, 0))), // not the quoted "book the venue"
                ("08_hinglish.eml", Some(ts(8, 17, 0))),
                ("11_multipart.eml", Some(ts(14, 17, 0))),
                ("12_quoted_printable.eml", Some(ts(8, 17, 0))),
            ]
        );
        // 04 forwards 01 verbatim: the forwarded block is stripped, so no duplicate appears.
        assert!(r.candidates.iter().all(|c| c.source_ref != "04_forwarded_duplicate.eml"));
        assert_eq!(r.candidates[0].recipient.as_deref(), Some("Neha Kapoor"));
        assert_eq!(r.candidates[0].source, "import:email/rules");
    }

    #[test]
    fn duplicate_promises_across_files_are_merged() {
        let chat = "07/12/2026, 09:15 - Aarav: I'll send the deck by Friday\n07/12/2026, 09:20 - Yash: ok";
        let r = report(vec![
            ImportFile { name: "a.txt".into(), content: chat.into() },
            ImportFile { name: "b.txt".into(), content: chat.into() },
        ]);
        assert_eq!(r.candidates.len(), 1);
        assert_eq!(r.duplicates_removed, 1);
    }

    #[test]
    fn unsupported_files_are_reported_not_fatal() {
        let r = report(vec![ImportFile { name: "photo.png".into(), content: "x".into() }]);
        assert_eq!(r.skipped.len(), 1);
        assert!(r.candidates.is_empty());
    }
}
