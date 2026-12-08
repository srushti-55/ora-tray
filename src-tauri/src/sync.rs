//! Encrypted, serverless sync between your own devices.
//!
//! ```text
//!   device A                        shared folder                        device B
//!   ────────                        (Dropbox / OneDrive /                ────────
//!   ora_tray.db ──export──seal──►   Syncthing / USB stick)   ◄──seal──export── ora_tray.db
//!               ◄──merge──open───   A1B2….orasync  C3D4….orasync  ───open──merge──►
//! ```
//!
//! * **Pairing.** The first device makes a random 32-byte *sync key* and shows it as a
//!   pairing code (Crockford base32 + checksum). Each device stores the key in its OS keychain
//!   (`ora-tray` / `sync-key`), like the database key. No server, no account.
//! * **Transport.** Any folder both devices can see. Each device writes **only its own file**,
//!   `<device_id>.orasync`, so two devices never write the same file and the folder's own
//!   sync tool never has to resolve a conflict. Ora itself opens no network connection.
//! * **Encryption.** Each file is the device's full state sealed with XChaCha20-Poly1305
//!   (random 192-bit nonce, authenticated). The folder only ever sees ciphertext; a wrong key
//!   or a modified file fails to open and is never merged.
//! * **Conflicts.** State-based CRDT: every mutable field (text, person, due date, status)
//!   carries a hybrid logical clock (HLC) stamp. Merging keeps, per field, the value with
//!   the larger stamp. So concurrent edits to *different* fields both survive, and edits to
//!   the *same* field resolve the same way on every device (later edit wins, ties broken by
//!   device id). Deletes leave a tombstone that beats any edit. The merge is commutative,
//!   associative and idempotent, so devices converge whatever order files arrive in.
//! * **No polling.** Pushing happens after each local write (`tray::promises_changed`).
//!   Pulling happens on an OS file-change callback for the folder, at startup, and on
//!   "Sync now".

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::TryRng;
use rand::rngs::SysRng;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime, State};
use zeroize::Zeroizing;

use crate::db::{Db, DbError, PromiseStatus, hex_encode};

pub const KEYRING_SERVICE: &str = crate::db::KEYRING_SERVICE;
pub const KEYRING_SYNC_USER: &str = "sync-key";
/// `sync_meta` key for the shared folder path (a path, not a secret).
pub const META_FOLDER: &str = "sync_folder";
pub const FILE_EXT: &str = "orasync";
pub const SNAPSHOT_FORMAT: u32 = 1;

const KEY_BYTES: usize = 32;
const NONCE_LEN: usize = 24;
/// File header, also bound into the AEAD as associated data.
const MAGIC: &[u8; 8] = b"ORASYNC1";
const MAX_SYNC_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 2_000;

pub type SyncKey = Zeroizing<[u8; KEY_BYTES]>;

// ---------------------------------------------------------------------------
// Errors (never carry key material)
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("sync is not set up on this device")]
    NotEnabled,
    #[error("sync is already on; turn it off first to change the folder or group")]
    AlreadyEnabled,
    #[error("choose an existing folder (full path), e.g. one inside Dropbox, OneDrive or Syncthing")]
    BadFolder,
    #[error("that pairing code is not valid; check for a typo")]
    BadCode,
    #[error("this pairing code does not match the sync files in that folder")]
    WrongCode,
    #[error("could not decrypt (wrong pairing code, or the file was modified)")]
    Decrypt,
    #[error("not an Ora sync file")]
    NotSyncFile,
    #[error("sync file is too large")]
    TooLarge,
    #[error("sync file was made by a newer version of Ora")]
    UnsupportedFormat,
    #[error("sync file is invalid: {0}")]
    Invalid(String),
    #[error("encryption failed")]
    Encrypt,
    #[error("OS random number generator failed")]
    Rng,
    #[error("the sync key in the OS keychain is missing or malformed; pair this device again")]
    KeyUnavailable,
    #[error("OS keychain error: {0}")]
    Keyring(#[from] keyring::Error),
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("folder watcher error: {0}")]
    Watch(#[from] notify::Error),
    #[error("sync file is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("sync state lock poisoned")]
    Poisoned,
}

pub type SyncResult<T> = Result<T, SyncError>;

// ---------------------------------------------------------------------------
// Hybrid logical clock
// ---------------------------------------------------------------------------

/// Hybrid logical clock. Stamps are strings `"<wall ms:016x>.<counter:08x>.<device id>"`,
/// so plain string comparison is the HLC order: wall time, then counter, then device id as a
/// deterministic tie-break. `""` (pre-sync rows) sorts below every real stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlcClock {
    wall_ms: u64,
    counter: u32,
    device: String,
}

impl HlcClock {
    pub fn new(device: String) -> Self {
        Self { wall_ms: 0, counter: 0, device }
    }

    /// Stamp for a local event. Strictly greater than every stamp issued or observed so far,
    /// even if the wall clock goes backwards.
    pub fn tick(&mut self, now_ms: u64) -> String {
        if now_ms > self.wall_ms {
            self.wall_ms = now_ms;
            self.counter = 0;
        } else {
            self.counter = self.counter.saturating_add(1);
        }
        format!("{:016x}.{:08x}.{}", self.wall_ms, self.counter, self.device)
    }

    /// Fold in a stamp seen from another device (or from disk), so later ticks sort after it.
    pub fn observe(&mut self, stamp: &str) {
        if let Some(seen) = parse_hlc(stamp)
            && seen > (self.wall_ms, self.counter)
        {
            (self.wall_ms, self.counter) = seen;
        }
    }
}

fn parse_hlc(stamp: &str) -> Option<(u64, u32)> {
    let mut parts = stamp.splitn(3, '.');
    let wall = parts.next().filter(|p| p.len() == 16)?;
    let counter = parts.next().filter(|p| p.len() == 8)?;
    Some((u64::from_str_radix(wall, 16).ok()?, u32::from_str_radix(counter, 16).ok()?))
}

fn valid_hlc(stamp: &str) -> bool {
    stamp.is_empty() || (parse_hlc(stamp).is_some() && stamp.len() <= 16 + 1 + 8 + 1 + 64)
}

// ---------------------------------------------------------------------------
// Wire format and merge
// ---------------------------------------------------------------------------

/// One promise with a clock per mutable field. `source` and `created_at` never change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRecord {
    pub id: String,
    pub text: String,
    pub text_hlc: String,
    pub person: Option<String>,
    pub person_hlc: String,
    pub due_at: Option<i64>,
    pub due_at_hlc: String,
    pub status: String,
    pub status_hlc: String,
    pub source: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tombstone {
    pub id: String,
    pub hlc: String,
}

/// Everything one device knows: the plaintext of its `.orasync` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub format: u32,
    pub device_id: String,
    pub records: Vec<SyncRecord>,
    pub tombstones: Vec<Tombstone>,
}

impl Snapshot {
    pub fn new(device_id: String, records: Vec<SyncRecord>, tombstones: Vec<Tombstone>) -> Self {
        Self { format: SNAPSHOT_FORMAT, device_id, records, tombstones }
    }

    /// Reject anything a well-behaved peer could not have written, before it reaches the DB.
    fn validate(&self) -> SyncResult<()> {
        let bad = |what: &str| Err(SyncError::Invalid(what.to_owned()));
        if self.format != SNAPSHOT_FORMAT {
            return Err(SyncError::UnsupportedFormat);
        }
        for t in &self.tombstones {
            if !valid_id(&t.id) || !valid_hlc(&t.hlc) {
                return bad("tombstone");
            }
        }
        for r in &self.records {
            if !valid_id(&r.id) {
                return bad("promise id");
            }
            if PromiseStatus::parse(&r.status).is_err() {
                return bad("status");
            }
            if r.text.trim().is_empty() || r.text.chars().count() > MAX_TEXT_CHARS {
                return bad("text");
            }
            if r.person.as_deref().is_some_and(|p| p.chars().count() > MAX_TEXT_CHARS)
                || r.source.chars().count() > 64
            {
                return bad("field too long");
            }
            if ![&r.text_hlc, &r.person_hlc, &r.due_at_hlc, &r.status_hlc].iter().all(|h| valid_hlc(h)) {
                return bad("clock");
            }
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Per-field last-writer-wins. Returns the merged record if `remote` changed anything.
pub fn merge_record(local: &SyncRecord, remote: &SyncRecord) -> Option<SyncRecord> {
    fn take<T: Clone>(value: &mut T, hlc: &mut String, r_value: &T, r_hlc: &str, changed: &mut bool) {
        if r_hlc > hlc.as_str() {
            *value = r_value.clone();
            *hlc = r_hlc.to_owned();
            *changed = true;
        }
    }
    let mut m = local.clone();
    let mut changed = false;
    take(&mut m.text, &mut m.text_hlc, &remote.text, &remote.text_hlc, &mut changed);
    take(&mut m.person, &mut m.person_hlc, &remote.person, &remote.person_hlc, &mut changed);
    take(&mut m.due_at, &mut m.due_at_hlc, &remote.due_at, &remote.due_at_hlc, &mut changed);
    take(&mut m.status, &mut m.status_hlc, &remote.status, &remote.status_hlc, &mut changed);
    changed.then_some(m)
}

// ---------------------------------------------------------------------------
// Encryption
// ---------------------------------------------------------------------------

fn fill_random(buf: &mut [u8]) -> SyncResult<()> {
    SysRng.try_fill_bytes(buf).map_err(|_| SyncError::Rng)
}

pub fn generate_key() -> SyncResult<SyncKey> {
    let mut key = Zeroizing::new([0u8; KEY_BYTES]);
    fill_random(key.as_mut())?;
    Ok(key)
}

/// `MAGIC || nonce || ciphertext+tag`. `MAGIC` is authenticated as associated data.
pub fn seal(key: &[u8; KEY_BYTES], plaintext: &[u8]) -> SyncResult<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| SyncError::Encrypt)?;
    let mut nonce = [0u8; NONCE_LEN];
    fill_random(&mut nonce)?;
    let nonce_arr = XNonce::try_from(&nonce[..]).map_err(|_| SyncError::Encrypt)?;
    let ct = cipher
        .encrypt(&nonce_arr, Payload { msg: plaintext, aad: MAGIC })
        .map_err(|_| SyncError::Encrypt)?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn open(key: &[u8; KEY_BYTES], sealed: &[u8]) -> SyncResult<Zeroizing<Vec<u8>>> {
    let body = sealed.strip_prefix(MAGIC.as_slice()).ok_or(SyncError::NotSyncFile)?;
    if body.len() < NONCE_LEN {
        return Err(SyncError::NotSyncFile);
    }
    let (nonce, ct) = body.split_at(NONCE_LEN);
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| SyncError::Decrypt)?;
    let nonce = XNonce::try_from(nonce).map_err(|_| SyncError::NotSyncFile)?;
    let pt = cipher
        .decrypt(&nonce, Payload { msg: ct, aad: MAGIC })
        .map_err(|_| SyncError::Decrypt)?;
    Ok(Zeroizing::new(pt))
}

// ---------------------------------------------------------------------------
// Pairing code: the sync key for humans
// ---------------------------------------------------------------------------

/// Crockford base32: no I, L, O or U, so the code survives being read aloud or retyped.
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 32 key bytes + 2 checksum bytes = 272 bits = 55 base32 chars.
const CODE_CHARS: usize = 55;

/// Fletcher-16: catches typos (not a security measure; the AEAD is).
fn checksum(data: &[u8]) -> [u8; 2] {
    let (mut a, mut b) = (0u16, 0u16);
    for &x in data {
        a = (a + u16::from(x)) % 255;
        b = (b + a) % 255;
    }
    [b as u8, a as u8]
}

/// e.g. `7K2QD-9XW1M-…` (11 groups of 5).
pub fn encode_pairing_code(key: &[u8; KEY_BYTES]) -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0u8; KEY_BYTES + 2]);
    bytes[..KEY_BYTES].copy_from_slice(key);
    bytes[KEY_BYTES..].copy_from_slice(&checksum(key));

    let mut out = Zeroizing::new(String::with_capacity(CODE_CHARS + CODE_CHARS / 5));
    let (mut acc, mut bits, mut n) = (0u32, 0u32, 0usize);
    let mut push = |c: u8, out: &mut String| {
        if n > 0 && n % 5 == 0 {
            out.push('-');
        }
        out.push(char::from(c));
        n += 1;
    };
    for &b in bytes.iter() {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            push(CROCKFORD[((acc >> bits) & 31) as usize], &mut out);
        }
    }
    if bits > 0 {
        push(CROCKFORD[((acc << (5 - bits)) & 31) as usize], &mut out);
    }
    out
}

pub fn decode_pairing_code(code: &str) -> SyncResult<SyncKey> {
    let mut bytes = Zeroizing::new([0u8; KEY_BYTES + 2]);
    let (mut acc, mut bits, mut i, mut chars) = (0u32, 0u32, 0usize, 0usize);
    for c in code.chars().filter(|c| !matches!(c, '-' | ' ' | '\t' | '\n' | '\r')) {
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        };
        let v = CROCKFORD
            .iter()
            .position(|&x| char::from(x) == c)
            .ok_or(SyncError::BadCode)?;
        chars += 1;
        if chars > CODE_CHARS {
            return Err(SyncError::BadCode);
        }
        acc = (acc << 5) | v as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if i < bytes.len() {
                bytes[i] = (acc >> bits) as u8;
                i += 1;
            }
        }
    }
    if chars != CODE_CHARS || i != bytes.len() {
        return Err(SyncError::BadCode);
    }
    let mut key = Zeroizing::new([0u8; KEY_BYTES]);
    key.copy_from_slice(&bytes[..KEY_BYTES]);
    if checksum(key.as_ref()) != bytes[KEY_BYTES..] {
        return Err(SyncError::BadCode);
    }
    Ok(key)
}

// ---------------------------------------------------------------------------
// Keychain
// ---------------------------------------------------------------------------

fn sync_entry() -> SyncResult<keyring::Entry> {
    Ok(keyring::Entry::new(KEYRING_SERVICE, KEYRING_SYNC_USER)?)
}

fn store_key(key: &[u8; KEY_BYTES]) -> SyncResult<()> {
    let hex = hex_encode(key);
    sync_entry()?.set_password(&hex)?;
    Ok(())
}

fn load_key() -> SyncResult<SyncKey> {
    let hex = Zeroizing::new(sync_entry()?.get_password().map_err(|e| match e {
        keyring::Error::NoEntry => SyncError::KeyUnavailable,
        other => SyncError::Keyring(other),
    })?);
    if hex.len() != KEY_BYTES * 2 {
        return Err(SyncError::KeyUnavailable);
    }
    let mut key = Zeroizing::new([0u8; KEY_BYTES]);
    for (i, pair) in hex.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(pair).map_err(|_| SyncError::KeyUnavailable)?;
        key[i] = u8::from_str_radix(s, 16).map_err(|_| SyncError::KeyUnavailable)?;
    }
    Ok(key)
}

fn delete_key() -> SyncResult<()> {
    match sync_entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Push / pull (no Tauri: unit-tested with two databases and a temp folder)
// ---------------------------------------------------------------------------

pub fn own_file(folder: &Path, device_id: &str) -> PathBuf {
    folder.join(format!("{device_id}.{FILE_EXT}"))
}

/// Write this device's sealed snapshot. Written to a temp name and renamed into place, so a
/// peer (or the folder's sync tool) never sees a half-written file.
pub fn push(db: &Db, folder: &Path, key: &[u8; KEY_BYTES]) -> SyncResult<()> {
    let snap = db.export_snapshot()?;
    let json = Zeroizing::new(serde_json::to_vec(&snap)?);
    let sealed = seal(key, &json)?;
    let tmp = folder.join(format!(".{}.tmp", snap.device_id));
    std::fs::write(&tmp, &sealed)?;
    std::fs::rename(&tmp, own_file(folder, &snap.device_id))?;
    Ok(())
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PullReport {
    /// Peer files read and merged.
    pub peers: usize,
    /// Promises added, changed or removed here.
    pub changes: usize,
    /// Files that could not be used, with the reason. Never fatal for the others.
    pub errors: Vec<String>,
}

fn peer_files(folder: &Path, me: &str) -> SyncResult<Vec<(PathBuf, String)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if path.extension() != Some(OsStr::new(FILE_EXT)) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(OsStr::to_str).map(str::to_owned) else {
            continue;
        };
        if stem != me {
            out.push((path, stem));
        }
    }
    out.sort();
    Ok(out)
}

fn read_peer(path: &Path, expected_device: &str, key: &[u8; KEY_BYTES]) -> SyncResult<Snapshot> {
    if std::fs::metadata(path)?.len() > MAX_SYNC_FILE_BYTES {
        return Err(SyncError::TooLarge);
    }
    let plain = open(key, &std::fs::read(path)?)?;
    let snap: Snapshot = serde_json::from_slice(&plain)?;
    snap.validate()?;
    // The name is not authenticated but the content is: a renamed or copied file is refused.
    if snap.device_id != expected_device {
        return Err(SyncError::Invalid("device id does not match file name".into()));
    }
    Ok(snap)
}

/// Merge every peer file in `folder` into `db`.
pub fn pull(db: &Db, folder: &Path, key: &[u8; KEY_BYTES]) -> SyncResult<PullReport> {
    let mut report = PullReport::default();
    for (path, device) in peer_files(folder, db.device_id())? {
        match read_peer(&path, &device, key) {
            Ok(snap) => {
                report.changes += db.apply_snapshot(&snap)?;
                report.peers += 1;
            }
            Err(e) => {
                let name = path.file_name().and_then(OsStr::to_str).unwrap_or("?");
                report.errors.push(format!("{name}: {e}"));
            }
        }
    }
    Ok(report)
}

/// Before joining: if the folder already has sync files, at least one must open with this key.
fn check_code_matches(folder: &Path, me: &str, key: &[u8; KEY_BYTES]) -> SyncResult<()> {
    let files = peer_files(folder, me)?;
    if files.is_empty() || files.iter().any(|(p, d)| read_peer(p, d, key).is_ok()) {
        Ok(())
    } else {
        Err(SyncError::WrongCode)
    }
}

/// An absolute path to a folder. A missing last component is created (e.g. `…\OneDrive\Ora`),
/// but never a whole tree, so a typo can't scatter folders across the disk.
fn validate_folder(folder: &str) -> SyncResult<PathBuf> {
    let path = PathBuf::from(folder.trim().trim_matches('"'));
    if !path.is_absolute() {
        return Err(SyncError::BadFolder);
    }
    if !path.is_dir() {
        if path.parent().is_some_and(Path::is_dir) && !path.exists() {
            std::fs::create_dir(&path)?;
        } else {
            return Err(SyncError::BadFolder);
        }
    }
    Ok(path)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SuggestedFolder {
    /// e.g. "OneDrive", "Dropbox".
    pub label: String,
    /// `<cloud folder>/Ora`. Created on use.
    pub path: String,
}

/// Cloud-synced folders that exist on this machine. Only well-known locations are probed
/// (no directory walk), so this is instant.
fn suggested_folders(home: Option<PathBuf>, env: impl Fn(&str) -> Option<String>) -> Vec<SuggestedFolder> {
    let mut candidates: Vec<(&str, PathBuf)> = Vec::new();
    for (label, var) in [("OneDrive", "OneDriveConsumer"), ("OneDrive", "OneDrive"), ("OneDrive (work)", "OneDriveCommercial")] {
        if let Some(v) = env(var).filter(|v| !v.is_empty()) {
            candidates.push((label, PathBuf::from(v)));
        }
    }
    if let Some(home) = home {
        candidates.extend([
            ("Dropbox", home.join("Dropbox")),
            ("iCloud Drive", home.join("iCloudDrive")),
            ("iCloud Drive", home.join("Library/Mobile Documents/com~apple~CloudDocs")),
            ("Google Drive", home.join("Google Drive")),
            ("Syncthing", home.join("Sync")),
        ]);
    }
    let mut out: Vec<SuggestedFolder> = Vec::new();
    for (label, base) in candidates {
        if !base.is_dir() {
            continue;
        }
        let path = base.join("Ora").to_string_lossy().into_owned();
        if !out.iter().any(|s| s.path == path) {
            out.push(SuggestedFolder { label: label.to_owned(), path });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Runtime state (Tauri)
// ---------------------------------------------------------------------------

struct Active {
    folder: PathBuf,
    key: SyncKey,
    _watcher: notify::RecommendedWatcher,
}

#[derive(Debug, Default, Clone)]
struct LastRun {
    at: Option<i64>,
    peers: usize,
    error: Option<String>,
}

/// Managed in Tauri state. `None` inside = sync off.
#[derive(Default)]
pub struct Syncer {
    active: Mutex<Option<Active>>,
    last: Mutex<LastRun>,
}

impl Syncer {
    /// Copy out what a push/pull needs, so no lock is held during file IO or while
    /// `tray::promises_changed` re-enters `push_now`.
    fn config(&self) -> SyncResult<Option<(PathBuf, SyncKey)>> {
        let guard = self.active.lock().map_err(|_| SyncError::Poisoned)?;
        Ok(guard.as_ref().map(|a| (a.folder.clone(), a.key.clone())))
    }

    fn is_active(&self) -> bool {
        self.active.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    fn record(&self, peers: Option<usize>, error: Option<String>) {
        if let Ok(mut last) = self.last.lock() {
            last.at = Some(chrono::Utc::now().timestamp());
            if let Some(p) = peers {
                last.peers = p;
            }
            last.error = error;
        }
    }

    /// After a local write: publish our state. No-op when sync is off.
    pub fn push_now<R: Runtime>(&self, app: &AppHandle<R>) {
        let Ok(Some((folder, key))) = self.config() else { return };
        let db = app.state::<Db>();
        if let Err(e) = push(&db, &folder, &key) {
            eprintln!("[ora] sync push failed: {e}");
            self.record(None, Some(format!("Could not write to the sync folder: {e}")));
        }
    }

    /// Merge peers' files; if anything changed, run the usual fan-out (tooltip, UI event,
    /// notifier re-plan, and a push of the merged state).
    pub fn pull_now<R: Runtime>(&self, app: &AppHandle<R>) -> SyncResult<PullReport> {
        let (folder, key) = self.config()?.ok_or(SyncError::NotEnabled)?;
        let report = pull(&app.state::<Db>(), &folder, &key);
        match &report {
            Ok(r) => self.record(Some(r.peers), r.errors.first().cloned()),
            Err(e) => self.record(None, Some(e.to_string())),
        }
        let report = report?;
        if report.changes > 0 {
            crate::tray::promises_changed(app);
        }
        Ok(report)
    }

    fn activate<R: Runtime>(&self, app: &AppHandle<R>, folder: PathBuf, key: SyncKey) -> SyncResult<()> {
        let watcher = watch(app, &folder, app.state::<Db>().device_id().to_owned())?;
        *self.active.lock().map_err(|_| SyncError::Poisoned)? = Some(Active { folder, key, _watcher: watcher });
        Ok(())
    }

    fn deactivate(&self) -> SyncResult<Option<PathBuf>> {
        let old = self.active.lock().map_err(|_| SyncError::Poisoned)?.take();
        Ok(old.map(|a| a.folder)) // dropping `Active` stops the watcher and zeroizes the key
    }
}

/// OS callback when a file in the folder changes (no polling). Our own file is ignored, so a
/// push never triggers a pull of itself. Partial writes by the folder's sync tool fail
/// authentication and are simply retried on the next event.
fn watch<R: Runtime>(app: &AppHandle<R>, folder: &Path, me: String) -> SyncResult<notify::RecommendedWatcher> {
    use notify::{EventKind, RecursiveMode, Watcher};
    let handle = app.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else { return };
        if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
            return;
        }
        let from_peer = event.paths.iter().any(|p| {
            p.extension() == Some(OsStr::new(FILE_EXT)) && p.file_stem().and_then(OsStr::to_str) != Some(me.as_str())
        });
        if from_peer && let Some(syncer) = handle.try_state::<Syncer>() {
            let _ = syncer.pull_now(&handle);
        }
    })?;
    watcher.watch(folder, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

/// Startup: resume sync if this device was paired. Never blocks or fails app start.
pub fn start<R: Runtime>(app: &AppHandle<R>) {
    app.manage(Syncer::default());
    let handle = app.clone();
    std::thread::spawn(move || {
        let syncer = handle.state::<Syncer>();
        let folder = match handle.state::<Db>().get_meta(META_FOLDER) {
            Ok(Some(f)) => PathBuf::from(f),
            Ok(None) => return,
            Err(e) => return syncer.record(None, Some(e.to_string())),
        };
        let result = load_key().and_then(|key| {
            if !folder.is_dir() {
                return Err(SyncError::BadFolder);
            }
            syncer.activate(&handle, folder, key)
        });
        match result {
            Ok(()) => {
                let _ = syncer.pull_now(&handle);
                syncer.push_now(&handle);
            }
            Err(e) => syncer.record(None, Some(e.to_string())),
        }
    });
}

// ---------------------------------------------------------------------------
// Commands (thin)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SyncStatus {
    pub enabled: bool,
    pub folder: Option<String>,
    pub device_id: String,
    /// Peer devices merged in the last run.
    pub peers: usize,
    pub last_sync_at: Option<i64>,
    pub last_error: Option<String>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn status(db: &Db, syncer: &Syncer) -> Result<SyncStatus, String> {
    let last = syncer.last.lock().map(|l| l.clone()).unwrap_or_default();
    Ok(SyncStatus {
        enabled: syncer.is_active(),
        folder: db.get_meta(META_FOLDER).map_err(err)?,
        device_id: db.device_id().to_owned(),
        peers: last.peers,
        last_sync_at: last.at,
        last_error: last.error,
    })
}

#[tauri::command]
pub fn sync_suggest_folders(app: AppHandle) -> Vec<SuggestedFolder> {
    suggested_folders(app.path().home_dir().ok(), |k| std::env::var(k).ok())
}

#[tauri::command]
pub fn sync_status(db: State<'_, Db>, syncer: State<'_, Syncer>) -> Result<SyncStatus, String> {
    status(&db, &syncer)
}

/// First device: make a new sync key, start syncing to `folder`, return the pairing code.
#[tauri::command]
pub fn sync_create(app: AppHandle, folder: String) -> Result<String, String> {
    let syncer = app.state::<Syncer>();
    if syncer.is_active() {
        return Err(err(SyncError::AlreadyEnabled));
    }
    let folder = validate_folder(&folder).map_err(err)?;
    let key = generate_key().map_err(err)?;
    store_key(&key).map_err(err)?;
    let code = encode_pairing_code(&key);
    enable(&app, folder, key)?;
    Ok(code.to_string())
}

/// Other devices: join with the pairing code shown on the first one.
#[tauri::command]
pub fn sync_join(app: AppHandle, folder: String, code: String) -> Result<SyncStatus, String> {
    let syncer = app.state::<Syncer>();
    if syncer.is_active() {
        return Err(err(SyncError::AlreadyEnabled));
    }
    let folder = validate_folder(&folder).map_err(err)?;
    let key = decode_pairing_code(&code).map_err(err)?;
    check_code_matches(&folder, app.state::<Db>().device_id(), &key).map_err(err)?;
    store_key(&key).map_err(err)?;
    enable(&app, folder, key)?;
    status(&app.state::<Db>(), &syncer)
}

fn enable(app: &AppHandle, folder: PathBuf, key: SyncKey) -> Result<(), String> {
    let db = app.state::<Db>();
    let syncer = app.state::<Syncer>();
    db.set_meta(META_FOLDER, Some(&folder.to_string_lossy())).map_err(err)?;
    syncer.activate(app, folder, key).map_err(err)?;
    let _ = syncer.pull_now(app);
    syncer.push_now(app);
    Ok(())
}

#[tauri::command]
pub fn sync_now(app: AppHandle) -> Result<SyncStatus, String> {
    let syncer = app.state::<Syncer>();
    syncer.pull_now(&app).map_err(err)?;
    syncer.push_now(&app);
    status(&app.state::<Db>(), &syncer)
}

/// Show the code again, to add another device. Only while sync is on.
#[tauri::command]
pub fn sync_pairing_code(syncer: State<'_, Syncer>) -> Result<String, String> {
    let (_, key) = syncer.config().map_err(err)?.ok_or_else(|| err(SyncError::NotEnabled))?;
    Ok(encode_pairing_code(&key).to_string())
}

/// Stop syncing on this device. Local promises stay; this device's file leaves the folder.
#[tauri::command]
pub fn sync_leave(db: State<'_, Db>, syncer: State<'_, Syncer>) -> Result<SyncStatus, String> {
    if let Some(folder) = syncer.deactivate().map_err(err)? {
        let _ = std::fs::remove_file(own_file(&folder, db.device_id()));
    }
    delete_key().map_err(err)?;
    db.set_meta(META_FOLDER, None).map_err(err)?;
    if let Ok(mut last) = syncer.last.lock() {
        *last = LastRun::default();
    }
    status(&db, &syncer)
}

// ---------------------------------------------------------------------------
// Tests: throwaway keys, temp DBs and temp folders. Never the OS keychain.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{NewPromise, PromisePatch};

    fn rec(id: &str, text: (&str, &str), status: (&str, &str)) -> SyncRecord {
        SyncRecord {
            id: id.into(),
            text: text.0.into(),
            text_hlc: text.1.into(),
            person: None,
            person_hlc: String::new(),
            due_at: None,
            due_at_hlc: String::new(),
            status: status.0.into(),
            status_hlc: status.1.into(),
            source: "manual".into(),
            created_at: 0,
        }
    }

    fn stamp(wall: u64, counter: u32, device: &str) -> String {
        format!("{wall:016x}.{counter:08x}.{device}")
    }

    // ---- HLC ----------------------------------------------------------------

    #[test]
    fn hlc_is_monotonic_even_when_the_wall_clock_goes_back() {
        let mut c = HlcClock::new("aa".into());
        let a = c.tick(1_000);
        let b = c.tick(1_000);
        let d = c.tick(500); // clock jumped backwards
        let e = c.tick(2_000);
        assert!(a < b && b < d && d < e, "{a} {b} {d} {e}");
        assert_eq!(d, stamp(1_000, 2, "aa"));
    }

    #[test]
    fn hlc_observe_orders_local_edits_after_remote_ones() {
        let mut c = HlcClock::new("aa".into());
        let remote = stamp(9_000, 7, "bb");
        c.observe(&remote);
        c.observe("garbage"); // ignored
        let next = c.tick(1_000); // our wall clock is behind theirs
        assert!(next > remote);
    }

    // ---- Merge --------------------------------------------------------------

    #[test]
    fn concurrent_edits_to_different_fields_both_survive() {
        let t0 = stamp(1, 0, "aa");
        let base = rec("01", ("send deck", &t0), ("open", &t0));
        let mut a = base.clone(); // device A marks it done
        (a.status, a.status_hlc) = ("done".into(), stamp(5, 0, "aa"));
        let mut b = base; // device B, offline, rewrites the text
        (b.text, b.text_hlc) = ("send final deck".into(), stamp(6, 0, "bb"));

        let on_a = merge_record(&a, &b).unwrap();
        let on_b = merge_record(&b, &a).unwrap();
        assert_eq!(on_a, on_b, "both devices converge");
        assert_eq!(on_a.status, "done");
        assert_eq!(on_a.text, "send final deck");
    }

    #[test]
    fn same_field_conflict_resolves_identically_everywhere() {
        let a = rec("01", ("from A", &stamp(10, 0, "aa")), ("open", ""));
        let b = rec("01", ("from B", &stamp(10, 0, "bb")), ("open", ""));
        // Same wall time and counter: the device id breaks the tie, the same way on both sides.
        assert_eq!(merge_record(&a, &b).unwrap().text, "from B");
        assert_eq!(merge_record(&b, &a), None);

        let later = rec("01", ("later", &stamp(11, 0, "aa")), ("open", ""));
        assert_eq!(merge_record(&b, &later).unwrap().text, "later");
    }

    #[test]
    fn merge_is_idempotent() {
        let a = rec("01", ("x", &stamp(1, 0, "aa")), ("open", ""));
        let b = rec("01", ("y", &stamp(2, 0, "bb")), ("done", &stamp(2, 0, "bb")));
        let once = merge_record(&a, &b).unwrap();
        assert_eq!(merge_record(&once, &b), None);
        assert_eq!(merge_record(&once, &once), None);
    }

    #[test]
    fn snapshot_validation_rejects_bad_peers() {
        let good = Snapshot::new("aa".into(), vec![rec("01", ("x", ""), ("open", ""))], vec![]);
        assert!(good.validate().is_ok());

        let mut bad = good.clone();
        bad.records[0].status = "hacked".into();
        assert!(bad.validate().is_err());
        let mut bad = good.clone();
        bad.records[0].id = "../etc".into();
        assert!(bad.validate().is_err());
        let mut bad = good.clone();
        bad.records[0].text_hlc = "zz".into();
        assert!(bad.validate().is_err());
        let mut bad = good;
        bad.format = 99;
        assert!(matches!(bad.validate(), Err(SyncError::UnsupportedFormat)));
    }

    // ---- Crypto and pairing -------------------------------------------------

    #[test]
    fn sealed_files_round_trip_and_reject_wrong_key_or_tampering() {
        let key = generate_key().unwrap();
        let sealed = seal(&key, b"hello promises").unwrap();
        assert!(sealed.starts_with(MAGIC));
        assert!(!sealed.windows(5).any(|w| w == b"hello"), "ciphertext only");
        assert_eq!(open(&key, &sealed).unwrap().as_slice(), b"hello promises");
        // Fresh nonce each time.
        assert_ne!(seal(&key, b"hello promises").unwrap(), sealed);

        let other = generate_key().unwrap();
        assert!(matches!(open(&other, &sealed), Err(SyncError::Decrypt)));

        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert!(matches!(open(&key, &tampered), Err(SyncError::Decrypt)));
        assert!(matches!(open(&key, b"not ours"), Err(SyncError::NotSyncFile)));
    }

    #[test]
    fn pairing_code_round_trips_and_catches_typos() {
        let key = generate_key().unwrap();
        let code = encode_pairing_code(&key);
        assert_eq!(code.chars().filter(|c| *c != '-').count(), CODE_CHARS);
        assert_eq!(code.split('-').count(), 11);

        assert_eq!(*decode_pairing_code(&code).unwrap(), *key);
        // Forgiving input: lowercase, no dashes, spaces, O/0 and I/1 confusion.
        let relaxed = code.replace('-', " ").to_lowercase().replace('0', "o").replace('1', "i");
        assert_eq!(*decode_pairing_code(&relaxed).unwrap(), *key);

        // A one-character typo is caught.
        let mut typo: Vec<char> = code.chars().collect();
        typo[3] = if typo[3] == 'A' { 'B' } else { 'A' };
        assert!(decode_pairing_code(&typo.into_iter().collect::<String>()).is_err());
        assert!(decode_pairing_code("").is_err());
        assert!(decode_pairing_code(&format!("{}X", code.as_str())).is_err());
        assert!(decode_pairing_code("U").is_err());
    }

    #[test]
    fn folder_suggestions_and_creation() {
        let tmp = TempDir::new();
        let home = tmp.0.clone();
        std::fs::create_dir_all(home.join("Dropbox")).unwrap();
        let onedrive = home.join("OneDrive - Personal");
        std::fs::create_dir_all(&onedrive).unwrap();
        let od = onedrive.to_string_lossy().into_owned();
        let env = move |k: &str| (k == "OneDrive").then(|| od.clone());

        let s = suggested_folders(Some(home.clone()), env);
        let labels: Vec<_> = s.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labels, ["OneDrive", "Dropbox"], "only folders that exist");
        assert!(s[1].path.ends_with("Ora"));

        // The suggested "Ora" subfolder is created on use; a deeper missing path is refused.
        let made = validate_folder(&s[1].path).unwrap();
        assert!(made.is_dir());
        assert!(validate_folder(&home.join("nope/deeper").to_string_lossy()).is_err());
        assert!(validate_folder("relative/path").is_err());
    }

    // ---- Two devices, end to end --------------------------------------------

    struct Device {
        db: Db,
    }

    impl Device {
        fn new(dir: &Path, name: &str) -> Self {
            let path = dir.join(format!("{name}.db"));
            let key = hex_encode(generate_key().unwrap().as_ref());
            Self { db: Db::open_with_key(&path, &key).unwrap() }
        }
        fn texts(&self) -> Vec<(String, String, Option<i64>)> {
            let mut v: Vec<_> = self
                .db
                .list_promises(None)
                .unwrap()
                .into_iter()
                .map(|p| (p.text, p.status.as_str().to_owned(), p.due_at))
                .collect();
            v.sort();
            v
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let mut r = [0u8; 8];
            fill_random(&mut r).unwrap();
            let p = std::env::temp_dir().join(format!("ora_sync_test_{}", hex_encode(&r).as_str()));
            std::fs::create_dir_all(p.join("shared")).unwrap();
            Self(p)
        }
        fn shared(&self) -> PathBuf {
            self.0.join("shared")
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn new(text: &str, due: Option<i64>) -> NewPromise {
        NewPromise { text: text.into(), person: None, due_at: due, source: "quick-capture".into() }
    }

    #[test]
    fn two_devices_converge_after_offline_edits_and_deletes() {
        let tmp = TempDir::new();
        let folder = tmp.shared();
        let key = generate_key().unwrap();
        let a = Device::new(&tmp.0, "a");
        let b = Device::new(&tmp.0, "b");

        // A captures two promises and syncs; B joins and receives them.
        let deck = a.db.create_promise(new("Send deck", Some(1_000))).unwrap();
        let call = a.db.create_promise(new("Call Neha", None)).unwrap();
        push(&a.db, &folder, &key).unwrap();
        let r = pull(&b.db, &folder, &key).unwrap();
        assert_eq!((r.peers, r.changes, r.errors.len()), (1, 2, 0));
        assert_eq!(a.texts(), b.texts());

        // Both go offline. A marks the deck done; B snoozes it (due date) and rewords the call.
        a.db.set_status(&deck.id, PromiseStatus::Done).unwrap();
        b.db.snooze_by(&deck.id, 3_600, 0).unwrap(); // also sets status=open, stamped by B
        b.db.update_promise(&call.id, PromisePatch { text: Some("Call Neha re: invoice".into()), ..Default::default() })
            .unwrap();
        // B's edits reach A first; then A, having seen them, reopens nothing but adds one more.
        push(&b.db, &folder, &key).unwrap();
        pull(&a.db, &folder, &key).unwrap();
        let extra = a.db.create_promise(new("Book venue", Some(9_000))).unwrap();
        push(&a.db, &folder, &key).unwrap();
        pull(&b.db, &folder, &key).unwrap();

        assert_eq!(a.texts(), b.texts(), "devices converge");
        // Only B touched the due date, so B's snooze survives on both devices.
        assert_eq!(a.db.get_promise(&deck.id).unwrap().unwrap().due_at, Some(4_600));
        assert_eq!(b.db.get_promise(&call.id).unwrap().unwrap().text, "Call Neha re: invoice");

        // Deleting on B removes it on A, and A's stale copy can't bring it back.
        assert!(b.db.delete_promise(&extra.id).unwrap());
        push(&b.db, &folder, &key).unwrap();
        pull(&a.db, &folder, &key).unwrap();
        assert!(a.db.get_promise(&extra.id).unwrap().is_none());
        push(&a.db, &folder, &key).unwrap();
        pull(&b.db, &folder, &key).unwrap();
        assert!(b.db.get_promise(&extra.id).unwrap().is_none());
        assert_eq!(a.texts(), b.texts());

        // Re-pulling with nothing new is a no-op (idempotent: no ping-pong between devices).
        assert_eq!(pull(&a.db, &folder, &key).unwrap().changes, 0);
        assert_eq!(pull(&b.db, &folder, &key).unwrap().changes, 0);

        // The shared folder holds only ciphertext.
        for entry in std::fs::read_dir(&folder).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!bytes.windows(4).any(|w| w == b"deck"));
        }
    }

    #[test]
    fn later_edit_of_the_same_field_wins_on_both_devices() {
        let tmp = TempDir::new();
        let folder = tmp.shared();
        let key = generate_key().unwrap();
        let a = Device::new(&tmp.0, "a");
        let b = Device::new(&tmp.0, "b");

        let p = a.db.create_promise(new("Draft", None)).unwrap();
        push(&a.db, &folder, &key).unwrap();
        pull(&b.db, &folder, &key).unwrap();

        // B edits, syncs; A sees it and then edits the same field again: A's is causally later.
        b.db.update_promise(&p.id, PromisePatch { text: Some("Draft v2".into()), ..Default::default() }).unwrap();
        push(&b.db, &folder, &key).unwrap();
        pull(&a.db, &folder, &key).unwrap();
        a.db.update_promise(&p.id, PromisePatch { text: Some("Draft v3".into()), ..Default::default() }).unwrap();
        push(&a.db, &folder, &key).unwrap();
        pull(&b.db, &folder, &key).unwrap();

        assert_eq!(b.db.get_promise(&p.id).unwrap().unwrap().text, "Draft v3");
        assert_eq!(a.texts(), b.texts());
    }

    #[test]
    fn foreign_or_damaged_files_are_reported_not_merged() {
        let tmp = TempDir::new();
        let folder = tmp.shared();
        let key = generate_key().unwrap();
        let a = Device::new(&tmp.0, "a");
        let b = Device::new(&tmp.0, "b");
        a.db.create_promise(new("Real", None)).unwrap();
        push(&a.db, &folder, &key).unwrap();

        // A device from another sync group, and a file renamed to impersonate a peer.
        let stranger = Device::new(&tmp.0, "s");
        stranger.db.create_promise(new("Not yours", None)).unwrap();
        push(&stranger.db, &folder, &generate_key().unwrap()).unwrap();
        std::fs::copy(own_file(&folder, a.db.device_id()), folder.join(format!("{}.{FILE_EXT}", "ab".repeat(16)))).unwrap();

        let r = pull(&b.db, &folder, &key).unwrap();
        assert_eq!((r.peers, r.changes, r.errors.len()), (1, 1, 2), "{:?}", r.errors);
        assert_eq!(b.texts().len(), 1);

        // Joining with a code that opens none of the files is refused up front.
        let wrong = generate_key().unwrap();
        let fresh = Device::new(&tmp.0, "f");
        assert!(matches!(check_code_matches(&folder, fresh.db.device_id(), &wrong), Err(SyncError::WrongCode)));
        assert!(check_code_matches(&folder, fresh.db.device_id(), &key).is_ok());
    }
}
