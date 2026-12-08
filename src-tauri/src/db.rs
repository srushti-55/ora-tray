//! Encrypted local storage for promises.
//!
//! * SQLCipher (via `rusqlite` + `bundled-sqlcipher`) encrypts the whole file at rest.
//! * The 32-byte raw key lives only in the OS keychain (`keyring`).
//! * Every buffer holding key material is `Zeroizing` and dropped right after the DB is unlocked.
//! * Startup fails fast if SQLCipher is not linked, the key is malformed, or the key cannot
//!   unlock an existing file.
//!
//! * Every write stamps the fields it touches with a hybrid logical clock (HLC), so device
//!   sync can merge per field ("last writer wins") without a server. See `sync.rs`.
//!
//! All SQL for the app lives in this module.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rand::TryRng;
use rand::rngs::SysRng;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};
use zeroize::Zeroizing;

use crate::sync::{HlcClock, Snapshot, SyncRecord, Tombstone, merge_record};

pub const DB_FILE_NAME: &str = "ora_tray.db";
pub const KEYRING_SERVICE: &str = "ora-tray";
pub const KEYRING_USER: &str = "sqlcipher-key";

const KEY_BYTES: usize = 32;
const KEY_HEX_LEN: usize = KEY_BYTES * 2;
const SCHEMA_VERSION: i32 = 2;

/// `sync_meta` key holding this install's random device id.
const META_DEVICE_ID: &str = "device_id";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Storage errors. None of these variants ever carry key material.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("could not resolve app data directory: {0}")]
    AppDir(String),
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("OS keychain error: {0}")]
    Keyring(#[from] keyring::Error),
    #[error("OS random number generator failed: {0}")]
    Rng(String),
    #[error("stored database key is malformed (expected {KEY_HEX_LEN} hex chars)")]
    MalformedKey,
    #[error(
        "database file {0} exists but no key was found in the OS keychain; \
         refusing to create a new key over existing encrypted data"
    )]
    KeyMissingForExistingDb(PathBuf),
    #[error("SQLCipher is not available: `PRAGMA cipher_version` returned nothing")]
    CipherUnavailable,
    #[error("the key in the OS keychain cannot decrypt {0} (wrong key or corrupt file)")]
    WrongKey(PathBuf),
    #[error("database schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: i32, supported: i32 },
    #[error("invalid value in database: {0}")]
    InvalidData(String),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("database lock poisoned")]
    Poisoned,
}

pub type DbResult<T> = Result<T, DbError>;

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromiseStatus {
    Open,
    Done,
    Cancelled,
}

impl PromiseStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn parse(s: &str) -> DbResult<Self> {
        match s {
            "open" => Ok(Self::Open),
            "done" => Ok(Self::Done),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(DbError::InvalidData(format!("unknown status {other:?}"))),
        }
    }
}

/// A stored promise. Timestamps are Unix seconds, UTC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Promise {
    pub id: String,
    pub text: String,
    pub person: Option<String>,
    pub due_at: Option<i64>,
    pub status: PromiseStatus,
    /// Provenance, e.g. "manual", "rules", "ollama:llama3.2".
    pub source: String,
    pub created_at: i64,
}

/// Input for [`Db::create_promise`]. `id`, `status` and `created_at` are assigned by the DB layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewPromise {
    pub text: String,
    pub person: Option<String>,
    pub due_at: Option<i64>,
    pub source: String,
}

/// Partial update for [`Db::update_promise`]. `None` leaves a field unchanged;
/// `Some(None)` clears a nullable field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromisePatch {
    pub text: Option<String>,
    pub person: Option<Option<String>>,
    pub due_at: Option<Option<i64>>,
    pub status: Option<PromiseStatus>,
}

// ---------------------------------------------------------------------------
// Db handle
// ---------------------------------------------------------------------------

/// Thread-safe handle to the encrypted database, intended for `tauri::State`.
pub struct Db {
    conn: Mutex<Connection>,
    /// Stamps local edits. Lock order: always `conn` first, then `clock`.
    clock: Mutex<HlcClock>,
    device_id: String,
}

impl Db {
    /// Production entry point: resolve `app_data_dir()`, fetch or create the key in the OS
    /// keychain, and open `ora_tray.db`. Fails fast on any integrity problem.
    pub fn init<R: Runtime>(app: &AppHandle<R>) -> DbResult<Self> {
        let dir = app
            .path()
            .app_data_dir()
            .map_err(|e| DbError::AppDir(e.to_string()))?;
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(DB_FILE_NAME);

        let key_hex = load_or_create_key(&path)?;
        // `key_hex` is dropped (and zeroized) when this function returns, i.e. as soon as
        // `open_with_key` has unlocked the database.
        Self::open_with_key(&path, &key_hex)
    }

    /// Open (or create) an encrypted database at `path` using a 64-char hex raw key.
    /// Kept separate from the keychain so tests can use a throwaway key.
    pub fn open_with_key(path: &Path, key_hex: &str) -> DbResult<Self> {
        validate_key_hex(key_hex)?;

        let conn = Connection::open(path)?;
        {
            // SQLCipher raw-key syntax. The whole statement holds the key, so it is zeroized too.
            let pragma = Zeroizing::new(format!("PRAGMA key = \"x'{key_hex}'\";"));
            conn.execute_batch(&pragma)?;
        }

        // 1. Is this build actually linked against SQLCipher?
        let cipher_version: Option<String> = conn
            .query_row("PRAGMA cipher_version", [], |r| r.get(0))
            .optional()?;
        if cipher_version.as_deref().is_none_or(str::is_empty) {
            return Err(DbError::CipherUnavailable);
        }

        // 2. Does the key decrypt the file? SQLCipher only validates on first real read.
        if conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
            .is_err()
        {
            return Err(DbError::WrongKey(path.to_path_buf()));
        }

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        migrate(&conn)?;

        let device_id = load_or_create_device_id(&conn)?;
        let mut clock = HlcClock::new(device_id.clone());
        // Never stamp below anything already stored, even if the wall clock went backwards.
        if let Some(max) = max_stored_hlc(&conn)? {
            clock.observe(&max);
        }

        Ok(Self {
            conn: Mutex::new(conn),
            clock: Mutex::new(clock),
            device_id,
        })
    }

    fn conn(&self) -> DbResult<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| DbError::Poisoned)
    }

    /// Next HLC stamp for a local edit. Call while holding `conn` (lock order).
    fn tick(&self) -> DbResult<String> {
        let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
        Ok(self.clock.lock().map_err(|_| DbError::Poisoned)?.tick(now_ms))
    }

    /// Random id of this install, used to name its sync file and break HLC ties.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    // ---- CRUD ---------------------------------------------------------------

    pub fn create_promise(&self, new: NewPromise) -> DbResult<Promise> {
        let promise = Promise {
            id: new_id()?,
            text: new.text,
            person: new.person,
            due_at: new.due_at,
            status: PromiseStatus::Open,
            source: new.source,
            created_at: chrono::Utc::now().timestamp(),
        };
        let conn = self.conn()?;
        let hlc = self.tick()?;
        conn.execute(
            "INSERT INTO promises (id, text, person, due_at, status, source, created_at,
                                   text_hlc, person_hlc, due_at_hlc, status_hlc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?8, ?8)",
            params![
                promise.id,
                promise.text,
                promise.person,
                promise.due_at,
                promise.status.as_str(),
                promise.source,
                promise.created_at,
                hlc,
            ],
        )?;
        Ok(promise)
    }

    /// Insert many promises atomically (all or nothing), e.g. a confirmed import.
    pub fn create_promises(&self, batch: Vec<NewPromise>) -> DbResult<Vec<Promise>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().timestamp();
        let mut out = Vec::with_capacity(batch.len());
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO promises (id, text, person, due_at, status, source, created_at,
                                       text_hlc, person_hlc, due_at_hlc, status_hlc)
                 VALUES (?1, ?2, ?3, ?4, 'open', ?5, ?6, ?7, ?7, ?7, ?7)",
            )?;
            for new in batch {
                let p = Promise {
                    id: new_id()?,
                    text: new.text,
                    person: new.person,
                    due_at: new.due_at,
                    status: PromiseStatus::Open,
                    source: new.source,
                    created_at: now,
                };
                let hlc = self.tick()?;
                stmt.execute(params![p.id, p.text, p.person, p.due_at, p.source, p.created_at, hlc])?;
                out.push(p);
            }
        }
        tx.commit()?;
        Ok(out)
    }

    pub fn get_promise(&self, id: &str) -> DbResult<Option<Promise>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM promises WHERE id = ?1"),
                params![id],
                RawPromise::from_row,
            )
            .optional()?;
        row.map(RawPromise::into_promise).transpose()
    }

    /// List promises, optionally filtered by status. Ordered by due date (undated last),
    /// then newest first.
    pub fn list_promises(&self, status: Option<PromiseStatus>) -> DbResult<Vec<Promise>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM promises
             WHERE (?1 IS NULL OR status = ?1)
             ORDER BY due_at IS NULL, due_at ASC, created_at DESC"
        ))?;
        let rows = stmt.query_map(params![status.map(PromiseStatus::as_str)], RawPromise::from_row)?;
        rows.map(|r| r?.into_promise()).collect()
    }

    /// Apply a partial update. Returns the updated promise, or `None` if `id` does not exist.
    pub fn update_promise(&self, id: &str, patch: PromisePatch) -> DbResult<Option<Promise>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let Some(current) = tx
            .query_row(
                &format!("SELECT {COLUMNS} FROM promises WHERE id = ?1"),
                params![id],
                RawPromise::from_row,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut p = current.into_promise()?;
        // Only the fields in the patch get a new stamp; the others keep theirs, so a sync
        // merge can combine this edit with a concurrent edit of a different field.
        let hlc = self.tick()?;
        let stamp = |touched: bool| touched.then(|| hlc.clone());
        let (text_hlc, person_hlc, due_hlc, status_hlc) = (
            stamp(patch.text.is_some()),
            stamp(patch.person.is_some()),
            stamp(patch.due_at.is_some()),
            stamp(patch.status.is_some()),
        );
        if let Some(text) = patch.text {
            p.text = text;
        }
        if let Some(person) = patch.person {
            p.person = person;
        }
        if let Some(due_at) = patch.due_at {
            p.due_at = due_at;
        }
        if let Some(status) = patch.status {
            p.status = status;
        }
        tx.execute(
            "UPDATE promises SET text = ?2, person = ?3, due_at = ?4, status = ?5,
                 text_hlc   = COALESCE(?6, text_hlc),
                 person_hlc = COALESCE(?7, person_hlc),
                 due_at_hlc = COALESCE(?8, due_at_hlc),
                 status_hlc = COALESCE(?9, status_hlc)
             WHERE id = ?1",
            params![
                p.id,
                p.text,
                p.person,
                p.due_at,
                p.status.as_str(),
                text_hlc,
                person_hlc,
                due_hlc,
                status_hlc,
            ],
        )?;
        tx.commit()?;
        Ok(Some(p))
    }

    pub fn set_status(&self, id: &str, status: PromiseStatus) -> DbResult<bool> {
        let conn = self.conn()?;
        let hlc = self.tick()?;
        let n = conn.execute(
            "UPDATE promises SET status = ?2, status_hlc = ?3 WHERE id = ?1",
            params![id, status.as_str(), hlc],
        )?;
        Ok(n > 0)
    }

    /// Returns `true` if a row was deleted. Leaves a tombstone so sync never resurrects it.
    pub fn delete_promise(&self, id: &str) -> DbResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let n = tx.execute("DELETE FROM promises WHERE id = ?1", params![id])?;
        if n > 0 {
            let hlc = self.tick()?;
            tx.execute(
                "INSERT OR REPLACE INTO tombstones (id, hlc) VALUES (?1, ?2)",
                params![id, hlc],
            )?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// Push an open promise back by `secs`, counted from its due time or from `now` if it is
    /// already overdue (so snoozing a stale reminder never lands in the past).
    pub fn snooze_by(&self, id: &str, secs: i64, now: i64) -> DbResult<bool> {
        let conn = self.conn()?;
        let hlc = self.tick()?;
        let n = conn.execute(
            "UPDATE promises SET due_at = MAX(COALESCE(due_at, ?3), ?3) + ?2, status = 'open',
                 due_at_hlc = ?4, status_hlc = ?4
             WHERE id = ?1",
            params![id, secs, now, hlc],
        )?;
        Ok(n > 0)
    }

    /// Open promises with `after < due_at <= until`, earliest first: the reminders to fire
    /// when the notifier wakes.
    pub fn due_between(&self, after: i64, until: i64) -> DbResult<Vec<Promise>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM promises
             WHERE status = 'open' AND due_at > ?1 AND due_at <= ?2
             ORDER BY due_at ASC"
        ))?;
        let rows = stmt.query_map(params![after, until], RawPromise::from_row)?;
        rows.map(|r| r?.into_promise()).collect()
    }

    /// Earliest open `due_at` strictly after `ts`: when the notifier should wake next.
    pub fn next_due_after(&self, ts: i64) -> DbResult<Option<i64>> {
        let next = self.conn()?.query_row(
            "SELECT MIN(due_at) FROM promises WHERE status = 'open' AND due_at > ?1",
            params![ts],
            |r| r.get::<_, Option<i64>>(0),
        )?;
        Ok(next)
    }

    /// `(open, overdue)` counts, where overdue means open with `due_at < now`.
    pub fn count_open(&self, now: i64) -> DbResult<(u32, u32)> {
        let counts = self.conn()?.query_row(
            "SELECT COUNT(*), COALESCE(SUM(due_at IS NOT NULL AND due_at < ?1), 0)
             FROM promises WHERE status = 'open'",
            params![now],
            |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?)),
        )?;
        Ok(counts)
    }

    /// Earliest `due_at` among **open** promises (overdue ones included), or `None` if nothing
    /// is scheduled. The reminder scheduler arms a single timer to this instant: no polling.
    pub fn get_next_due_timestamp(&self) -> DbResult<Option<i64>> {
        let ts = self.conn()?.query_row(
            "SELECT MIN(due_at) FROM promises WHERE status = 'open' AND due_at IS NOT NULL",
            [],
            |r| r.get::<_, Option<i64>>(0),
        )?;
        Ok(ts)
    }

    // ---- Sync ---------------------------------------------------------------

    /// A small local setting (not secret: secrets live in the OS keychain).
    pub fn get_meta(&self, key: &str) -> DbResult<Option<String>> {
        let v = self
            .conn()?
            .query_row("SELECT value FROM sync_meta WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?;
        Ok(v)
    }

    /// Set (`Some`) or remove (`None`) a local setting.
    pub fn set_meta(&self, key: &str, value: Option<&str>) -> DbResult<()> {
        let conn = self.conn()?;
        match value {
            Some(v) => conn.execute(
                "INSERT INTO sync_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, v],
            )?,
            None => conn.execute("DELETE FROM sync_meta WHERE key = ?1", params![key])?,
        };
        Ok(())
    }

    /// Full state of this device, with per-field clocks and tombstones, for the sync file.
    pub fn export_snapshot(&self) -> DbResult<Snapshot> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare_cached(&format!("SELECT {SYNC_COLUMNS} FROM promises ORDER BY id"))?;
        let records = stmt
            .query_map([], sync_record_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = conn.prepare_cached("SELECT id, hlc FROM tombstones ORDER BY id")?;
        let tombstones = stmt
            .query_map([], |r| Ok(Tombstone { id: r.get(0)?, hlc: r.get(1)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Snapshot::new(self.device_id.clone(), records, tombstones))
    }

    /// Merge a peer's snapshot into this database in one transaction. Per field, the newer
    /// HLC wins; a tombstone beats any edit. Returns how many promises changed here.
    /// Idempotent: applying the same snapshot twice changes nothing the second time.
    pub fn apply_snapshot(&self, snap: &Snapshot) -> DbResult<usize> {
        let mut conn = self.conn()?;
        {
            // Causality: our next local edit must sort after everything we have seen.
            let mut clock = self.clock.lock().map_err(|_| DbError::Poisoned)?;
            for t in &snap.tombstones {
                clock.observe(&t.hlc);
            }
            for r in &snap.records {
                for h in [&r.text_hlc, &r.person_hlc, &r.due_at_hlc, &r.status_hlc] {
                    clock.observe(h);
                }
            }
        }

        let tx = conn.transaction()?;
        let mut changes = 0;
        for t in &snap.tombstones {
            tx.execute(
                "INSERT INTO tombstones (id, hlc) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET hlc = MAX(hlc, excluded.hlc)",
                params![t.id, t.hlc],
            )?;
            changes += tx.execute("DELETE FROM promises WHERE id = ?1", params![t.id])?;
        }
        for remote in &snap.records {
            let buried: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tombstones WHERE id = ?1)",
                params![remote.id],
                |r| r.get(0),
            )?;
            if buried {
                continue;
            }
            let local = tx
                .query_row(
                    &format!("SELECT {SYNC_COLUMNS} FROM promises WHERE id = ?1"),
                    params![remote.id],
                    sync_record_from_row,
                )
                .optional()?;
            let merged = match local {
                None => Some(remote.clone()),
                Some(local) => merge_record(&local, remote),
            };
            if let Some(m) = merged {
                tx.execute(
                    "INSERT INTO promises (id, text, person, due_at, status, source, created_at,
                                           text_hlc, person_hlc, due_at_hlc, status_hlc)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(id) DO UPDATE SET
                         text = excluded.text, person = excluded.person,
                         due_at = excluded.due_at, status = excluded.status,
                         text_hlc = excluded.text_hlc, person_hlc = excluded.person_hlc,
                         due_at_hlc = excluded.due_at_hlc, status_hlc = excluded.status_hlc",
                    params![
                        m.id,
                        m.text,
                        m.person,
                        m.due_at,
                        m.status,
                        m.source,
                        m.created_at,
                        m.text_hlc,
                        m.person_hlc,
                        m.due_at_hlc,
                        m.status_hlc,
                    ],
                )?;
                changes += 1;
            }
        }
        tx.commit()?;
        Ok(changes)
    }
}

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

const COLUMNS: &str = "id, text, person, due_at, status, source, created_at";
const SYNC_COLUMNS: &str = "id, text, text_hlc, person, person_hlc, due_at, due_at_hlc, \
                            status, status_hlc, source, created_at";

fn sync_record_from_row(r: &Row<'_>) -> rusqlite::Result<SyncRecord> {
    Ok(SyncRecord {
        id: r.get(0)?,
        text: r.get(1)?,
        text_hlc: r.get(2)?,
        person: r.get(3)?,
        person_hlc: r.get(4)?,
        due_at: r.get(5)?,
        due_at_hlc: r.get(6)?,
        status: r.get(7)?,
        status_hlc: r.get(8)?,
        source: r.get(9)?,
        created_at: r.get(10)?,
    })
}

/// Row as stored. `status` is parsed afterwards so a bad value becomes a typed error.
struct RawPromise {
    id: String,
    text: String,
    person: Option<String>,
    due_at: Option<i64>,
    status: String,
    source: String,
    created_at: i64,
}

impl RawPromise {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            text: r.get(1)?,
            person: r.get(2)?,
            due_at: r.get(3)?,
            status: r.get(4)?,
            source: r.get(5)?,
            created_at: r.get(6)?,
        })
    }

    fn into_promise(self) -> DbResult<Promise> {
        Ok(Promise {
            status: PromiseStatus::parse(&self.status)?,
            id: self.id,
            text: self.text,
            person: self.person,
            due_at: self.due_at,
            source: self.source,
            created_at: self.created_at,
        })
    }
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

fn migrate(conn: &Connection) -> DbResult<()> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(DbError::SchemaTooNew {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    if version < 1 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS promises (
                 id         TEXT PRIMARY KEY,
                 text       TEXT NOT NULL,
                 person     TEXT,
                 due_at     INTEGER,
                 status     TEXT NOT NULL CHECK (status IN ('open', 'done', 'cancelled')),
                 source     TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             -- Serves get_next_due_timestamp() and the default list ordering.
             CREATE INDEX IF NOT EXISTS idx_promises_status_due ON promises (status, due_at);
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }
    if version < 2 {
        // Sync: one HLC per mutable field ('' sorts below every real stamp, so any edit on
        // any device beats a pre-sync value), tombstones for deletes, and local settings.
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE promises ADD COLUMN text_hlc   TEXT NOT NULL DEFAULT '';
             ALTER TABLE promises ADD COLUMN person_hlc TEXT NOT NULL DEFAULT '';
             ALTER TABLE promises ADD COLUMN due_at_hlc TEXT NOT NULL DEFAULT '';
             ALTER TABLE promises ADD COLUMN status_hlc TEXT NOT NULL DEFAULT '';
             CREATE TABLE IF NOT EXISTS tombstones (id TEXT PRIMARY KEY, hlc TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS sync_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             PRAGMA user_version = 2;
             COMMIT;",
        )?;
    }
    Ok(())
}

fn load_or_create_device_id(conn: &Connection) -> DbResult<String> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM sync_meta WHERE key = ?1",
            params![META_DEVICE_ID],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = new_id()?;
    conn.execute(
        "INSERT INTO sync_meta (key, value) VALUES (?1, ?2)",
        params![META_DEVICE_ID, id],
    )?;
    Ok(id)
}

fn max_stored_hlc(conn: &Connection) -> DbResult<Option<String>> {
    let max = conn.query_row(
        "SELECT MAX(h) FROM (
             SELECT MAX(text_hlc) AS h FROM promises
             UNION ALL SELECT MAX(person_hlc) FROM promises
             UNION ALL SELECT MAX(due_at_hlc) FROM promises
             UNION ALL SELECT MAX(status_hlc) FROM promises
             UNION ALL SELECT MAX(hlc) FROM tombstones
         )",
        [],
        |r| r.get::<_, Option<String>>(0),
    )?;
    Ok(max.filter(|h| !h.is_empty()))
}

// ---------------------------------------------------------------------------
// Key management
// ---------------------------------------------------------------------------

/// Fetch the hex key from the OS keychain, or generate and store one on first run.
fn load_or_create_key(db_path: &Path) -> DbResult<Zeroizing<String>> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)?;
    match entry.get_password() {
        Ok(stored) => {
            let stored = Zeroizing::new(stored);
            validate_key_hex(&stored)?;
            Ok(stored)
        }
        Err(keyring::Error::NoEntry) => {
            if db_path.exists() {
                // A new key could never decrypt the existing file. Stop instead of
                // destroying the user's data.
                return Err(DbError::KeyMissingForExistingDb(db_path.to_path_buf()));
            }
            let key = generate_key_hex()?;
            entry.set_password(&key)?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}

/// 32 bytes from the OS CSPRNG, hex-encoded. Both buffers are zeroized on drop.
fn generate_key_hex() -> DbResult<Zeroizing<String>> {
    let mut bytes = Zeroizing::new([0u8; KEY_BYTES]);
    SysRng
        .try_fill_bytes(bytes.as_mut())
        .map_err(|e| DbError::Rng(e.to_string()))?;
    Ok(hex_encode(bytes.as_ref()))
}

pub(crate) fn hex_encode(bytes: &[u8]) -> Zeroizing<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Zeroizing::new(String::with_capacity(bytes.len() * 2));
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn validate_key_hex(key_hex: &str) -> DbResult<()> {
    if key_hex.len() == KEY_HEX_LEN && key_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(DbError::MalformedKey)
    }
}

/// Random 128-bit id, hex-encoded.
fn new_id() -> DbResult<String> {
    let mut bytes = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| DbError::Rng(e.to_string()))?;
    Ok(hex_encode(&bytes).to_string())
}

// ---------------------------------------------------------------------------
// Tests: throwaway keys and temp files only. They never touch the OS keychain.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDb {
        path: PathBuf,
    }

    impl TempDb {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("ora_tray_test_{}.db", new_id().unwrap()));
            Self { path }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    fn new_promise(text: &str, due_at: Option<i64>) -> NewPromise {
        NewPromise {
            text: text.into(),
            person: Some("Alex".into()),
            due_at,
            source: "manual".into(),
        }
    }

    #[test]
    fn generated_key_is_64_hex_chars_and_unique() {
        let a = generate_key_hex().unwrap();
        let b = generate_key_hex().unwrap();
        assert!(validate_key_hex(&a).is_ok());
        assert_ne!(*a, *b);
    }

    #[test]
    fn rejects_malformed_keys() {
        assert!(matches!(validate_key_hex("abc"), Err(DbError::MalformedKey)));
        assert!(matches!(validate_key_hex(&"g".repeat(64)), Err(DbError::MalformedKey)));
    }

    #[test]
    fn crud_roundtrip_and_next_due() {
        let tmp = TempDb::new();
        let key = generate_key_hex().unwrap();
        let db = Db::open_with_key(&tmp.path, &key).unwrap();

        assert_eq!(db.get_next_due_timestamp().unwrap(), None);

        let a = db.create_promise(new_promise("send deck", Some(2_000))).unwrap();
        let b = db.create_promise(new_promise("call mum", Some(1_000))).unwrap();
        let _c = db.create_promise(new_promise("someday", None)).unwrap();

        assert_eq!(db.get_promise(&a.id).unwrap().as_ref(), Some(&a));
        assert_eq!(db.list_promises(None).unwrap().len(), 3);
        assert_eq!(db.get_next_due_timestamp().unwrap(), Some(1_000));
        assert_eq!(db.count_open(1_500).unwrap(), (3, 1));

        // Closing the earliest promise moves the next due time forward.
        assert!(db.set_status(&b.id, PromiseStatus::Done).unwrap());
        assert_eq!(db.get_next_due_timestamp().unwrap(), Some(2_000));
        assert_eq!(db.list_promises(Some(PromiseStatus::Open)).unwrap().len(), 2);

        let updated = db
            .update_promise(
                &a.id,
                PromisePatch {
                    due_at: Some(None),
                    person: Some(None),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.due_at, None);
        assert_eq!(updated.person, None);
        assert_eq!(db.get_next_due_timestamp().unwrap(), None);

        // Notifier queries.
        let c = db.create_promise(new_promise("ping", Some(5_000))).unwrap();
        assert_eq!(db.next_due_after(1_000).unwrap(), Some(5_000));
        assert_eq!(db.next_due_after(5_000).unwrap(), None);
        assert_eq!(db.due_between(4_999, 5_000).unwrap(), vec![c.clone()]);
        assert!(db.due_between(5_000, 9_000).unwrap().is_empty());
        // Snooze from the due time, or from now when already overdue.
        assert!(db.snooze_by(&c.id, 3_600, 1_000).unwrap());
        assert_eq!(db.get_promise(&c.id).unwrap().unwrap().due_at, Some(8_600));
        assert!(db.snooze_by(&c.id, 3_600, 20_000).unwrap());
        assert_eq!(db.get_promise(&c.id).unwrap().unwrap().due_at, Some(23_600));

        let batch = db
            .create_promises(vec![new_promise("x", None), new_promise("y", Some(1))])
            .unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(db.get_promise(&batch[1].id).unwrap().unwrap().text, "y");

        assert!(db.delete_promise(&a.id).unwrap());
        assert!(!db.delete_promise(&a.id).unwrap());
        assert!(db.update_promise("missing", PromisePatch::default()).unwrap().is_none());
    }

    #[test]
    fn file_is_encrypted_and_wrong_key_fails_fast() {
        let tmp = TempDb::new();
        let key = generate_key_hex().unwrap();
        {
            let db = Db::open_with_key(&tmp.path, &key).unwrap();
            db.create_promise(new_promise("secret plaintext marker", None)).unwrap();
            // Fold the WAL back into the main file so we inspect real on-disk pages.
            db.conn().unwrap().execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        }

        let raw = std::fs::read(&tmp.path).unwrap();
        assert!(!raw.starts_with(b"SQLite format 3"), "header must be encrypted");
        assert!(
            !raw.windows(b"secret plaintext marker".len())
                .any(|w| w == b"secret plaintext marker"),
            "row data must not appear in plaintext"
        );

        let other = generate_key_hex().unwrap();
        assert!(matches!(
            Db::open_with_key(&tmp.path, &other),
            Err(DbError::WrongKey(_))
        ));

        // The correct key still works.
        let db = Db::open_with_key(&tmp.path, &key).unwrap();
        assert_eq!(db.list_promises(None).unwrap().len(), 1);
    }
}
