//! Reminders without polling.
//!
//! One Tokio task sleeps until exactly the next open promise falls due, or until
//! [`Notifier::wake`] is signalled (any add / done / snooze / edit, via
//! `tray::promises_changed`), whichever comes first. With nothing scheduled it waits on the
//! signal alone: no timer at all, 0% CPU.
//!
//! ```text
//!   loop {
//!     fire reminders for  watermark < due_at <= now ; watermark = now
//!     refresh tray tooltip (overdue count may have changed)
//!     select! { sleep_until(next_due_after(now)), wake.notified() }
//!   }
//! ```
//!
//! The watermark guarantees each due time fires once, even across wakes, and that promises
//! created already overdue (e.g. an import of last month's chat) don't cause a burst of
//! reminders. Long sleeps are capped at [`MAX_SLEEP`], so a laptop suspend or a wall-clock
//! change is corrected within the hour. That only applies while something is scheduled.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::Notify;

use crate::db::{Db, Promise, PromiseStatus};

/// Upper bound for a single sleep (see module docs).
pub const MAX_SLEEP: Duration = Duration::from_secs(60 * 60);
/// "Snooze 1 hour" from a notification.
pub const SNOOZE_SECS: i64 = 60 * 60;
/// If more than this many fall due at once, show a summary instead of a toast storm.
const MAX_INDIVIDUAL_TOASTS: usize = 3;
/// Wake slightly after the due second, so `due_at <= now` holds on wake.
const WAKE_SLACK: Duration = Duration::from_millis(50);

/// Handle stored in Tauri state; cloning the inner `Arc` is cheap.
pub struct Notifier {
    wake: Arc<Notify>,
}

impl Notifier {
    /// Re-plan now. Never lost: if the task is busy, the permit is stored for its next wait.
    pub fn wake(&self) {
        self.wake.notify_one();
    }
}

pub fn start<R: Runtime>(app: &AppHandle<R>) -> Notifier {
    let wake = Arc::new(Notify::new());
    let task_wake = wake.clone();
    let app = app.clone();
    tauri::async_runtime::spawn(async move { run(app, task_wake).await });
    Notifier { wake }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Time from now until Unix second `ts` (plus slack), capped at [`MAX_SLEEP`].
fn sleep_until(ts: i64) -> Duration {
    let target = UNIX_EPOCH + Duration::from_secs(ts.max(0) as u64);
    target
        .duration_since(SystemTime::now())
        .unwrap_or(Duration::ZERO)
        .saturating_add(WAKE_SLACK)
        .min(MAX_SLEEP)
}

async fn run<R: Runtime>(app: AppHandle<R>, wake: Arc<Notify>) {
    let mut watermark = now_secs();
    startup_summary(&app, watermark);

    loop {
        let now = now_secs();
        crate::tray::refresh_tooltip(&app);

        let (due, next) = match app.try_state::<Db>() {
            Some(db) => (
                db.due_between(watermark, now).unwrap_or_else(|e| {
                    eprintln!("[ora] reminder query failed: {e}");
                    Vec::new()
                }),
                db.next_due_after(now).ok().flatten(),
            ),
            None => (Vec::new(), None),
        };
        watermark = now;
        fire(&app, &due);

        match next {
            Some(ts) => {
                tokio::select! {
                    () = tokio::time::sleep(sleep_until(ts)) => {}
                    () = wake.notified() => {}
                }
            }
            // Nothing scheduled: block on the signal only. No timer, no wakeups.
            None => wake.notified().await,
        }
    }
}

fn fire<R: Runtime>(app: &AppHandle<R>, due: &[Promise]) {
    if due.len() > MAX_INDIVIDUAL_TOASTS {
        simple_notification(app, &format!("{} promises are due now", due.len()), "Open Ora to review them.");
        return;
    }
    for p in due {
        platform::show_reminder(app, p);
    }
}

/// At launch, mention overdue promises once (no per-item toasts for old items).
fn startup_summary<R: Runtime>(app: &AppHandle<R>, now: i64) {
    let Some(db) = app.try_state::<Db>() else { return };
    if let Ok((_, overdue)) = db.count_open(now) {
        if overdue > 0 {
            let s = if overdue == 1 { "" } else { "s" };
            simple_notification(app, &format!("{overdue} overdue promise{s}"), "Click the Ora tray icon to catch up.");
        }
    }
}

/// Plain notification (no buttons) via the cross-platform notification plugin.
fn simple_notification<R: Runtime>(app: &AppHandle<R>, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        eprintln!("[ora] notification failed: {e}");
    }
}

fn reminder_text(p: &Promise) -> (String, String) {
    let title = format!("⏰ {}", p.text);
    let when = p
        .due_at
        .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
        .map(|dt| dt.with_timezone(&chrono::Local).format("%a %H:%M").to_string());
    let body = match (&p.person, when) {
        (Some(person), Some(when)) => format!("Promised to {person} · due {when}"),
        (None, Some(when)) => format!("Due {when}"),
        (Some(person), None) => format!("Promised to {person}"),
        (None, None) => "Due now".to_owned(),
    };
    (title, body)
}

/// What the user clicked on a reminder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderAction {
    Done,
    Snooze,
    /// Clicked the notification body.
    Open,
    Dismissed,
}

impl ReminderAction {
    /// Accepts action ids ("done") and, for macOS which reports button labels, labels ("Done").
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_lowercase()) {
            Some(s) if s == "done" => Self::Done,
            Some(s) if s.starts_with("snooze") => Self::Snooze,
            None => Self::Open,
            Some(s) if s.is_empty() || s == "default" || s == "open" => Self::Open,
            Some(_) => Self::Dismissed,
        }
    }
}

/// Apply a notification action. Runs on whatever thread the OS calls back on.
pub fn handle_action<R: Runtime>(app: &AppHandle<R>, promise_id: &str, action: ReminderAction) {
    let Some(db) = app.try_state::<Db>() else { return };
    let changed = match action {
        ReminderAction::Done => db.set_status(promise_id, PromiseStatus::Done),
        ReminderAction::Snooze => db.snooze_by(promise_id, SNOOZE_SECS, now_secs()),
        ReminderAction::Open => {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || crate::windows::toggle_panel(&handle, None));
            return;
        }
        ReminderAction::Dismissed => return,
    };
    match changed {
        Ok(_) => crate::tray::promises_changed(app), // also wakes the notifier to re-plan
        Err(e) => eprintln!("[ora] reminder action failed: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Platform toasts with Done / Snooze buttons
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod platform {
    use super::*;
    use tauri_winrt_notification::{Duration as ToastDuration, Scenario, Sound, Toast};

    /// Windows toast with XML action buttons. In dev builds the app has no registered
    /// AppUserModelID, so we borrow PowerShell's (what tauri-plugin-notification does too).
    pub fn show_reminder<R: Runtime>(app: &AppHandle<R>, p: &Promise) {
        let (title, body) = reminder_text(p);
        let app_id = if cfg!(debug_assertions) {
            Toast::POWERSHELL_APP_ID.to_owned()
        } else {
            app.config().identifier.clone()
        };
        let handle = app.clone();
        let id = p.id.clone();
        // WinRT toasts are happiest on the UI (STA) thread.
        let _ = app.run_on_main_thread(move || {
            let callback_app = handle.clone();
            let result = Toast::new(&app_id)
                .title(&title)
                .text1(&body)
                .scenario(Scenario::Reminder)
                .duration(ToastDuration::Long)
                .sound(Some(Sound::Reminder))
                .add_button("Done", "done")
                .add_button("Snooze 1 hour", "snooze")
                .on_activated(move |action| {
                    handle_action(&callback_app, &id, ReminderAction::parse(action.as_deref()));
                    Ok(())
                })
                .show();
            if let Err(e) = result {
                eprintln!("[ora] toast failed: {e}");
            }
        });
    }
}

#[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
mod platform {
    use super::*;

    /// macOS (NSUserNotification) and Linux (freedesktop D-Bus) notifications with action
    /// buttons via notify-rust. `wait_for_action` blocks, so each reminder waits on its own
    /// parked thread (blocked in the OS, not spinning).
    pub fn show_reminder<R: Runtime>(app: &AppHandle<R>, p: &Promise) {
        let (title, body) = reminder_text(p);
        let app = app.clone();
        let id = p.id.clone();
        std::thread::spawn(move || {
            let mut n = notify_rust::Notification::new();
            n.summary(&title)
                .body(&body)
                .appname("Ora")
                .action("default", "Open")
                .action("done", "Done")
                .action("snooze", "Snooze 1 hour");
            match n.show() {
                Ok(handle) => handle.wait_for_action(|action| {
                    let action = if action == "__closed" { None } else { Some(action) };
                    let parsed = match action {
                        None => ReminderAction::Dismissed,
                        some => ReminderAction::parse(some),
                    };
                    handle_action(&app, &id, parsed);
                }),
                Err(e) => eprintln!("[ora] notification failed: {e}"),
            }
        });
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
mod platform {
    use super::*;
    pub fn show_reminder<R: Runtime>(app: &AppHandle<R>, p: &Promise) {
        let (title, body) = reminder_text(p);
        simple_notification(app, &title, &body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_parsing_accepts_ids_and_labels() {
        assert_eq!(ReminderAction::parse(Some("done")), ReminderAction::Done);
        assert_eq!(ReminderAction::parse(Some("Done")), ReminderAction::Done);
        assert_eq!(ReminderAction::parse(Some("snooze")), ReminderAction::Snooze);
        assert_eq!(ReminderAction::parse(Some("Snooze 1 hour")), ReminderAction::Snooze);
        assert_eq!(ReminderAction::parse(None), ReminderAction::Open);
        assert_eq!(ReminderAction::parse(Some("default")), ReminderAction::Open);
        assert_eq!(ReminderAction::parse(Some("something else")), ReminderAction::Dismissed);
    }

    #[test]
    fn sleep_is_exact_and_capped() {
        let now = now_secs();
        let d = sleep_until(now + 120);
        assert!(d > Duration::from_secs(118) && d <= Duration::from_secs(121), "{d:?}");
        assert_eq!(sleep_until(now + 10 * 3600), MAX_SLEEP);
        assert!(sleep_until(now - 100) <= WAKE_SLACK);
    }

    #[test]
    fn reminder_wording() {
        let p = Promise {
            id: "1".into(),
            text: "Send deck".into(),
            person: Some("Yash".into()),
            due_at: None,
            status: PromiseStatus::Open,
            source: "manual".into(),
            created_at: 0,
        };
        assert_eq!(reminder_text(&p), ("⏰ Send deck".into(), "Promised to Yash".into()));
    }

    /// The core guarantee: a waiting task is woken by `Notify` immediately, and a stored
    /// permit is not lost if the signal arrives before the task starts waiting.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn notify_preempts_a_long_sleep() {
        let wake = Arc::new(Notify::new());
        wake.notify_one(); // signal sent before anyone waits
        let woke_by_signal = tokio::select! {
            () = tokio::time::sleep(MAX_SLEEP) => false,
            () = wake.notified() => true,
        };
        assert!(woke_by_signal);
    }
}
