//! Thin Tauri commands for the tray panel. Logic lives in `db` / `parser`.
//! (Quick-capture commands live in `parser.rs`.)

use chrono::Local;
use tauri::{AppHandle, State};

use crate::db::{Db, Promise, PromisePatch, PromiseStatus};
use crate::parser::{SnoozeOption, snooze_target};
use crate::{tray, windows};

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
pub fn list_open_promises(db: State<'_, Db>) -> Result<Vec<Promise>, String> {
    db.list_promises(Some(PromiseStatus::Open)).map_err(err)
}

/// One-click Done toggle. `done = false` reopens (undo).
#[tauri::command]
pub fn set_promise_done(app: AppHandle, db: State<'_, Db>, id: String, done: bool) -> Result<(), String> {
    let status = if done { PromiseStatus::Done } else { PromiseStatus::Open };
    if !db.set_status(&id, status).map_err(err)? {
        return Err("That promise no longer exists.".into());
    }
    tray::promises_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn snooze_promise(
    app: AppHandle,
    db: State<'_, Db>,
    id: String,
    option: SnoozeOption,
) -> Result<Promise, String> {
    let until = snooze_target(option, &Local::now()).timestamp();
    let patch = PromisePatch {
        due_at: Some(Some(until)),
        status: Some(PromiseStatus::Open),
        ..Default::default()
    };
    let promise = db
        .update_promise(&id, patch)
        .map_err(err)?
        .ok_or("That promise no longer exists.")?;
    tray::promises_changed(&app);
    Ok(promise)
}

// Commands that may *create* a window must be `async`. A sync command runs on the main
// thread, and on Windows building a WebView2 there deadlocks (see the "Known issues" on
// `WebviewWindowBuilder::new`): the first click would hang and no window would appear.
// Async commands run on the Tokio pool, and window creation is marshalled to the event loop.

#[tauri::command]
pub async fn open_quick_capture(app: AppHandle) -> Result<(), String> {
    windows::show_capture(&app).map_err(err)
}

#[tauri::command]
pub async fn open_import(app: AppHandle) -> Result<(), String> {
    windows::show_import(&app).map_err(err)
}

#[tauri::command]
pub async fn open_sync(app: AppHandle) -> Result<(), String> {
    windows::show_sync(&app).map_err(err)
}
