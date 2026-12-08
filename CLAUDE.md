# Ora Tray: Engineering Standards

Ora Tray is an offline desktop tray app that tracks personal promises ("I'll send you the deck by Friday").
Stack: **Tauri v2** (Rust core in `src-tauri/`) + **React/TypeScript** UI (`src/`).

These rules are **non-negotiable**. Any change that breaks one needs an explicit, written justification in the PR.

---

## 1. Resource budget

| Metric | Budget | How we hold it |
|---|---|---|
| Idle RAM (all processes, incl. WebView) | **< 200 MB** | Tauri v2 (system WebView, no bundled Chromium). Main window is hidden and lazily created from the tray; no heavy JS libs. |
| Idle CPU | **~0 %** | **No busy-polling loops.** Nothing may wake up on a fixed interval "just to check". |

- Reminders are driven by **one** timer armed to `Db::get_next_due_timestamp()`. Re-arm it after every write that can change the next due time (insert / update / status change / delete). Never a `loop { sleep(1s); check() }`.
- Waiting work is event-driven: Tauri events, channels, `tokio::sync::Notify`, OS callbacks (global shortcut, tray click).
- No `setInterval` polling in the UI. Push state from Rust via events.
- Release profile stays `lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`.

## 2. Offline and encrypted storage

- **100 % offline.** The only network traffic allowed is to a **local** model endpoint (Ollama on `127.0.0.1`), and only behind the optional `ollama` cargo feature. Device sync goes through a user-chosen **shared folder** (Dropbox / OneDrive / Syncthing / USB); Ora never opens a socket for it. No telemetry, analytics, CDN fonts or remote assets. The CSP must not allow remote origins.
- Storage is a single local SQLite file, `ora_tray.db`, in Tauri's `app_data_dir()`.
- The database is **encrypted at rest** with SQLCipher via `rusqlite` with the `bundled-sqlcipher` feature. Never link a plain SQLite.
- All SQL lives in `src-tauri/src/db.rs`. Other modules call typed methods and never write SQL strings.
- Always use bound parameters (`params![]`). Never `format!` user data into SQL. The one exception is the `PRAGMA key` statement, which cannot be parameterized and holds only our own validated hex.

## 3. Key management

- The key is **32 bytes from a CSPRNG** (`rand` OS RNG), hex-encoded to 64 chars and applied as a raw key: `PRAGMA key = "x'<hex>'"`. A raw key skips PBKDF2, so startup stays fast.
- It is stored **only** in the OS keychain through the `keyring` crate: `service = "ora-tray"`, `user = "sqlcipher-key"`. Windows Credential Manager, macOS Keychain, Linux Secret Service.
  - It never goes to disk, config files, env vars, logs, IPC/events, error messages or the frontend.
- Every buffer that holds the key (raw bytes, hex string, the `PRAGMA` SQL) is wrapped in `zeroize::Zeroizing` and dropped **as soon as the DB is open**.
- **Fail fast on startup**:
  - If `PRAGMA cipher_version` returns nothing, the binary is not running SQLCipher. Abort.
  - If the key cannot unlock the file (the first read of `sqlite_master` fails), abort.
  - If the DB file exists but the keychain entry is missing, abort. **Never** quietly generate a new key over existing data.
  - If the stored key is not 64 hex chars, abort.
- Never `Debug`/`Display`/`log` a key. Error types must not carry key material.
- The **sync key** (`user = "sync-key"`) follows the same rules, with one documented exception: it is shown to the user as the pairing code, because that is how a second device gets it.
- Sync files are sealed with XChaCha20-Poly1305 and validated before merging. Never merge a file that failed authentication or validation.
- Every write in `db.rs` must stamp the HLC of each field it changes, and every delete must leave a tombstone. Otherwise sync silently loses or resurrects data.

## 4. Extraction is behind a trait

All promise detection (regex rules, `.eml` parsing, local LLM) implements one trait:

```rust
pub trait PromiseExtractor: Send + Sync {
    /// Stable identifier, also written to `promises.source` provenance (e.g. "rules", "ollama:llama3.2").
    fn name(&self) -> &str;
    /// Pure function of the input text and the reference time. No DB access, no UI access.
    fn extract(&self, input: &ExtractionInput) -> Result<Vec<ExtractedPromise>, ExtractError>;
}
```

- The UI and DB layers depend only on `dyn PromiseExtractor` (held as `Arc<dyn PromiseExtractor>` in Tauri state). Swapping rules for AI is a one-line change where state is built, with **zero** edits to commands, DB code or React.
- Extractors are **deterministic given their inputs**. "Now" is passed in through `ExtractionInput`, never read from the clock inside the extractor, so tests are reproducible.
- The deterministic rules extractor is the default and must always work with the network off. The AI extractor may fail; `FallbackExtractor` drops back to rules.
- Enable the LLM with `cargo run --features ollama` + `ORA_EXTRACTOR=ollama` (optionally `ORA_OLLAMA_MODEL`, `ORA_OLLAMA_URL`). Non-loopback URLs are refused.
- Imports never write to the DB directly. `import_preview` returns candidates; only `import_confirm` (after user review) saves them, in one transaction.
- Each extractor ships with table-driven unit tests over fixed inputs.

## 5. Code conventions

- Rust: `cargo fmt`, `cargo clippy -- -D warnings`, no `unwrap()`/`expect()` outside `main`/setup and tests. Return `Result` with typed errors (`thiserror` style). Map them to strings only at the Tauri command boundary.
- Timestamps are `i64` **Unix seconds, UTC**. Convert to local time only in the UI.
- IDs are random 128-bit hex strings, generated in Rust.
- A Tauri command that can **create a window** (anything reaching `windows::get_or_create`) must be `async fn`. On Windows a sync command runs on the main thread, and building a WebView2 there deadlocks: the window silently never appears (see "Known issues" on `WebviewWindowBuilder::new`).
- Never hide a popover directly on `WindowEvent::Focused(false)`. On Windows, WebView2 taking focus inside our own window also fires it, which made the first open flash and vanish. `windows.rs` waits `BLUR_SETTLE` and then checks the OS foreground window (`owns_foreground`).
- Tauri commands are thin. They validate input, call `db`/extractor, and emit events. Business logic lives in plain Rust modules with unit tests.
- Capabilities (`src-tauri/capabilities/`) grant the minimum permissions needed.

## 6. Layout

| Path | Role |
|---|---|
| `src-tauri/src/lib.rs` | App setup: DB (fail fast), tray, global shortcut, command registry, keep-alive on last window hide |
| `src-tauri/src/db.rs` | **All** SQL, key management, encryption checks |
| `src-tauri/src/parser.rs` | Quick-capture parser (pure `parse_capture(input, now)`) and its two commands |
| `src-tauri/src/commands.rs` | Thin panel commands (list / done / snooze / open capture) |
| `src-tauri/src/tray.rs` | Tray icon, menu, tooltip counts, `ora://promises-changed` broadcast |
| `src-tauri/src/windows.rs` | Lazy windows (`create: false` in `tauri.conf.json`), tray anchoring, popover auto-hide on blur; the Import window is a normal window, destroyed on close |
| `src-tauri/src/extractor.rs` | `PromiseExtractor` trait, `RuleBasedExtractor` (English + Hinglish), `FallbackExtractor`, `OllamaExtractor` (feature `ollama`) |
| `src-tauri/src/importer.rs` | WhatsApp `.txt` + `.eml` parsing (quoted-reply stripping, newsletter/OTP skip), dedupe, `import_preview` / `import_confirm` |
| `src-tauri/src/sync.rs` | Device sync: pairing code, sealed `<device_id>.orasync` files in a shared folder, HLC per-field LWW merge, OS file-watch (no polling), sync commands |
| `src-tauri/src/notifier.rs` | One Tokio task: `select!` on sleep-until-next-due vs `Notify`; native toasts with Done / Snooze 1 hour |
| `test-data/` | Realistic fixtures; `importer.rs` end-to-end tests assert exact results on them |
| `src/App.tsx` | One bundle; renders `TrayPanel`, `QuickCapture` or `ImportReview` by window label |
| `src/lib/api.ts` | The only place the UI calls `invoke` / `listen` |

- Windows are declared in `tauri.conf.json` with `"create": false, "visible": false` and built on first use. At boot there is **no webview**. A hidden popover stays warm for `KEEP_WARM` (60 s) and is then destroyed (`windows::free_later`). Keeping a hidden webview alive forever costs ~200 MB private and breaks the idle budget, so any new popover must go through `free_later` on every hide path.
- After every DB write, call `tray::promises_changed(&app)`. It refreshes the tooltip, emits the event the UI re-fetches on, **wakes the notifier** so it re-plans its single sleep, **and pushes this device's sync file**. Skipping it means a reminder fires at a stale time.

## 7. Commands

```bash
cd src-tauri && cargo check                 # fast compile check
cd src-tauri && cargo check --all-features  # include the optional `ollama` feature
cd src-tauri && cargo test                  # unit tests (DB tests use a throwaway key, never the keychain)
npm run tauri dev                           # run the app
```

### Build notes
- Needs Rust stable (MSVC toolchain on Windows) and the Visual Studio C++ build tools.
- `rusqlite` uses `bundled-sqlcipher-vendored-openssl`: SQLCipher **and** OpenSSL (its crypto provider) are compiled from source and linked statically. No system OpenSSL, no `OPENSSL_DIR`, no DLLs to ship.
  - Windows: building OpenSSL needs **Strawberry Perl**, either the installer (`winget install StrawberryPerl.StrawberryPerl`) or the portable zip. Git Bash's MSYS `perl` does **not** work. Point the build at it with `OPENSSL_SRC_PERL`, e.g. `export OPENSSL_SRC_PERL=C:/Users/<you>/tools/strawberry-perl/perl/bin/perl.exe`. Don't put the portable Strawberry `c/bin` on PATH: its gcc confuses the MSVC build.
  - The first build is slow (OpenSSL + SQLCipher + Tauri). Later builds are cached.
- `src-tauri/.cargo/config.toml` caps builds at `jobs = 2` and `debug = 0` for dev/test so they fit low-RAM machines. Don't raise these in the repo; override locally with `-j N` if you have the memory.
