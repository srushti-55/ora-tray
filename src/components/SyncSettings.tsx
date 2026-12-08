// Device sync: pair devices with a code, sync through a folder they share.
// The folder only ever holds encrypted files; Ora itself makes no network connection.
import { useCallback, useEffect, useState } from "react";
import {
  api,
  errorMessage,
  onPromisesChanged,
  onWindowShown,
  subscribe,
  type SuggestedFolder,
  type SyncStatus,
} from "../lib/api";
import { CheckIcon, SyncIcon } from "./icons";

const LABEL = "sync";

const input =
  "w-full rounded-lg border border-neutral-500/20 bg-white px-3 py-2 text-[13px] outline-none transition focus:border-violet-500/60 focus:ring-2 focus:ring-violet-500/15 dark:bg-neutral-900";
const primary =
  "rounded-lg bg-violet-500 px-3.5 py-2 text-[12.5px] font-medium text-white shadow-sm transition hover:bg-violet-600 active:scale-[0.98] disabled:opacity-40";
const card = "rounded-2xl border border-neutral-500/15 bg-white p-5 dark:bg-neutral-900";

function ago(ts: number | null): string {
  if (!ts) return "never";
  const s = Math.max(0, Math.round(Date.now() / 1000 - ts));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  return new Date(ts * 1000).toLocaleString(undefined, { hour: "2-digit", minute: "2-digit", day: "numeric", month: "short" });
}

export function SyncSettings() {
  const [status, setStatus] = useState<SyncStatus | null>(null);
  const [code, setCode] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      setStatus(await api.syncStatus());
    } catch (e) {
      setError(errorMessage(e));
    }
  }, []);

  useEffect(() => {
    void load();
    const offChanged = subscribe(onPromisesChanged(() => void load()));
    const offShown = subscribe(onWindowShown(LABEL, () => void load()));
    return () => {
      offChanged();
      offShown();
    };
  }, [load]);

  async function run<T>(action: () => Promise<T>, after?: (v: T) => void) {
    setBusy(true);
    setError(null);
    try {
      const v = await action();
      after?.(v);
      await load();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  }

  const broken = status && !status.enabled && status.folder;

  return (
    <div className="flex h-screen flex-col bg-neutral-50 text-neutral-900 select-none dark:bg-neutral-950 dark:text-neutral-100">
      <header className="flex items-center gap-3 border-b border-neutral-500/15 px-6 py-4">
        <div className="grid size-9 place-items-center rounded-xl bg-violet-500/12 text-violet-600 dark:text-violet-300">
          <SyncIcon className="size-4.5" />
        </div>
        <div className="min-w-0 flex-1">
          <h1 className="text-[17px] font-semibold tracking-tight">Sync devices</h1>
          <p className="text-[12.5px] text-neutral-500">
            End-to-end encrypted through a folder your devices share. No account, no Ora server.
          </p>
        </div>
      </header>

      <main className="min-h-0 flex-1 space-y-4 overflow-y-auto px-6 py-5">
        {error && (
          <div className="rounded-xl border border-rose-500/30 bg-rose-500/8 px-4 py-3 text-[13px] text-rose-600 select-text dark:text-rose-300">
            {error}
          </div>
        )}

        {code && <PairingCode code={code} onClose={() => setCode(null)} />}

        {!status ? null : status.enabled ? (
          <Connected
            status={status}
            busy={busy}
            onSyncNow={() => void run(api.syncNow)}
            onShowCode={() => void run(api.syncPairingCode, setCode)}
            onLeave={() => void run(api.syncLeave, () => setCode(null))}
          />
        ) : broken ? (
          <div className={card}>
            <p className="text-[14px] font-semibold">Sync is paused on this device</p>
            <p className="mt-1 text-[12.5px] text-neutral-500">
              {status.last_error ?? "The sync folder or this device's key is unavailable."} Folder:{" "}
              <span className="font-mono select-text">{status.folder}</span>
            </p>
            <button className={`${primary} mt-4`} disabled={busy} onClick={() => void run(api.syncLeave)}>
              Reset and set up again
            </button>
          </div>
        ) : (
          <Setup
            busy={busy}
            onCreate={(folder) => void run(() => api.syncCreate(folder), setCode)}
            onJoin={(folder, c) => void run(() => api.syncJoin(folder, c))}
          />
        )}

        <HowItWorks />
      </main>
    </div>
  );
}

function Setup(props: { busy: boolean; onCreate: (folder: string) => void; onJoin: (folder: string, code: string) => void }) {
  const [mode, setMode] = useState<"create" | "join">("create");
  const [folder, setFolder] = useState("");
  const [code, setCode] = useState("");
  const [suggested, setSuggested] = useState<SuggestedFolder[]>([]);
  useEffect(() => {
    void api.syncSuggestFolders().then((s) => {
      setSuggested(s);
      if (s.length > 0) setFolder((f) => f || s[0].path);
    }, () => setSuggested([]));
  }, []);
  const tab = (m: typeof mode, label: string) => (
    <button
      onClick={() => setMode(m)}
      className={`flex-1 rounded-lg px-3 py-1.5 text-[12.5px] font-medium transition ${
        mode === m ? "bg-white shadow-sm dark:bg-neutral-800" : "text-neutral-500 hover:text-neutral-800 dark:hover:text-neutral-200"
      }`}
    >
      {label}
    </button>
  );

  return (
    <div className={card}>
      <div className="flex gap-1 rounded-xl bg-neutral-500/10 p-1">
        {tab("create", "This is my first device")}
        {tab("join", "Join with a code")}
      </div>

      <label className="mt-5 block text-[12px] font-medium text-neutral-600 dark:text-neutral-300">Shared folder</label>
      {suggested.length > 0 && (
        <div className="mt-1.5 flex flex-wrap gap-1.5">
          {suggested.map((s) => (
            <button
              key={s.path}
              onClick={() => setFolder(s.path)}
              className={`btn-chip ${folder === s.path ? "border-violet-500/50 bg-violet-500/10 text-violet-700 dark:text-violet-300" : ""}`}
              title={s.path}
            >
              {s.label}
            </button>
          ))}
        </div>
      )}
      <input
        className={`${input} mt-1.5 font-mono`}
        placeholder={navigator.userAgent.includes("Windows") ? "C:\\Users\\you\\Dropbox\\Ora" : "/Users/you/Dropbox/Ora"}
        value={folder}
        onChange={(e) => setFolder(e.target.value)}
        spellCheck={false}
      />
      <p className="mt-1.5 text-[11.5px] text-neutral-500">
        {suggested.length > 0
          ? "Found on this computer. An “Ora” folder is created inside it. Pick the same cloud folder on every device."
          : "Full path to a folder inside Dropbox, OneDrive, iCloud Drive or Syncthing (or a USB stick). Use the same shared folder on every device."}
      </p>

      {mode === "join" && (
        <>
          <label className="mt-4 block text-[12px] font-medium text-neutral-600 dark:text-neutral-300">Pairing code</label>
          <textarea
            className={`${input} mt-1.5 h-16 resize-none font-mono tracking-wide uppercase`}
            placeholder="From your other device: Sync → Show pairing code"
            value={code}
            onChange={(e) => setCode(e.target.value)}
            spellCheck={false}
          />
        </>
      )}

      <div className="mt-5 flex justify-end">
        {mode === "create" ? (
          <button className={primary} disabled={props.busy || !folder.trim()} onClick={() => props.onCreate(folder)}>
            {props.busy ? "Setting up…" : "Start syncing"}
          </button>
        ) : (
          <button
            className={primary}
            disabled={props.busy || !folder.trim() || !code.trim()}
            onClick={() => props.onJoin(folder, code)}
          >
            {props.busy ? "Joining…" : "Join"}
          </button>
        )}
      </div>
    </div>
  );
}

function PairingCode({ code, onClose }: { code: string; onClose: () => void }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="rounded-2xl border border-violet-500/30 bg-violet-500/6 p-5">
      <p className="text-[14px] font-semibold">Pairing code</p>
      <p className="mt-1 text-[12.5px] text-neutral-500">
        On your other device, open Ora → Sync → <em>Join with a code</em>. Anyone with this code and the folder can read
        your promises, so share it only with yourself.
      </p>
      <p className="mt-3 rounded-lg bg-white px-3 py-2.5 font-mono text-[13.5px] leading-relaxed tracking-wide break-all select-all dark:bg-neutral-900">
        {code}
      </p>
      <div className="mt-3 flex gap-2">
        <button
          className="btn-ghost border border-neutral-500/20"
          onClick={() =>
            void navigator.clipboard.writeText(code).then(
              () => setCopied(true),
              () => setCopied(false),
            )
          }
        >
          {copied ? <CheckIcon className="size-3.5" /> : null} {copied ? "Copied" : "Copy"}
        </button>
        <button className="btn-ghost" onClick={onClose}>
          Hide
        </button>
      </div>
    </div>
  );
}

function Connected(props: {
  status: SyncStatus;
  busy: boolean;
  onSyncNow: () => void;
  onShowCode: () => void;
  onLeave: () => void;
}) {
  const { status } = props;
  const [confirmLeave, setConfirmLeave] = useState(false);
  const row = (k: string, v: React.ReactNode) => (
    <div className="flex gap-3 py-1.5 text-[12.5px]">
      <span className="w-28 shrink-0 text-neutral-500">{k}</span>
      <span className="min-w-0 break-all select-text">{v}</span>
    </div>
  );
  return (
    <div className={card}>
      <div className="flex items-center gap-2">
        <span className="size-2 rounded-full bg-emerald-500" />
        <p className="text-[14px] font-semibold">Sync is on</p>
      </div>
      <div className="mt-3 divide-y divide-neutral-500/10">
        {row("Folder", <span className="font-mono">{status.folder}</span>)}
        {row("Other devices", status.peers === 0 ? "none yet: pair one with the code" : status.peers)}
        {row("Last sync", ago(status.last_sync_at))}
        {row("This device", <span className="font-mono">{status.device_id.slice(0, 8)}</span>)}
        {status.last_error && row("Last problem", <span className="text-amber-600 dark:text-amber-300">{status.last_error}</span>)}
      </div>
      <div className="mt-4 flex flex-wrap gap-2">
        <button className={primary} disabled={props.busy} onClick={props.onSyncNow}>
          {props.busy ? "Syncing…" : "Sync now"}
        </button>
        <button className="btn-ghost border border-neutral-500/20" disabled={props.busy} onClick={props.onShowCode}>
          Show pairing code
        </button>
        {confirmLeave ? (
          <span className="ml-auto flex items-center gap-2 text-[12px]">
            Your promises stay here.
            <button className="btn-ghost text-rose-600 dark:text-rose-300" onClick={props.onLeave}>
              Turn off
            </button>
            <button className="btn-ghost" onClick={() => setConfirmLeave(false)}>
              Cancel
            </button>
          </span>
        ) : (
          <button className="btn-ghost ml-auto" onClick={() => setConfirmLeave(true)}>
            Turn off sync
          </button>
        )}
      </div>
    </div>
  );
}

function HowItWorks() {
  return (
    <details className="rounded-2xl border border-neutral-500/15 px-5 py-3 text-[12.5px] text-neutral-600 dark:text-neutral-300">
      <summary className="cursor-pointer font-medium">How it works</summary>
      <ul className="mt-2 list-disc space-y-1 pl-5">
        <li>Each device writes one encrypted file (XChaCha20-Poly1305) to the folder and reads the others'.</li>
        <li>The pairing code is the encryption key. It is kept in your OS keychain, never in the folder.</li>
        <li>
          Edits merge per field: if you tick something done on one device and reword it on another, both changes stay. If
          both devices change the same thing, the later change wins everywhere.
        </li>
        <li>Deleting on one device deletes everywhere.</li>
      </ul>
    </details>
  );
}
