// Typed bridge to the Rust core. Every IPC call in the UI goes through here.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type PromiseStatus = "open" | "done" | "cancelled";

export interface OraPromise {
  id: string;
  text: string;
  person: string | null;
  /** Unix seconds, UTC. */
  due_at: number | null;
  status: PromiseStatus;
  source: string;
  created_at: number;
}

export interface ParsedCapture {
  text: string;
  person: string | null;
  due_at: number | null;
}

export type SnoozeOption = "hour" | "tomorrow" | "next_week";

export interface ImportFile {
  name: string;
  content: string;
}

export interface Candidate {
  text: string;
  person: string | null;
  due_at: number | null;
  confidence: number;
  matched_phrase: string;
  sender: string;
  recipient: string | null;
  sent_at: number;
  source: string;
  source_ref: string;
  context: string;
}

export interface ImportReport {
  extractor: string;
  files: number;
  messages_scanned: number;
  skipped: { name: string; reason: string }[];
  senders: string[];
  candidates: Candidate[];
  duplicates_removed: number;
}

export interface ConfirmItem {
  text: string;
  person: string | null;
  due_at: number | null;
  source: string;
}

export interface SyncStatus {
  enabled: boolean;
  /** Set even when sync could not resume (e.g. folder gone, keychain entry missing). */
  folder: string | null;
  device_id: string;
  peers: number;
  /** Unix seconds, UTC. */
  last_sync_at: number | null;
  last_error: string | null;
}

export interface SuggestedFolder {
  label: string;
  path: string;
}

export const api = {
  previewQuickCapture: (input: string) => invoke<ParsedCapture>("preview_quick_capture", { input }),
  saveQuickCapture: (input: string) => invoke<OraPromise>("save_quick_capture", { input }),
  listOpenPromises: () => invoke<OraPromise[]>("list_open_promises"),
  setPromiseDone: (id: string, done: boolean) => invoke<void>("set_promise_done", { id, done }),
  snoozePromise: (id: string, option: SnoozeOption) => invoke<OraPromise>("snooze_promise", { id, option }),
  openQuickCapture: () => invoke<void>("open_quick_capture"),
  openImport: () => invoke<void>("open_import"),
  importPreview: (files: ImportFile[]) => invoke<ImportReport>("import_preview", { files }),
  importConfirm: (items: ConfirmItem[]) => invoke<number>("import_confirm", { items }),
  openSync: () => invoke<void>("open_sync"),
  syncStatus: () => invoke<SyncStatus>("sync_status"),
  syncSuggestFolders: () => invoke<SuggestedFolder[]>("sync_suggest_folders"),
  /** Returns the pairing code to enter on the other device. */
  syncCreate: (folder: string) => invoke<string>("sync_create", { folder }),
  syncJoin: (folder: string, code: string) => invoke<SyncStatus>("sync_join", { folder, code }),
  syncNow: () => invoke<SyncStatus>("sync_now"),
  syncPairingCode: () => invoke<string>("sync_pairing_code"),
  syncLeave: () => invoke<SyncStatus>("sync_leave"),
};

// Event names: keep in sync with `tray.rs` / `windows.rs`.
const EVENT_PROMISES_CHANGED = "ora://promises-changed";
const EVENT_WINDOW_SHOWN = "ora://window-shown";

/** Fires after any write to the DB (from any window). */
export function onPromisesChanged(cb: () => void): Promise<UnlistenFn> {
  return listen(EVENT_PROMISES_CHANGED, cb);
}

/** Fires each time the window with `label` is shown by the Rust side. */
export function onWindowShown(label: string, cb: () => void): Promise<UnlistenFn> {
  return listen<string>(EVENT_WINDOW_SHOWN, (e) => {
    if (e.payload === label) cb();
  });
}

/** Subscribe in a React effect: returns a cleanup that is safe even before `listen` resolves. */
export function subscribe(register: Promise<UnlistenFn>): () => void {
  let disposed = false;
  let unlisten: UnlistenFn | undefined;
  register.then((fn) => {
    if (disposed) fn();
    else unlisten = fn;
  });
  return () => {
    disposed = true;
    unlisten?.();
  };
}

export function errorMessage(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : "Something went wrong.";
}

export const isMac = typeof navigator !== "undefined" && /Mac/i.test(navigator.userAgent);
export const CAPTURE_SHORTCUT_LABEL = isMac ? "⌘ ⇧ Space" : "Ctrl Shift Space";
