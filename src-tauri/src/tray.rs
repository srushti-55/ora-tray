//! System tray icon, its context menu, and the open-promise tooltip.

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::db::Db;
use crate::windows;

pub const TRAY_ID: &str = "ora";

/// Broadcast after any write so open windows re-fetch. Event-driven: the UI never polls.
pub const EVENT_PROMISES_CHANGED: &str = "ora://promises-changed";

pub fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "panel", "Show promises", true, None::<&str>)?;
    let capture = MenuItem::with_id(app, "capture", "Quick capture…", true, Some(crate::CAPTURE_SHORTCUT))?;
    let quit = MenuItem::with_id(app, "quit", "Quit Ora", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &capture, &PredefinedMenuItem::separator(app)?, &quit])?;

    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or_else(|| tauri::Error::AssetNotFound("default window icon".into()))?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("Ora")
        .menu(&menu)
        .show_menu_on_left_click(false) // left click = panel, right click = menu
        .on_menu_event(|app, event| match event.id().as_ref() {
            "panel" => windows::toggle_panel(app, None),
            "capture" => windows::toggle_capture(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                windows::toggle_panel(tray.app_handle(), Some(rect));
            }
        })
        .build(app)?;

    refresh_tooltip(app);
    Ok(())
}

/// Call after every write: updates the tooltip, tells open windows to re-fetch, wakes the
/// reminder task so it re-plans its single sleep, and publishes the new state to paired devices.
pub fn promises_changed<R: Runtime>(app: &AppHandle<R>) {
    refresh_tooltip(app);
    if let Some(syncer) = app.try_state::<crate::sync::Syncer>() {
        syncer.push_now(app);
    }
    if let Some(notifier) = app.try_state::<crate::notifier::Notifier>() {
        notifier.wake();
    }
    if let Err(e) = app.emit(EVENT_PROMISES_CHANGED, ()) {
        eprintln!("[ora] emit failed: {e}");
    }
}

/// Recompute the tray tooltip from the DB, e.g. "Ora: 4 open · 1 overdue".
pub fn refresh_tooltip<R: Runtime>(app: &AppHandle<R>) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let now = chrono::Utc::now().timestamp();
    let text = match app.try_state::<Db>().map(|db| db.count_open(now)) {
        Some(Ok(counts)) => tooltip_text(counts),
        _ => "Ora".to_owned(),
    };
    let _ = tray.set_tooltip(Some(text));
}

fn tooltip_text((open, overdue): (u32, u32)) -> String {
    match (open, overdue) {
        (0, _) => "Ora: no open promises".to_owned(),
        (1, 0) => "Ora: 1 open promise".to_owned(),
        (n, 0) => format!("Ora: {n} open promises"),
        (n, o) => format!("Ora: {n} open · {o} overdue"),
    }
}

#[cfg(test)]
mod tests {
    use super::tooltip_text;

    #[test]
    fn tooltip_wording() {
        assert_eq!(tooltip_text((0, 0)), "Ora: no open promises");
        assert_eq!(tooltip_text((1, 0)), "Ora: 1 open promise");
        assert_eq!(tooltip_text((4, 0)), "Ora: 4 open promises");
        assert_eq!(tooltip_text((4, 1)), "Ora: 4 open · 1 overdue");
    }
}
