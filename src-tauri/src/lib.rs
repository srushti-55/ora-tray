pub mod commands;
pub mod db;
pub mod extractor;
pub mod importer;
pub mod notifier;
pub mod parser;
pub mod sync;
pub mod tray;
pub mod windows;

use tauri::{Manager, RunEvent};

/// Global shortcut that toggles the quick-capture bar from any app.
pub const CAPTURE_SHORTCUT: &str = "CommandOrControl+Shift+Space";

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    // Must be the first plugin. A second launch (e.g. clicking the Start-menu entry while
    // Ora is already in the tray) exits at once and opens the running copy's panel instead
    // of adding a second tray icon that fights over the hotkey.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
        windows::toggle_panel(app, None);
    }));
    builder
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            // Tray-only app: no Dock icon, no app menu on macOS.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // Fail fast: if the encrypted DB cannot be opened (no SQLCipher, bad or missing
            // key), the app refuses to start instead of running without storage.
            let db = db::Db::init(app.handle())?;
            app.manage(db);
            app.manage(windows::WindowState::default());
            // Rules by default; `ORA_EXTRACTOR=ollama` with `--features ollama` swaps in the LLM.
            app.manage(extractor::ExtractorState(extractor::from_env()));

            tray::build(app.handle())?;
            #[cfg(desktop)]
            register_capture_shortcut(app.handle())?;

            // Event-driven reminders: one task sleeping until the next due promise.
            let notifier = notifier::start(app.handle());
            app.manage(notifier);

            // Device sync, if this install was paired. Off the main thread; never blocks start.
            sync::start(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            parser::preview_quick_capture,
            parser::save_quick_capture,
            commands::list_open_promises,
            commands::set_promise_done,
            commands::snooze_promise,
            commands::open_quick_capture,
            commands::open_import,
            commands::open_sync,
            sync::sync_status,
            sync::sync_suggest_folders,
            sync::sync_create,
            sync::sync_join,
            sync::sync_now,
            sync::sync_pairing_code,
            sync::sync_leave,
            importer::import_preview,
            importer::import_confirm,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, event| {
            // Hiding or closing the last window must not quit a tray app; only "Quit Ora"
            // (exit code Some(0)) does.
            if let RunEvent::ExitRequested { code: None, api, .. } = event {
                api.prevent_exit();
            }
        });
}

#[cfg(desktop)]
fn register_capture_shortcut(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

    let shortcut: Shortcut = match CAPTURE_SHORTCUT.parse() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[ora] invalid shortcut {CAPTURE_SHORTCUT}: {e}");
            return Ok(());
        }
    };
    let target = shortcut;
    app.plugin(
        tauri_plugin_global_shortcut::Builder::new()
            .with_handler(move |app, pressed, event| {
                if *pressed == target && event.state() == ShortcutState::Pressed {
                    windows::toggle_capture(app);
                }
            })
            .build(),
    )?;
    // Another app may already own this combo. Don't refuse to start: the tray still works.
    if let Err(e) = app.global_shortcut().register(shortcut) {
        eprintln!("[ora] could not register {CAPTURE_SHORTCUT}: {e}");
    }
    Ok(())
}
