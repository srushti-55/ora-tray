# Ora Tray

**An offline, encrypted tray app that remembers the promises you make**, typed in a spotlight bar or pulled out of WhatsApp chats and emails, then reminds you when they fall due.

> `Ctrl/⌘ + Shift + Space` → *"Send deck to Yash Friday 5pm"* → 👤 Yash · 📅 Fri, 17:00 → ↵

Built with **Tauri v2** (Rust core + React/TypeScript/Tailwind UI). No server, no account, no telemetry. Data lives in one SQLCipher-encrypted file whose key exists only in your OS keychain.

| | |
|---|---|
| **Capture** | Global hotkey → frameless bar → live parse preview (person, due date) on every keystroke |
| **Review** | Tray popover grouped into *Overdue / Today / Upcoming*, one-click Done (with undo), Snooze |
| **Import** | WhatsApp `.txt` exports and `.eml` files → English + Hinglish commitment extraction → *Review & Confirm* with confidence badges and inline edits |
| **Remind** | Native notifications with **Done** / **Snooze 1 hour** buttons, from one event-driven task (no polling) |
| **Swap the brain** | Rules and a local LLM (Ollama) implement the same `PromiseExtractor` trait; nothing else changes |

---

## Contents

1. [Architecture](#architecture)
2. [Sync design](#sync-design)
3. [Security & encryption design](#security--encryption-design)
4. [Parser & extractor trade-offs](#parser--extractor-trade-offs)
5. [Resource footprint](#resource-footprint)
6. [Installers](#installers)
7. [Build & run](#build--run)
8. [Testing & test data](#testing)
9. [Releases (CI)](#releases-ci)
10. [Unfinished work, known bugs & limitations](#unfinished-work-known-bugs--limitations)

---

## Architecture

```mermaid
flowchart LR
    subgraph WV["WebViews: created lazily, hidden not destroyed"]
        QC["Quick Capture bar"]
        TP["Tray Panel"]
        IR["Import · Review & Confirm"]
    end

    subgraph CORE["Rust core (Tauri v2)"]
        CMD["Tauri commands<br/>(thin, typed)"]
        PARSE["parser.rs<br/>parse_capture(input, now)"]
        IMP["importer.rs<br/>WhatsApp .txt · .eml<br/>quote stripping · dedupe"]

        subgraph TRAIT["trait PromiseExtractor: Send + Sync"]
            RULES["RuleBasedExtractor<br/>English + Hinglish"]
            OLLAMA["OllamaExtractor<br/>feature = ollama"]
            FALLBACK["FallbackExtractor<br/>LLM → rules on error"]
        end

        DB[("db.rs<br/>SQLCipher via rusqlite<br/>bundled-sqlcipher")]
        NOTIF["notifier.rs<br/>tokio::select!<br/>sleep(next_due) vs Notify"]
        TRAY["tray.rs<br/>icon · menu · tooltip"]
    end

    KEY[["OS keychain<br/>keyring crate<br/>32-byte key, hex"]]
    LLM[("Ollama<br/>127.0.0.1:11434 only")]
    TOAST[["Native notifications<br/>Done · Snooze 1h"]]
    HOTKEY[["Global shortcut<br/>Ctrl/⌘+Shift+Space"]]

    QC -- "invoke (IPC)" --> CMD
    TP -- "invoke (IPC)" --> CMD
    IR -- "invoke (IPC)" --> CMD
    CMD -. "emit ora://promises-changed" .-> TP

    CMD --> PARSE
    CMD --> IMP
    IMP -- "&dyn PromiseExtractor" --> TRAIT
    RULES --> PARSE
    FALLBACK --> OLLAMA
    FALLBACK --> RULES
    OLLAMA -- "HTTP, loopback" --> LLM

    CMD --> DB
    KEY -- "PRAGMA key, then zeroize" --> DB
    CMD -- "promises_changed()" --> NOTIF
    NOTIF --> DB
    NOTIF --> TOAST
    TOAST -- "Done / Snooze" --> DB
    NOTIF --> TRAY
    HOTKEY --> QC
```

### Data flow in one paragraph

Every write (quick capture, Done, Snooze, import confirm, notification button) ends in `tray::promises_changed()`. That one call:

1. refreshes the tray tooltip ("4 open · 1 overdue");
2. emits `ora://promises-changed`, so open windows re-fetch;
3. signals the notifier's `tokio::sync::Notify`, so the reminder task re-plans its single sleep.

Nothing in the app polls: the UI waits for events, and the notifier waits on a timer or a signal.

### Module map

| Path | Responsibility |
|---|---|
| `src-tauri/src/lib.rs` | Startup: open DB (fail fast) → tray → global shortcut → notifier; command registry; keep alive when windows close |
| `src-tauri/src/db.rs` | **All** SQL. Key fetch/generate, `PRAGMA key`, `cipher_version` check, zeroization, migrations, CRUD |
| `src-tauri/src/parser.rs` | Pure `parse_capture(input, now) → {text, person, due_at}`; quick-capture commands; snooze maths |
| `src-tauri/src/extractor.rs` | `PromiseExtractor` trait, rules engine, Ollama adapter, fallback combinator |
| `src-tauri/src/importer.rs` | WhatsApp/email parsing, quoted-reply stripping, newsletter/OTP filter, dedupe, `import_preview` / `import_confirm` |
| `src-tauri/src/notifier.rs` | Event-driven reminder loop; Windows toast XML buttons; notify-rust actions on macOS/Linux |
| `src-tauri/src/windows.rs` | Lazy windows from `tauri.conf.json` (`"create": false`), tray anchoring, blur-to-hide |
| `src-tauri/src/sync.rs` | Device sync: pairing code, XChaCha20-Poly1305 files in a shared folder, HLC per-field merge, OS file-watch, sync commands |
| `src/lib/api.ts` | The only place the UI calls `invoke` / `listen` |
| `test-data/` | Realistic fixtures. The end-to-end tests assert exact results on them |

### Key design decisions

- **Windows are created on first use** (`"create": false, "visible": false` in `tauri.conf.json`). At boot there is no WebView process at all: just the Rust core and the tray icon. After first use a window is hidden, not destroyed, so later opens are instant. The rarely used Import window *is* destroyed on close, which gives its memory back.
- **Commands are thin.** Business logic lives in pure functions (`parse_capture`, `build_report`, `RuleBasedExtractor::extract`) that take "now" as a parameter, so they are unit-tested with a fixed clock and timezone (UTC+05:30, to catch naive-UTC bugs).
- **Imports never write directly.** `import_preview` returns candidates; only `import_confirm`, after the user has reviewed and edited them, saves the selection in **one transaction**.

---

## Sync design

**Ora has no cloud server, on purpose.** The product promise is "your messages never leave your devices", and a sync server, even an end-to-end encrypted one, adds a network path, an account and a key-distribution problem. So *sync* here means three things:
1. how state stays consistent **inside one machine**;
2. how data gets **into** Ora from other places;
3. how **your own devices** stay in step: paired with a code, end-to-end encrypted, and synced through a folder they already share, with per-field conflict resolution. Ora itself opens no network connection.

### 1. In-app sync: one source of truth, pushed by events

```text
 writer (any of these)                     single write path                  fan-out (tray::promises_changed)
 ───────────────────────                   ─────────────────                  ────────────────────────────────
 Quick Capture  (save_quick_capture) ─┐                                     ┌─► tray tooltip recomputed from DB
 Panel Done/Snooze (set_promise_done) ├─► db.rs (Mutex<Connection>, WAL) ───┼─► emit "ora://promises-changed" ─► every open window re-fetches
 Import confirm (import_confirm, 1 tx)│                                     └─► Notify::notify_one() ─► notifier re-plans its single sleep
 Toast buttons (notifier::handle_action)┘
```

- **The encrypted SQLite file is the only state.** Windows never keep their own copy of the promise list. They re-fetch on `ora://promises-changed` and when they are shown (`ora://window-shown`), so a hidden panel can't show stale data when it reappears.
- **One write path, one fan-out.** Every mutation goes through `db.rs` and then `tray::promises_changed()`. Adding a writer means calling that one function, and `CLAUDE.md` makes it a rule.
- **Concurrency:** one `Mutex<Connection>` serialises writes from IPC threads, the Tokio notifier and toast callbacks, which arrive on OS threads. WAL mode keeps reads cheap. An import is a **single transaction**: all confirmed rows appear at once or none do.
- **No lost wake-ups:** `tokio::sync::Notify` stores a permit if the notifier is busy when a write happens, so the next wait returns immediately and re-plans. A test (`notify_preempts_a_long_sleep`) pins this down.
- **Idempotent reminders:** the notifier keeps a watermark (`due_between(watermark, now]`), so each due time fires once even across wakes, and an import of old overdue items doesn't cause a burst of toasts.

### 2. Getting data in: import, not live sync

- WhatsApp has no API for personal chats, and reading mail live would need OAuth plus network access. Instead the user **exports** (WhatsApp *Export chat*, `.eml` from any mail client) and **imports**. Nothing is fetched.
- **Review before write:** `import_preview` is a pure dry run; only `import_confirm` writes.
- **Re-import is safe within a batch:** candidates are de-duplicated by normalised text plus due time, so an email forwarded in two files produces one promise. *Not yet:* de-duplication against promises **already saved**, so importing the same chat twice creates duplicates (listed under [known bugs](#unfinished-work-known-bugs--limitations)).
- **Provenance:** each row records its source (`import:whatsapp/rules`, `import:email/ollama:llama3.2`, `quick-capture`).

### 3. Cross-device sync: pairing, encryption, conflicts

Code: [`src-tauri/src/sync.rs`](src-tauri/src/sync.rs) (protocol, crypto, watcher, commands), the sync half of [`db.rs`](src-tauri/src/db.rs) (clocks, tombstones, merge-apply), and [`SyncSettings.tsx`](src/components/SyncSettings.tsx) (UI).

```text
  laptop                              shared folder                              desktop
  ──────                              (Dropbox / OneDrive / iCloud /             ───────
                                       Syncthing / USB stick)
  ora_tray.db ─export─seal──────►   9f3a….orasync   (laptop writes only this)
              ◄─merge──open──────   c71e….orasync   (desktop writes only this)   ◄──seal─export─ ora_tray.db
                                                                                 ──open──merge──►
```

**Pairing.**
- The first device generates a fresh **32-byte sync key** from the OS CSPRNG and stores it in the OS keychain (`ora-tray` / `sync-key`), next to the database key and handled the same way (`Zeroizing`, never logged).
- It is shown once as a **pairing code**: 55 Crockford-base32 characters in 11 groups, with a Fletcher-16 checksum so a typo is caught before anything is written. Crockford base32 has no I/L/O/U, and input is case-, dash- and space-insensitive.
- The second device enters the code and the same folder path. **Joining checks the code first:** if the folder already holds sync files and none of them decrypts with the code, joining is refused (`WrongCode`) instead of silently creating a second, disconnected group.
- *Not done:* a QR code. The code can be copied, or typed in about a minute.

**Transport: a shared folder, not a server.**
- Each device writes **only its own file**, `<device_id>.orasync`. It writes to a temp name and renames it into place, so readers never see half a file. No two devices ever write the same file, so Dropbox, OneDrive or Syncthing never has a conflict to resolve.
- Ora never talks to the network; the folder's own tool moves the bytes. This keeps the "no network except loopback Ollama" rule intact. The CSP and capabilities are unchanged: the folder is read and written by the Rust core, not the WebView.

**Encryption.**
- Each file is `ORASYNC1 ‖ 24-byte random nonce ‖ XChaCha20-Poly1305(JSON snapshot)`, with the header bound in as associated data.
- The folder (and whoever runs Dropbox) only ever sees ciphertext and file sizes.
- A wrong key, a flipped bit or a truncated file **fails authentication and is never merged**. A file copied or renamed to impersonate another device is rejected, because the device id inside the authenticated plaintext must match the file name.
- Snapshots are validated before they touch the DB (ids, statuses, clock format, field lengths), so a buggy or hostile peer can't write values the app itself couldn't.

**Conflicts: a state-based CRDT with per-field last-writer-wins.**
- Every mutable field (`text`, `person`, `due_at`, `status`) has its own **hybrid logical clock** stamp, `"<wall ms>.<counter>.<device id>"`, fixed-width so that string order *is* clock order.
- A local edit stamps only the fields it touches: Done stamps `status`, Snooze stamps `due_at` and `status`, and an edit stamps what it changed.
- Merging keeps, **per field**, the value with the larger stamp:

| Scenario (both devices offline, then sync) | Result on both devices |
|---|---|
| Laptop ticks *Send deck* **done**; desktop rewords it to *Send final deck* | done **and** reworded: different fields, both kept |
| Both reword the same promise | the later edit wins, identically everywhere. Same millisecond: higher counter, then device id |
| Desktop snoozes it; laptop doesn't touch the date | the snooze survives |
| One device deletes it, the other edits it | stays deleted: a **tombstone** beats any edit and stops stale copies resurrecting it |
| A peer's file arrives twice, or out of order | no change the second time: the merge is idempotent, commutative and associative, so devices converge in any order |

- **The HLC survives bad clocks.** Stamps never go backwards on a device, even if its wall clock does. Merging a peer's file advances the local clock past everything seen, so an edit made *after* seeing another device's edit always wins over it.
- **No polling:**
  - **push:** after every local write, `tray::promises_changed()` re-exports this device's file;
  - **pull:** on an **OS file-change callback** for the folder (`notify`: ReadDirectoryChangesW / FSEvents / inotify), plus once at startup and on *Sync now*.

  A merge that changes something runs the normal fan-out: tooltip, UI refresh, notifier re-plan, and a push. A merge that changes nothing writes nothing, so two devices never ping-pong.
- **Schema v2 migration:** existing databases gain the four clock columns (default `''`, below every real stamp), a `tombstones` table and a `sync_meta` table. The database key, encryption and fail-fast checks are unchanged.

**How it's tested** (`cargo test sync::`):
- HLC monotonicity under a backwards clock;
- per-field merge, tie-breaks and idempotence;
- seal/open with the wrong key and with tampered bytes;
- pairing-code round trip and typo detection;
- validation of hostile snapshots;
- and **two real encrypted databases syncing through a temp folder**: offline edits on both sides, a delete, idempotent re-pulls, foreign-group and renamed files reported but not merged, and a check that the folder contains no plaintext.

**Trade-offs and limits (honest list)**
- **Full snapshot per device, not a delta log.** For a personal promise list, a few hundred rows, the file is a few KB and the merge is trivially correct. At tens of thousands of rows you'd switch to an append-only op log with compaction.
- **Last-writer-wins is per field, not per character.** Two people rewording the same text at once keep one version, not a blend. That's fine for one-line promises.
- **Tombstones are never garbage-collected** (a few bytes each).
- **A device with a clock set far in the future** would win every same-field conflict until real time catches up. A production version would cap how far ahead a peer stamp may be.
- **Reminders fire on every paired device** that is running.
- **Changing the folder or rotating the key** means *Turn off sync* and pairing again; there is no in-place key rotation.
- **Not yet tried on two physical machines** with a real Dropbox or OneDrive folder. The end-to-end test runs both devices in one process against a temp folder.

---

## Security & encryption design

### Threat model

| Threat | In scope? | Mitigation |
|---|---|---|
| Laptop stolen / disk image copied / cloud backup of `AppData` leaks | ✅ | Entire DB file encrypted with SQLCipher 4 (AES-256-CBC + HMAC-SHA512 per page). The key never touches disk. |
| Another OS user on the same machine reads the file | ✅ | Ciphertext only; the key is in *your* keychain, protected by your login. |
| Key or plaintext leaking via logs, crash reports, IPC, error messages | ✅ | Errors never carry key material; the key never crosses IPC; there is no telemetry. |
| Message content sent to a cloud LLM | ✅ | The Ollama adapter refuses any non-loopback URL (`http://localhost`, `127.0.0.1`, `::1` only). |
| Malware running **as you** while you are logged in | ❌ | Out of scope for any local app: it can ask the keychain as you, or read the WebView's memory. |
| Memory forensics on a live process | ⚠️ partial | Key buffers are zeroized right after unlock. SQLCipher necessarily holds the derived key inside its own context while the DB is open. |

### Key lifecycle

```text
first launch                                    every launch
────────────                                    ────────────
OsRng → 32 random bytes  (Zeroizing<[u8;32]>)   keyring.get("ora-tray","sqlcipher-key")
  → 64-char hex          (Zeroizing<String>)        → Zeroizing<String>, validated: 64 hex chars
  → keyring.set(...)                                → PRAGMA key = "x'<hex>'"   (Zeroizing<String>)
                                                    → PRAGMA cipher_version     (empty ⇒ abort)
                                                    → SELECT count(*) FROM sqlite_master  (fails ⇒ wrong key ⇒ abort)
                                                    → all key buffers dropped ⇒ zeroized
```

- **Raw key, not a passphrase.** `x'…'` skips SQLCipher's PBKDF2 (256k iterations). The key is already 256 bits of CSPRNG output, so stretching adds nothing and costs startup time.
- **The OS keychain is the only place the key is stored**: Windows Credential Manager (target `sqlcipher-key.ora-tray`), macOS Keychain, Linux Secret Service. `keyring` v4's default store is the real OS store, with no in-memory mock fallback.
- **Fail fast, never silently re-key:**
  - If `ora_tray.db` exists but the keychain entry is missing, startup **aborts** with an explicit error instead of generating a new key, because a new key could never decrypt the existing file.
  - If SQLCipher isn't linked (`cipher_version` is empty), startup **aborts**.
  - If the key is malformed or wrong, startup **aborts**.
- **Zeroization** uses `zeroize::Zeroizing` on the random bytes, the hex string and the `PRAGMA key` SQL string; all three are wiped when dropped. The one SQL statement that holds the key is built in a zeroizing buffer, and every other query uses bound parameters.

### Verify encryption at rest yourself

The DB lives in the app data dir:

| OS | Path |
|---|---|
| Windows | `%APPDATA%\com.shrus.ora-tray\ora_tray.db` |
| macOS | `~/Library/Application Support/com.shrus.ora-tray/ora_tray.db` |
| Linux | `~/.local/share/com.shrus.ora-tray/ora_tray.db` |

```bash
# 1. A stock sqlite3 cannot open it (verified on the release build: exit code 26, SQLITE_NOTADB):
sqlite3 ora_tray.db ".tables"
#   Error: file is not a database

# 2. No plaintext header ("SQLite format 3") and none of your promise text:
head -c 16 ora_tray.db | xxd          # random bytes, not "SQLite format 3\0"
strings ora_tray.db | grep -i "deck"  # no output, even if you saved "Send deck to Yash"

# 3. With the key, sqlcipher opens it (proves it is SQLCipher, not garbage):
sqlcipher ora_tray.db "PRAGMA key = \"x'<64-hex-key>'\"; SELECT count(*) FROM promises;"
```

PowerShell equivalents:

```powershell
$db = "$env:APPDATA\com.shrus.ora-tray\ora_tray.db"
Format-Hex $db -Count 16                                  # not 53 51 4C 69 74 65 ("SQLite")
Select-String -Path $db -Pattern "deck" -SimpleMatch      # no matches
cmdkey /list | Select-String "ora-tray"                   # the key's keychain entry
```

The test suite checks this automatically: `db::tests::file_is_encrypted_and_wrong_key_fails_fast` writes a known marker, checkpoints the WAL, and asserts that the file has no SQLite header, that the marker bytes don't appear, and that a different key is rejected.

### Other hardening

- **CSP** `default-src 'self'; connect-src ipc: http://ipc.localhost`: the WebView cannot reach the network.
- **Capabilities**: `core:default` plus `window:allow-hide` and `window:allow-close`. No filesystem, shell or HTTP permissions are exposed to JS.
- **Import files are read by the UI** (`File.text()`) and their contents are sent to Rust. The Rust side never opens a path chosen by the frontend. Size limits are 10 MB per file, 50 MB per import, and 1000 files.
- **Import provenance**: `import_confirm` only accepts `source` values starting with `import:`, at most 64 chars.

---

## Parser & extractor trade-offs

There are two engines, both deterministic and offline:

- **`parser::parse_capture(input, now)`** handles one line you typed on purpose.
- **`RuleBasedExtractor`** scans messages you *didn't* write for this app, finds commitments in them, then reuses `parse_capture` for dates and people.

### What the rules handle

| Input | Result | Why |
|---|---|---|
| `Send deck to Yash Friday 5pm` | text *Send deck* · 👤 Yash · 📅 upcoming Fri 17:00 | Phrases are matched as spans and *claimed*; the text is what's left over |
| `I'll send the report to Priya by Monday` | *Send the report* · Priya · Mon 17:00 | Filler ("I'll") and connectors ("by", "due by") are absorbed |
| `in 2 hours`, `in half an hour`, `in 3 days at 5pm` | exact offsets; days keep the clock time unless one is given | |
| `EOD` at 10:00 → 17:00 today · `EOD` at 18:30 → 23:59 today | "end of day" said after work means *tonight* | |
| `at 5` → 17:00 · `at 9` → 09:00 | bare-hour heuristic: 1–7 ⇒ pm | |
| `wednesday 3pm` said Wednesday 10:00 → today · `wednesday 9am` → next week | same weekday: today only if still ahead | |
| `sat with Yash` → **no date**; `lunch on sat` → Saturday | ambiguous abbreviations (`sat`, `sun`, `wed`) need context | |
| `Email Tom about the budget` → no person, no date | names need a preposition + capital; `tom` is never "tomorrow" | |
| `Feb 29` (non-leap year) → next leap year · `Feb 30` → stays in the text | | |
| **Hinglish:** `Deck kal tak bhej dunga` | *Deck ka final version bhej dunga* · tomorrow 17:00 · matched `bhej dunga` | `kal tak → by tomorrow`, then the English parser |
| `pricing sheet shaam tak share karta hu` | today 18:00 · matched `share karta hu` | `shaam tak → by evening` |
| `Call notes Yash ko kal subah bhejta hu` | 👤 Yash · tomorrow 09:00 | `X ko` ⇒ person; `kal subah → tomorrow morning` |
| `contract parso tak kar dunga` | day after tomorrow 17:00 | `parso → day after tomorrow` |

**Relative dates are anchored to the message's own timestamp, not to "now".** "kal tak" in a chat exported from 5 January means 6 January. `ExtractionInput.reference` carries the sender's local time, and `relative_dates_use_message_time_not_now` tests this.

**What gets filtered out:**
- questions (`Kya tum invoice bhej doge?`) and requests (`Can you…`, `Please…`, `Kindly…`);
- past completions (`bhej diya`), negations (`won't`, `nahi`);
- third-party futures (`The designer will send…`), and `let me know`;
- near-miss Hinglish (`aata hu` = "I'm coming");
- links, `<Media omitted>`, deleted messages, missed calls;
- in email: quoted reply chains, forwarded blocks, signatures, newsletters (`List-Unsubscribe`, `Precedence: bulk`), OTPs and no-reply senders.

**Confidence** is `0.65` for a strong trigger (`I'll`, `bhej dunga`) or `0.5` for a medium one (`let me`, `karna hai`, `on it`), then adjusted:
- +0.2 if a deadline was found;
- +0.1 for a concrete action verb;
- −0.5 for a hedge (`maybe`, `shayad`, `try`);
- −0.15 when the result is two words or fewer.

Anything below 0.5 is dropped. The review UI badges ≥ 0.85 *High*, ≥ 0.7 *Medium*, and the rest *Low* (unchecked by default).

On the fixtures, `test-data/whatsapp_chat.txt` yields **exactly the 10** real commitments. It has 50 messages: 10 commitments plus small talk, links, requests, negations, a third-party promise, a deleted message, media and a missed call, of which 47 reach the extractor. `test-data/emails/` (12 files) yields **exactly 7**. That excludes the quoted promise in a reply, the forwarded duplicate, the newsletter's "We'll send you…", the OTP's "will expire", the request-only email and the ack.

### What the rules miss (deliberately or not)

| Case | Current behaviour | Why it's hard for rules |
|---|---|---|
| **"next Friday"** said on a Monday | → *this* week's Friday (never today) | Speakers split between "the coming Friday" and "Friday of next week"; we pick one rule and document it |
| `kal` meaning **yesterday** (`kal bheja tha`) | Only reached when a future-tense trigger is present, so it is usually harmless; a mixed sentence would mis-date | Needs tense agreement across the clause |
| Promise split across messages (`Will do` replying to `Can you send the deck?`) | `will do` alone is dropped (confidence 0.35) | Needs conversational context |
| Numeric dates `12/03` | Not parsed | DD/MM vs MM/DD is locale-dependent; the WhatsApp importer detects order per file, but a single quick-capture line can't |
| Multiple dates (`move standup from Monday to Friday`) | The first date wins; the rest stays in the text | |
| Group chats | `recipient` is only inferred for 1:1 chats | The addressee is ambiguous |
| Sarcasm, idioms, Devanagari script | Not handled | |

### How the AI adapter replaces it

`OllamaExtractor` implements the **same trait**. It is enabled at startup and **nothing else changes**: not the commands, DB, importer or React:

```bash
ollama pull llama3.2
cd src-tauri && ORA_EXTRACTOR=ollama cargo run --features ollama
# optional: ORA_OLLAMA_MODEL=qwen2.5:7b  ORA_OLLAMA_URL=http://127.0.0.1:11434/api/generate
```

- The prompt gives the message's reference time and asks for JSON (`"format": "json"`, `temperature: 0`).
- The output is **validated, not trusted**:
  - due strings are parsed in the message's timezone;
  - `"null"` and empty values are dropped;
  - if the cited `matched_phrase` doesn't occur in the message, confidence is halved (an anti-hallucination check).
- It is wrapped in `FallbackExtractor(ollama, rules)`: if the model is down or returns garbage, extraction quietly uses the rules.
- `extractors_are_swappable_behind_the_trait` plugs in a failing fake extractor to prove the swap works.

---

## Resource footprint

Budget (from [`CLAUDE.md`](CLAUDE.md)): **idle RAM < 200 MB, idle CPU ≈ 0 %**.

Measured on the **release binary** (`src-tauri/target/release/ora-tray.exe`, 11.1 MB, LTO and stripped), Windows 11, 12 logical cores, on 2026-12-07. Memory is summed over `ora-tray.exe` **and every child process** (there were none at boot). CPU is the change in total CPU-seconds over the window, from `Get-Process`.

| Scenario | Processes | Working set | Private bytes | CPU | Status |
|---|---|---|---|---|---|
| **Cold start**: tray icon only, sampled 10 s after launch | 1 | **17.0 MB** | 3.7 MB | 0.078 CPU-s total for the whole startup (DB unlock, migrations, tray, hotkey, notifier) | ✅ measured |
| **Idle**: 30 s window, from 10 s to 40 s after launch | 1 | **17.0 MB** | 3.8 MB | **0.000 CPU-s → 0.00 %** | ✅ measured |
| **Idle 5 min**: 300 s window, re-measured on the sync build (2026-12-08, binary 11.8 MB) | 1 | **17.3 MB** | 3.8 MB | **0.000 CPU-s in 300 s → 0.00 %** | ✅ measured |
| **Tray panel open** (first WebView2 start: browser, GPU, renderer, utility, crashpad) | 7 | 389 MB | **197 MB** | n/a (active use) | ✅ measured 2026-12-08 |
| **Idle, panel hidden ~20 s ago** (kept warm for instant reopen) | 7 | 388 MB | **195 MB** | n/a | ✅ measured |
| **Idle, panel hidden ~75 s ago** (webview freed after `KEEP_WARM` = 60 s) | **1** | **37.8 MB** | **6.7 MB** | n/a | ✅ measured |
| Panel reopened after being freed (window rebuilt from config) | 7 | 395 MB | 200 MB | n/a | ✅ measured, panel shown correctly |
| **Quick Capture** open | | | | | ⏳ not yet measured by hand. Same WebView2 stack as the panel, so expect about the same |
| **Bulk import**: `test-data/` (50 chat messages + 12 emails) in the Import window | | | | | ⏳ not yet measured |

The window rows were measured on the release build with the UI embedded (`--features tauri/custom-protocol`), opening the panel by launching the app a second time (single-instance hands it to the running copy) so no human timing was involved.

**Against the budget:**
- **RAM, idle:** 17 MB before any window is opened and **6.7 MB private / 38 MB working set once windows have been used and freed**: well under 200 MB.
- **RAM, while a window is open:** about 197 MB private (389 MB working set). Almost all of it is WebView2's own processes. That's active use, not idle, but it is close to the budget.
- **A bug the measurements caught:** the first build kept hidden windows alive forever, so after *one* use Ora idled at ~195–210 MB private (~417 MB working set) for good, **over budget**. *Fix:* a hidden popover is kept warm for 60 s (reopening immediately stays instant) and then destroyed. When no window is left, WebView2 shuts its processes down (`windows::free_later`: one one-shot timer per hide, cancelled by a generation counter; no polling). Trade-off: opening a window after more than 60 s pays WebView2's cold start again (well under a second).
- **Working set vs private:** working set double-counts DLL pages shared between WebView2 processes (and with Edge), so private bytes is the fairer number for "how much RAM Ora costs". Both are shown.
- **CPU:** idle is effectively **0 %**. The process used *no measurable CPU time* in 30 s (the counter didn't move from 0.078 s), which is what an event-driven loop with no timers should do.

**Re-run every row yourself:** [`scripts/measure.ps1`](scripts/measure.ps1) starts the release build and measures cold start, 30 s idle (add `-LongIdleSeconds 300` for the 5 min row), Quick Capture and the panel open (first WebView2 start), idle after use, and a bulk import of `test-data/`. It sums `ora-tray.exe` plus all its WebView2 child processes, pauses for the steps that need a human, and writes the table to `measurements.md`:

```powershell
cd src-tauri; cargo build --release --features tauri/custom-protocol; cd ..   # or: npm run tauri build
powershell -ExecutionPolicy Bypass -File scripts\measure.ps1
```

<details>
<summary>Original quick script used for the first two rows (PowerShell)</summary>

```powershell
param([string]$Exe = ".\src-tauri\target\release\ora-tray.exe", [int]$IdleSeconds = 10, [int]$CpuWindow = 30)
function Get-OraProcs {   # ora-tray.exe + all descendants (WebView2 runs as child processes)
  $all = Get-CimInstance Win32_Process
  $ids = @(($all | Where-Object Name -eq 'ora-tray.exe').ProcessId)
  do { $new = @($all | Where-Object { $ids -contains $_.ParentProcessId -and $ids -notcontains $_.ProcessId })
       $ids += @($new | ForEach-Object ProcessId) } while ($new.Count)
  $ids | Where-Object { $_ } | ForEach-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue }
}
function Snap { $p = @(Get-OraProcs); [pscustomobject]@{ Procs = $p.Count
  WorkingMB = [math]::Round(($p | Measure-Object WorkingSet64 -Sum).Sum / 1MB, 1)
  PrivateMB = [math]::Round(($p | Measure-Object PrivateMemorySize64 -Sum).Sum / 1MB, 1)
  CpuSec    = ($p | Measure-Object CPU -Sum).Sum } }
$proc = Start-Process $Exe -PassThru; Start-Sleep $IdleSeconds
$a = Snap; Start-Sleep $CpuWindow; $b = Snap; $a; $b
"Idle CPU: {0:N3} % of one core" -f ((($b.CpuSec - $a.CpuSec) / $CpuWindow) * 100)
Stop-Process -Id $proc.Id
```
</details>

### Why it stays small

- **No WebView at boot.** The tray icon is native; WebView2/WKWebView processes start only when a window is first opened.
- **No polling anywhere:**
  - the reminder task blocks in `tokio::select!` on *sleep-until-next-due* vs a `Notify`, and with nothing scheduled it waits on the `Notify` alone (no timer);
  - the UI refreshes on events, and has no `setInterval`.
- **Release profile:** `lto = true`, `codegen-units = 1`, `opt-level = 3`, `strip = true`, `panic = "abort"`.

### Measure it yourself

**Windows (Task Manager):** *Details* tab → right-click a column header → *Select columns* → enable **Memory (private working set)** and **CPU**.
- Sum `ora-tray.exe` and every `msedgewebview2.exe` whose *Command line* mentions `com.shrus.ora-tray`. Ora's WebView2 processes are its own, separate from Edge's.
- Or in PowerShell:

```powershell
$ora = Get-Process ora-tray
$wv  = Get-CimInstance Win32_Process -Filter "Name='msedgewebview2.exe'" |
       Where-Object CommandLine -match 'com\.shrus\.ora-tray' |
       ForEach-Object { Get-Process -Id $_.ProcessId }
$all = @($ora) + @($wv)
"{0:N0} MB private, {1} processes" -f (($all | Measure-Object PrivateMemorySize64 -Sum).Sum / 1MB), $all.Count
# CPU over 60 s idle:
$t0 = ($all | Measure-Object CPU -Sum).Sum; Start-Sleep 60; $t1 = ($all | ForEach-Object { (Get-Process -Id $_.Id).CPU } | Measure-Object -Sum).Sum
"{0:N3} % of one core" -f ((($t1 - $t0) / 60) * 100)
```

**macOS (Activity Monitor):** search `ora`, and include the `com.apple.WebKit.WebContent` / `Networking` processes it spawns (*View → All Processes, Hierarchically*). Use the **Memory** and **% CPU** columns, or run `top -pid $(pgrep -f "Ora Tray")`.

**Linux:** `ps -o pid,rss,pcpu,cmd -C ora-tray` plus the `WebKitWebProcess` children (`pstree -p $(pgrep ora-tray)`).

---

## Installers

| Platform | Installer | How you get it | Status |
|---|---|---|---|
| **Windows 10/11 x64** | `Ora Tray_0.2.0_x64-setup.exe` (NSIS) and `Ora Tray_0.2.0_x64_en-US.msi` | Attached to the GitHub Release, or build locally: `npm run tauri build` → `src-tauri/target/release/bundle/{nsis,msi}/` | ✅ v0.1.0 built and tested on Windows 11 (hotkey, tray panel, capture → save, Import window, import preview). v0.2.0 (sync, freed hidden windows, single instance) is built by `release.yml`; its release binary was tested locally (panel, free-after-60 s) |
| **macOS 11+** | `Ora.Tray_0.2.0_x64.dmg` (Intel; runs on Apple Silicon through Rosetta) | GitHub Release (built by `release.yml`), or build on a Mac (steps below) | 🟡 Built in CI, and tests plus clippy pass on macOS. **Never run on a real Mac.** The native Apple Silicon build was cancelled twice because GitHub had no free arm64 runner |
| **Linux x64** | `.AppImage`, `.deb`, `.rpm` | GitHub Release (built by `release.yml`), or build on Linux (steps below) | 🟡 Built in CI, and tests plus clippy pass on Ubuntu 22.04. **Never run on a real desktop** |

The installers are unsigned. Windows SmartScreen shows *"Windows protected your PC"* → **More info → Run anyway**. On macOS: right-click the app → **Open** the first time.

---

## Build & run

### Prerequisites (all platforms)

- **Rust** stable (`rustup`), **Node.js** ≥ 20
- `npm ci` in the repo root

### Windows

1. **Visual Studio C++ Build Tools** (MSVC + Windows SDK).
2. **Strawberry Perl.** SQLCipher needs OpenSSL's libcrypto, which is **compiled from source and linked statically** (`rusqlite` feature `bundled-sqlcipher-vendored-openssl`), so there's no system OpenSSL and no DLLs to ship. OpenSSL's `Configure` needs a native Windows Perl; **Git-for-Windows' MSYS perl does not work.**
   ```powershell
   winget install StrawberryPerl.StrawberryPerl
   # or unzip the portable build and point the build at it:
   $env:OPENSSL_SRC_PERL = "C:\path\to\strawberry\perl\bin\perl.exe"
   ```
   Don't put portable Strawberry's `c\bin` on `PATH`: its gcc confuses the MSVC build.
3. WebView2 is preinstalled on Windows 10/11.

```powershell
npm ci
npm run tauri dev      # debug app with hot reload
npm run tauri build    # release: src-tauri\target\release\bundle\{msi,nsis}\
```

> On Windows, run `npm` from **PowerShell or cmd**. In some Git Bash setups npm's script runner can't find `node`.

> **Slow network? `failed to bundle project: timeout: global`.** The first `tauri build` downloads WiX (39 MB) and NSIS from GitHub with a fixed timeout. If that times out, download them yourself and put them where the bundler (tauri-bundler 2.11) looks for its cache. It checks these hashes and skips the download when they match:
>
> | Download | Unpack into `%LOCALAPPDATA%\tauri\` | Pinned hash |
> |---|---|---|
> | `wixtoolset/wix3` → `wix3141rtm/wix314-binaries.zip` | `WixTools-3.14.1\` (zip contents, flat) | SHA-256 `6ac824e1…2ff43d31` |
> | `tauri-apps/binary-releases` → `nsis-3.13/nsis-3.13.zip` | `NSIS-3.13\` (the zip's `nsis-3.13` folder, renamed) | SHA-1 `db14f8af…5e09b8e` |
> | `tauri-apps/nsis-tauri-utils` → `nsis_tauri_utils-v0.6.1/nsis_tauri_utils.zip` | `NSIS-plugins\nsis_tauri_utils-0.6.1\` | SHA-256 `83aede92…bd94db96` |

### macOS

```bash
xcode-select --install
npm ci && npm run tauri dev
npm run tauri build    # → src-tauri/target/release/bundle/dmg/*.dmg
```

The app runs as an *accessory* (menu-bar only, no Dock icon). Grant notification permission on first reminder.

### Linux (Debian/Ubuntu)

```bash
sudo apt install libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev \
                 libdbus-1-dev patchelf build-essential perl pkg-config
npm ci && npm run tauri dev
npm run tauri build    # → src-tauri/target/release/bundle/{appimage,deb}/
```

Needs a Secret Service provider (GNOME Keyring or KWallet) for the key, and a tray host (GNOME needs the *AppIndicator* extension).

### Low-memory machines

`src-tauri/.cargo/config.toml` caps Cargo at **2 parallel jobs** and disables debuginfo in dev/test, because the first build compiles OpenSSL, SQLCipher and Tauri. If you have the RAM, override it: `cargo build -j 8`, or `CARGO_BUILD_JOBS=8`.

---

## Testing

```bash
cd src-tauri
cargo test                    # 61 tests: parser, extractor, importer (end-to-end on test-data/), db, notifier, tray
cargo test --features ollama  # +2: loopback-only guard, model-JSON validation (no server needed)
cd .. && npm run build        # tsc --strict + vite
```

| Suite | What it pins down |
|---|---|
| `parser` (33) | Every date/person form above, DST-safe local resolution, year rollover, Unicode (incl. U+3000 spaces), snooze targets |
| `extractor` (8) | English and Hinglish positives; an 18-case negative table; hedging; multi-sentence; message-time anchoring; trait swappability |
| `importer` (11) | Android/iOS/US-order WhatsApp; `.eml` headers, multipart, quoted-printable, RFC 2047; Gmail/Outlook/forward/signature stripping; **exact expected output on `test-data/`** |
| `db` (4) | CRUD, notifier queries, snooze semantics, batch insert, **encryption at rest**, wrong-key rejection |
| `notifier` (4) | `Notify` pre-empts a 1 h sleep (paused Tokio clock), exact and capped sleep, action parsing |

DB tests use a throwaway key and a temp file. **They never touch your keychain.**

### Test data (`test-data/`)

All of it is fake, written for this project: realistic, but no real people or messages.

| Fixture | Contents |
|---|---|
| `whatsapp_chat.txt` | An Android-format export between **Aarav** (the user) and **Yash** over 7–8 Dec 2026. It has **50 messages** (Aarav 23, Yash 27); **16 are Hinglish** (*"Deck ka final version kal tak bhej dunga"*, *"Call notes Yash ko kal subah bhejta hu"*, *"main parso tak kar dunga"*). Distractors include questions (*"Kya tum invoice bhej doge?"*), requests (*"Can you please check…"*), *"Invoice already bhej diya tha"* (already done), a negation (*"I won't be able to join"*), a hedge (*"Maybe I'll look at the API docs later, not sure"*), a third party's promise (*"The designer will send…"*), links, `<Media omitted>`, a deleted message and a missed call |
| `emails/` (12 `.eml`) | A proposal follow-up, a vendor delivery, a Gmail reply thread (the quoted promise must **not** count), a forwarded duplicate, an Outlook-style reply, a newsletter, an OTP, a **Hinglish email**, a request-only email, an ack, a multipart HTML+text email, and a quoted-printable email with an RFC 2047 subject (*"Print run — café menus"*) |

Together that is **62 messages, 17 of them Hinglish**. The end-to-end tests assert the exact expected output: 10 promises from the chat and 7 from the emails, each with its source line or file, person and due time. Try them in the app with **Import → WhatsApp chat / Email folder**.

---

## Releases (CI)

- **`.github/workflows/ci.yml`**: on every push/PR, runs `cargo test --all-features`, `clippy -D warnings` and the frontend build on Windows, macOS and Linux.
- **`.github/workflows/release.yml`**: pushing a tag `v*` builds with `tauri-apps/tauri-action@v0` and attaches installers to a **draft** GitHub Release:
  - Windows `.msi` and NSIS `.exe`;
  - macOS `.dmg` (Apple Silicon and Intel);
  - Linux `.AppImage` and `.deb`.

```bash
git tag v0.1.0 && git push origin v0.1.0
```

Code signing is wired but optional: add the `APPLE_*` secrets listed in the workflow to sign and notarize the macOS build. Windows builds are unsigned, so SmartScreen will warn.

---

## Unfinished work, known bugs & limitations

These are honest notes, not a roadmap disguised as features.

**Not verified**
- **macOS and Linux have only been tested in CI, never run on real machines.** All hands-on testing happened on one Windows 11 machine. In GitHub Actions, the full test suite and `clippy -D warnings` pass on macOS, Ubuntu and Windows, and `release.yml` produced the `.dmg`, `.AppImage`, `.deb` and `.rpm`. The macOS/Linux tray, hotkey and notification-button behaviour has not been seen working by a person.
- **Benchmarks:** only *cold start* and *idle* were measured (17 MB, 0 % CPU). Idle over 5 minutes, Quick Capture with WebView2 running, and bulk import are not measured yet, and those WebView rows are the real test of the 200 MB budget.
- **Notifications, partly verified on Windows 11.** In the installed app, reminders fire at the due second as native toasts titled "Ora Tray" with **Done** and **Snooze 1 hour** buttons, and **Done** from the toast marks the promise done. **Snooze from the toast is not yet confirmed.** In automated tests every activation arrived as `"done"`, but real user input was happening at the same moment, so the result is inconclusive. Snoozing from the panel works.
- `cargo clippy -D warnings` hasn't run locally (clippy isn't installed on the dev machine); CI runs it.

**Bugs found in live testing (fixed)**

These are kept here because they shipped in an earlier build:
- **Clicking Import froze the whole app** (tray, hotkey, everything). Window-creating commands were synchronous, and building a WebView2 from a sync command deadlocks the main thread on Windows. *Fix:* `open_import` and `open_quick_capture` are now `async`.
- **Every popover vanished on its first open.** The window was shown and then hidden 16 ms later. WebView2 taking focus inside the new window was reported as "window lost focus", which triggered hide-on-blur. *Fix:* wait 80 ms, then hide only if the OS foreground window is really someone else's (`windows::owns_foreground`).

- **More than one copy of the app could run.** Starting Ora again while it was already in the tray launched a second copy, which fought over the hotkey and added a second tray icon. *Fix:* `tauri-plugin-single-instance`; a second launch now exits and opens the running copy's panel.
- **Hinglish dates were ignored in Quick Capture** (`report kal tak` saved with no date). *Fix:* Quick Capture runs the same Hinglish normaliser as the importer (`parser::parse_quick_capture`); tested in `quick_capture_understands_hinglish_dates`.

- **Idle RAM went over budget after one use.** Hidden popovers kept their WebView2 alive forever, so Ora idled at ~195–210 MB private (~417 MB working set) once the panel or Quick Capture had been opened. Found by `scripts/measure.ps1`. *Fix:* keep a hidden popover warm for 60 s, then destroy it; idle drops back to 6.7 MB private (see [Resource footprint](#resource-footprint)).

The first two were found by driving the release build with synthetic input, reading window state through Win32, and inspecting each WebView over the DevTools protocol. Unit tests can't catch this class of bug, and there is **no automated UI test suite** yet.

**Known bugs (open)**
- **Dot-separated times aren't parsed.** `message Thejas at 12.53` saves *"Message thejas .53"* due **12:00**: the parser reads "12" as an hour and leaves ".53" in the text. Colons (`12:53`), `5pm` and `in 2 minutes` work.
- **Business messages can look like promises.** An automated *"We'll send you a reminder one day before your appointment"* from a clinic was extracted as *your* promise (Medium, 75 %). The rules don't know who "we" is. Review & Confirm is the safeguard, and the AI extractor is the long-term fix.
- **Re-importing the same file creates duplicates.** De-duplication works within one import but not against promises already saved.
- **"tom" is not read as "tomorrow".** This is deliberate, so "Email Tom" isn't a date, but Indian-English users often type *"call X tom 2pm"*, and the word stays in the text with no date.

**Notifications**
- **macOS/Linux action buttons are not verified on real hardware.** The `notify-rust` code path (`wait_for_action`, matching both action ids and macOS button *labels*) compiles only on those targets. It was written against notify-rust 4.19's source but not exercised from this Windows dev machine; `ci.yml` is the first place it compiles. On macOS, notify-rust uses the deprecated `NSUserNotification` API, which shows at most one action button plus *Close*, so "Snooze" may appear in a dropdown.
- **Windows toast identity.** Dev builds (`debug_assertions`) borrow PowerShell's AppUserModelID, which is what `tauri-plugin-notification` does too, so toasts say "Windows PowerShell". Release builds use the bundle identifier, which only resolves to "Ora Tray" once the app is **installed** (the MSI/NSIS installer registers a Start-menu shortcut with that AUMID). Running the bare release `.exe` from `target/` shows no toast at all, or an unnamed one.
- **Clicking a toast after it moved to Action Center** may not reach the app. Activation callbacks are in-process (no COM activator is registered), so they only fire while the toast object is alive.
- Each pending macOS/Linux reminder parks one OS thread in `wait_for_action` (blocked, not spinning) until it is clicked or dismissed.

**Parsing / extraction**: see [what the rules miss](#what-the-rules-miss-deliberately-or-not). The most visible gaps:
- "next Friday" always means the coming Friday.
- A promise split across two messages isn't detected.

**Product gaps**
- No editing of an existing promise's text or date in the panel (only Done / Snooze); no delete in the UI.
- Group-chat imports don't infer the recipient; pick or type it in Review.
- The tray tooltip's overdue count refreshes on any change, when the panel opens, and when the notifier wakes at a due time. A promise that becomes overdue while the notifier sleeps toward a *later* item updates at that next wake.
- Device sync has no QR pairing and no in-place key rotation. Folders are offered from the OneDrive, Dropbox, iCloud, Google Drive and Syncthing folders found on the machine; anything else is pasted as a path. It hasn't been tried on two physical machines yet. See [its limits](#3-cross-device-sync-pairing-encryption-conflicts).
- No key-rotation or export/backup flow yet. Losing the keychain entry means losing the data, by design.
- The global shortcut may already be taken (some IMEs use `Ctrl+Shift+Space`). The app logs this and keeps running; it isn't configurable yet.
- Windows installers are unsigned.

---

<sub>Engineering standards for contributors and coding agents: [`CLAUDE.md`](CLAUDE.md).</sub>
