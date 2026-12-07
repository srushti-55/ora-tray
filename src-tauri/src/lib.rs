pub mod db;

use tauri::Manager;

// Template command, kept until the React UI is replaced.
#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            // Fail fast: if the encrypted DB cannot be opened (no SQLCipher, bad or missing
            // key), the app refuses to start instead of running without storage.
            let db = db::Db::init(app.handle())?;
            app.manage(db);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![greet])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
