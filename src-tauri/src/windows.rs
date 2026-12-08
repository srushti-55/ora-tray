//! The two popover windows: the tray panel and the spotlight-style quick-capture bar.
//!
//! Both are declared in `tauri.conf.json` with `"create": false` and built lazily the first
//! time they are needed. At boot there is no webview at all, only the Rust core and the tray
//! icon, which keeps idle RAM minimal.
//!
//! **Warm, then freed.** A hidden popover stays alive for [`KEEP_WARM`], so reopening it
//! straight away is instant. If it isn't reopened in that time it is destroyed, and once no
//! window is left WebView2 shuts its processes down. Measured: ~17 MB idle with no window vs
//! ~210 MB private / ~417 MB working set while one hidden webview was kept forever, which
//! broke the 200 MB idle budget. One one-shot timer per hide, cancelled by a generation
//! counter: no polling.
//!
//! Both auto-hide when they lose focus, like native menu-bar popovers.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalRect, Rect, Runtime, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

pub const PANEL: &str = "tray-panel";
pub const CAPTURE: &str = "quick-capture";
pub const IMPORT: &str = "import";
pub const SYNC: &str = "sync";

/// Emitted to a window each time it is shown, so the UI can refresh and focus its input.
pub const EVENT_SHOWN: &str = "ora://window-shown";

/// Gap between the tray icon / screen edge and the panel, in physical pixels.
const MARGIN: f64 = 8.0;

/// A click on the tray icon first blurs the open panel (which hides it), then delivers the
/// click. Without this guard the click would reopen the panel at once. Any toggle within
/// this window after a blur-hide is treated as "close".
const REOPEN_GUARD: Duration = Duration::from_millis(300);

/// How long a popover waits after `Focused(false)` before deciding the user really left
/// it (see the blur handler in `get_or_create`).
const BLUR_SETTLE: Duration = Duration::from_millis(80);

/// How long a hidden popover keeps its webview before it is destroyed to free memory.
pub const KEEP_WARM: Duration = Duration::from_secs(60);

/// Is this window still the one the user is interacting with?
///
/// Windows: the OS foreground window is the ground truth, and it stays our top-level
/// window while focus merely moves into the WebView2 child.
#[cfg(windows)]
fn owns_foreground<R: Runtime>(w: &WebviewWindow<R>) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let Ok(ours) = w.hwnd() else { return false };
    // SAFETY: GetForegroundWindow has no preconditions; we only compare the handle value.
    let fg = unsafe { GetForegroundWindow() };
    std::ptr::eq(fg, ours.0)
}

#[cfg(not(windows))]
fn owns_foreground<R: Runtime>(w: &WebviewWindow<R>) -> bool {
    w.is_focused().unwrap_or(false)
}

#[derive(Default)]
pub struct WindowState {
    blur_hidden_at: Mutex<HashMap<String, Instant>>,
    /// Bumped on every show and every hide. A pending destroy only fires if nothing happened
    /// to the window since it was armed.
    generation: Mutex<HashMap<String, u64>>,
}

impl WindowState {
    fn bump(&self, label: &str) -> u64 {
        let Ok(mut m) = self.generation.lock() else { return 0 };
        let g = m.entry(label.to_owned()).or_insert(0);
        *g = g.wrapping_add(1);
        *g
    }

    fn is_current(&self, label: &str, generation: u64) -> bool {
        self.generation
            .lock()
            .ok()
            .and_then(|m| m.get(label).copied())
            .is_some_and(|g| g == generation)
    }

    fn mark_blur_hidden(&self, label: &str) {
        if let Ok(mut m) = self.blur_hidden_at.lock() {
            m.insert(label.to_owned(), Instant::now());
        }
    }

    fn just_blur_hidden(&self, label: &str) -> bool {
        self.blur_hidden_at
            .lock()
            .ok()
            .and_then(|m| m.get(label).copied())
            .is_some_and(|t| t.elapsed() < REOPEN_GUARD)
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Tray left-click: toggle the panel next to the tray icon. `tray_rect` is the icon's
/// bounds. If `None` (e.g. opened from the menu), the icon's current rect is looked up.
pub fn toggle_panel<R: Runtime>(app: &AppHandle<R>, tray_rect: Option<Rect>) {
    let rect = tray_rect.or_else(|| {
        app.tray_by_id(crate::tray::TRAY_ID)
            .and_then(|t| t.rect().ok().flatten())
    });
    report(toggle(app, PANEL, |w| match rect {
        Some(r) => place_near_tray(w, r),
        None => place_spotlight(w, 0.5),
    }));
}

/// Global shortcut: toggle the quick-capture bar on the screen under the cursor.
pub fn toggle_capture<R: Runtime>(app: &AppHandle<R>) {
    report(toggle(app, CAPTURE, |w| place_spotlight(w, 0.28)));
}

/// Open (or focus) the Import / Review window, centred.
pub fn show_import<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    show_regular(app, IMPORT)
}

/// Open (or focus) the device-sync settings window, centred.
pub fn show_sync<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    show_regular(app, SYNC)
}

/// A normal (non-popover) window: hides the panel, then shows this one centred. Destroyed on
/// close, which frees its webview.
fn show_regular<R: Runtime>(app: &AppHandle<R>, label: &str) -> tauri::Result<()> {
    if let Some(panel) = app.get_webview_window(PANEL) {
        panel.hide()?;
        free_later(app, &panel);
    }
    let w = get_or_create(app, label)?;
    if !w.is_visible()? {
        w.center()?;
    }
    w.unminimize()?;
    reveal(app, &w)
}

fn is_popover(label: &str) -> bool {
    label == PANEL || label == CAPTURE
}

/// Show (never toggle) the quick-capture bar, e.g. from the panel's "+" button.
pub fn show_capture<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let w = get_or_create(app, CAPTURE)?;
    if let Some(panel) = app.get_webview_window(PANEL) {
        panel.hide()?;
        free_later(app, &panel);
    }
    place_spotlight(&w, 0.28)?;
    reveal(app, &w)
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

fn report(result: tauri::Result<()>) {
    if let Err(e) = result {
        eprintln!("[ora] window error: {e}");
    }
}

fn toggle<R: Runtime>(
    app: &AppHandle<R>,
    label: &str,
    place: impl FnOnce(&WebviewWindow<R>) -> tauri::Result<()>,
) -> tauri::Result<()> {
    let w = get_or_create(app, label)?;
    if w.is_visible()? {
        w.hide()?;
        free_later(app, &w);
        return Ok(());
    }
    if app.state::<WindowState>().just_blur_hidden(label) {
        return Ok(()); // the user clicked the tray icon to close the panel
    }
    place(&w)?;
    reveal(app, &w)
}

fn reveal<R: Runtime>(app: &AppHandle<R>, w: &WebviewWindow<R>) -> tauri::Result<()> {
    app.state::<WindowState>().bump(w.label()); // cancels a pending destroy
    w.show()?;
    w.set_focus()?;
    app.emit_to(w.label(), EVENT_SHOWN, w.label())?; // payload = label, so listeners can filter
    if w.label() == PANEL {
        crate::tray::refresh_tooltip(app); // the overdue count may have changed since the last write
    }
    Ok(())
}

fn get_or_create<R: Runtime>(app: &AppHandle<R>, label: &str) -> tauri::Result<WebviewWindow<R>> {
    if let Some(w) = app.get_webview_window(label) {
        return Ok(w);
    }
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|c| c.label == label)
        .cloned()
        .ok_or(tauri::Error::WindowNotFound)?;
    let w = WebviewWindowBuilder::from_config(app, &config)?.build()?;

    if !is_popover(label) {
        // Regular window (Import, Sync): normal focus behaviour; closing destroys it and frees its
        // webview. The app keeps running (see `RunEvent::ExitRequested` in lib.rs).
        return Ok(w);
    }

    let handle = app.clone();
    let win = w.clone();
    w.on_window_event(move |event| match event {
        WindowEvent::Focused(false) => {
            // Don't hide on the raw event. When a window is first shown, its WebView2 child
            // takes keyboard focus from the native window, which arrives here as
            // `Focused(false)` although the user never left it. Hiding on that made the first
            // open flash for one frame and vanish. Wait for focus to settle (a single one-shot
            // timer, no polling), then hide only if this window really lost the foreground.
            let handle = handle.clone();
            let win = win.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(BLUR_SETTLE).await;
                if win.is_visible().unwrap_or(false) && !owns_foreground(&win) {
                    let _ = win.hide();
                    handle.state::<WindowState>().mark_blur_hidden(win.label());
                }
                // Also covers hides done by the UI itself (Enter / Escape call `hide()` from
                // JS, which arrives here as a focus loss): any hidden popover gets freed later.
                if !win.is_visible().unwrap_or(true) {
                    free_later(&handle, &win);
                }
            });
        }
        WindowEvent::CloseRequested { api, .. } => {
            // Alt+F4 & co. hide instead of destroying, so reopening soon is instant.
            api.prevent_close();
            let _ = win.hide();
            free_later(&handle, &win);
        }
        _ => {}
    });
    Ok(w)
}

/// Destroy a hidden popover after [`KEEP_WARM`] unless it is shown (or hidden again) first.
/// The next open rebuilds it from `tauri.conf.json` via `get_or_create`.
fn free_later<R: Runtime>(app: &AppHandle<R>, w: &WebviewWindow<R>) {
    let generation = app.state::<WindowState>().bump(w.label());
    let (app, w) = (app.clone(), w.clone());
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(KEEP_WARM).await;
        let still_hidden = !w.is_visible().unwrap_or(true);
        if still_hidden
            && app.state::<WindowState>().is_current(w.label(), generation)
            && let Err(e) = w.destroy()
        {
            eprintln!("[ora] could not free hidden window {}: {e}", w.label());
        }
    });
}

/// The usable area of the monitor containing `(x, y)` (excluding taskbar/menu bar).
fn work_area_at<R: Runtime>(w: &WebviewWindow<R>, x: f64, y: f64) -> tauri::Result<Option<PhysicalRect<i32, u32>>> {
    let monitor = match w.app_handle().monitor_from_point(x, y)? {
        Some(m) => Some(m),
        None => w.primary_monitor()?,
    };
    Ok(monitor.map(|m| *m.work_area()))
}

/// Anchor the panel to the tray icon: above it for a bottom taskbar (Windows),
/// below it for a top menu bar (macOS / most Linux), clamped to the screen.
fn place_near_tray<R: Runtime>(w: &WebviewWindow<R>, tray: Rect) -> tauri::Result<()> {
    let scale = w.scale_factor()?;
    let icon_pos: PhysicalPosition<f64> = tray.position.to_physical(scale);
    let icon_size: tauri::PhysicalSize<f64> = tray.size.to_physical(scale);
    let win = w.outer_size()?;
    let (ww, wh) = (f64::from(win.width), f64::from(win.height));

    let Some(area) = work_area_at(w, icon_pos.x, icon_pos.y)? else {
        return w.center();
    };
    let (ax, ay) = (f64::from(area.position.x), f64::from(area.position.y));
    let (aw, ah) = (f64::from(area.size.width), f64::from(area.size.height));

    let icon_center_x = icon_pos.x + icon_size.width / 2.0;
    let tray_at_top = icon_pos.y < ay + ah / 2.0;

    let x = (icon_center_x - ww / 2.0).clamp(ax + MARGIN, (ax + aw - ww - MARGIN).max(ax));
    let y = if tray_at_top {
        icon_pos.y + icon_size.height + MARGIN
    } else {
        icon_pos.y - wh - MARGIN
    }
    .clamp(ay + MARGIN, (ay + ah - wh - MARGIN).max(ay));

    w.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32))
}

/// Centre horizontally on the monitor under the cursor, `from_top` of the way down.
fn place_spotlight<R: Runtime>(w: &WebviewWindow<R>, from_top: f64) -> tauri::Result<()> {
    let cursor = w.app_handle().cursor_position()?;
    let Some(area) = work_area_at(w, cursor.x, cursor.y)? else {
        return w.center();
    };
    let win = w.outer_size()?;
    let x = area.position.x + (area.size.width.saturating_sub(win.width) / 2) as i32;
    let y = area.position.y
        + ((f64::from(area.size.height) * from_top) - f64::from(win.height) / 2.0).max(0.0) as i32;
    w.set_position(PhysicalPosition::new(x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_show_or_new_hide_cancels_a_pending_destroy() {
        let st = WindowState::default();
        let armed = st.bump(PANEL);
        assert!(st.is_current(PANEL, armed));
        st.bump(PANEL); // shown again (or re-hidden, which arms a newer timer)
        assert!(!st.is_current(PANEL, armed));
        // Labels are independent.
        let cap = st.bump(CAPTURE);
        st.bump(PANEL);
        assert!(st.is_current(CAPTURE, cap));
    }
}
