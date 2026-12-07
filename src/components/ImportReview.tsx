// Import → Review & Confirm. Files are read locally in the webview and sent to Rust for
// extraction; nothing is saved until the user confirms the (editable) selection.
import { useMemo, useRef, useState, type ChangeEvent, type InputHTMLAttributes } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { api, errorMessage, type Candidate, type ImportFile, type ImportReport } from "../lib/api";
import { formatSent, fromLocalInput, toLocalInput } from "../lib/time";
import { CheckIcon, ImportIcon } from "./icons";

interface Row {
  key: string;
  include: boolean;
  text: string;
  person: string;
  personEdited: boolean;
  due: string; // datetime-local value
  c: Candidate;
}

const UNKNOWN_ME = "";

function defaultPerson(c: Candidate, me: string): string {
  if (c.person) return c.person;
  if (me && c.sender === me) return c.recipient ?? "";
  return c.sender; // someone else's promise to you
}

function confidenceBadge(conf: number) {
  if (conf >= 0.85) return { label: "High", cls: "bg-emerald-500/12 text-emerald-700 dark:text-emerald-300" };
  if (conf >= 0.7) return { label: "Medium", cls: "bg-amber-500/15 text-amber-700 dark:text-amber-300" };
  return { label: "Low", cls: "bg-neutral-500/12 text-neutral-600 dark:text-neutral-300" };
}

export function ImportReview() {
  const [report, setReport] = useState<ImportReport | null>(null);
  const [rows, setRows] = useState<Row[]>([]);
  const [me, setMe] = useState(UNKNOWN_ME);
  const [busy, setBusy] = useState<null | "reading" | "saving">(null);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState<number | null>(null);

  const chatInput = useRef<HTMLInputElement>(null);
  const emailInput = useRef<HTMLInputElement>(null);
  const folderInput = useRef<HTMLInputElement>(null);

  async function onFiles(e: ChangeEvent<HTMLInputElement>) {
    const list = Array.from(e.target.files ?? []).filter((f) => /\.(txt|eml)$/i.test(f.name));
    e.target.value = ""; // allow re-picking the same file
    if (list.length === 0) {
      setError("No .txt or .eml files in that selection.");
      return;
    }
    setBusy("reading");
    setError(null);
    setSaved(null);
    try {
      const files: ImportFile[] = await Promise.all(list.map(async (f) => ({ name: f.name, content: await f.text() })));
      const r = await api.importPreview(files);
      setReport(r);
      setMe(UNKNOWN_ME);
      setRows(
        r.candidates.map((c, i) => ({
          key: `${c.source_ref}#${i}`,
          include: c.confidence >= 0.7,
          text: c.text,
          person: defaultPerson(c, UNKNOWN_ME),
          personEdited: false,
          due: toLocalInput(c.due_at),
          c,
        })),
      );
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(null);
    }
  }

  function chooseMe(value: string) {
    setMe(value);
    setRows((rs) => rs.map((r) => (r.personEdited ? r : { ...r, person: defaultPerson(r.c, value) })));
  }

  function update(key: string, patch: Partial<Row>) {
    setRows((rs) => rs.map((r) => (r.key === key ? { ...r, ...patch } : r)));
  }

  const selected = useMemo(() => rows.filter((r) => r.include && r.text.trim()), [rows]);

  async function save() {
    if (selected.length === 0) return;
    setBusy("saving");
    setError(null);
    try {
      const n = await api.importConfirm(
        selected.map((r) => ({
          text: r.text.trim(),
          person: r.person.trim() || null,
          due_at: fromLocalInput(r.due),
          source: r.c.source,
        })),
      );
      setSaved(n);
      setReport(null);
      setRows([]);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(null);
    }
  }

  return (
    <div className="flex h-screen flex-col bg-neutral-50 text-neutral-900 select-none dark:bg-neutral-950 dark:text-neutral-100">
      {/* Hidden pickers */}
      <HiddenPicker ref={chatInput} accept=".txt" onChange={onFiles} />
      <HiddenPicker ref={emailInput} accept=".eml" multiple onChange={onFiles} />
      <HiddenPicker ref={folderInput} multiple onChange={onFiles} {...{ webkitdirectory: "" }} />

      <header className="flex items-center gap-4 border-b border-neutral-500/15 px-6 py-4">
        <div className="min-w-0 flex-1">
          <h1 className="text-[17px] font-semibold tracking-tight">Import promises</h1>
          <p className="text-[12.5px] text-neutral-500">
            Files are read on this device and scanned offline. Nothing is saved until you confirm.
          </p>
        </div>
        {report && (
          <div className="flex gap-2">
            <button className="btn-ghost border border-neutral-500/20" onClick={() => chatInput.current?.click()}>
              WhatsApp .txt
            </button>
            <button className="btn-ghost border border-neutral-500/20" onClick={() => emailInput.current?.click()}>
              Emails .eml
            </button>
          </div>
        )}
      </header>

      <main className="min-h-0 flex-1 overflow-y-auto px-6 py-5">
        {error && (
          <div className="mb-4 rounded-xl border border-rose-500/30 bg-rose-500/8 px-4 py-3 text-[13px] text-rose-600 dark:text-rose-300">
            {error}
          </div>
        )}

        {busy === "reading" ? (
          <Centered>
            <div className="size-6 animate-spin rounded-full border-2 border-violet-500 border-t-transparent" />
            <p className="text-[13px] text-neutral-500">Scanning messages…</p>
          </Centered>
        ) : saved !== null ? (
          <Centered>
            <div className="grid size-12 place-items-center rounded-full bg-emerald-500 text-white animate-pop">
              <CheckIcon className="size-6" strokeWidth={3} />
            </div>
            <p className="text-[15px] font-medium">
              Saved {saved} promise{saved === 1 ? "" : "s"}
            </p>
            <p className="text-[12.5px] text-neutral-500">They're in your tray now, encrypted on this device.</p>
            <div className="mt-2 flex gap-2">
              <button className="btn-ghost border border-neutral-500/20" onClick={() => setSaved(null)}>
                Import more
              </button>
              <button
                className="rounded-lg bg-violet-500 px-3 py-1.5 text-[12.5px] font-medium text-white hover:bg-violet-600"
                onClick={() => void getCurrentWindow().close()}
              >
                Done
              </button>
            </div>
          </Centered>
        ) : !report ? (
          <Pickers
            onChat={() => chatInput.current?.click()}
            onEmails={() => emailInput.current?.click()}
            onFolder={() => folderInput.current?.click()}
          />
        ) : (
          <>
            <Summary report={report} me={me} onMe={chooseMe} />
            {rows.length === 0 ? (
              <Centered>
                <p className="text-[14px] font-medium">No promises found</p>
                <p className="text-[12.5px] text-neutral-500">Small talk, links and questions were filtered out.</p>
              </Centered>
            ) : (
              <ul className="mt-4 space-y-2">
                {rows.map((r) => (
                  <CandidateRow key={r.key} row={r} me={me} onChange={(p) => update(r.key, p)} />
                ))}
              </ul>
            )}
          </>
        )}
      </main>

      {report && rows.length > 0 && (
        <footer className="flex items-center gap-3 border-t border-neutral-500/15 bg-white/70 px-6 py-3 dark:bg-neutral-900/70">
          <button className="btn-ghost" onClick={() => setRows((rs) => rs.map((r) => ({ ...r, include: true })))}>
            Select all
          </button>
          <button className="btn-ghost" onClick={() => setRows((rs) => rs.map((r) => ({ ...r, include: false })))}>
            None
          </button>
          <span className="ml-auto text-[12.5px] text-neutral-500">
            {selected.length} of {rows.length} selected
          </span>
          <button
            disabled={selected.length === 0 || busy !== null}
            onClick={() => void save()}
            className="rounded-lg bg-violet-500 px-4 py-2 text-[13px] font-medium text-white shadow-sm transition hover:bg-violet-600 active:scale-[0.98] disabled:opacity-40"
          >
            {busy === "saving" ? "Saving…" : `Save ${selected.length} promise${selected.length === 1 ? "" : "s"}`}
          </button>
        </footer>
      )}
    </div>
  );
}

const HiddenPicker = ({
  ref,
  ...props
}: InputHTMLAttributes<HTMLInputElement> & { ref: React.Ref<HTMLInputElement> }) => (
  <input ref={ref} type="file" className="hidden" {...props} />
);

function Centered({ children }: { children: React.ReactNode }) {
  return <div className="flex h-full min-h-64 flex-col items-center justify-center gap-2 text-center">{children}</div>;
}

function Pickers(props: { onChat: () => void; onEmails: () => void; onFolder: () => void }) {
  const card =
    "group flex flex-col items-start gap-1.5 rounded-2xl border border-neutral-500/15 bg-white p-5 text-left transition hover:border-violet-500/50 hover:shadow-md active:scale-[0.99] dark:bg-neutral-900";
  return (
    <div className="mx-auto grid max-w-3xl gap-3 pt-6 sm:grid-cols-3">
      <button className={card} onClick={props.onChat}>
        <span className="text-2xl">💬</span>
        <span className="text-[14px] font-semibold">WhatsApp chat</span>
        <span className="text-[12px] text-neutral-500">Exported .txt (Android or iPhone). English &amp; Hinglish.</span>
      </button>
      <button className={card} onClick={props.onEmails}>
        <span className="text-2xl">✉️</span>
        <span className="text-[14px] font-semibold">Email files</span>
        <span className="text-[12px] text-neutral-500">One or more .eml files. Quoted replies are ignored.</span>
      </button>
      <button className={card} onClick={props.onFolder}>
        <span className="text-2xl">🗂️</span>
        <span className="text-[14px] font-semibold">Email folder</span>
        <span className="text-[12px] text-neutral-500">Every .eml in a folder. Newsletters &amp; OTPs skipped.</span>
      </button>
      <p className="col-span-full mt-3 flex items-center justify-center gap-1.5 text-[12px] text-neutral-400">
        <ImportIcon className="size-3.5" /> Tip: WhatsApp → chat → ⋮ → More → Export chat → Without media
      </p>
    </div>
  );
}

function Summary({ report, me, onMe }: { report: ImportReport; me: string; onMe: (v: string) => void }) {
  return (
    <div className="flex flex-wrap items-center gap-x-4 gap-y-2 rounded-xl border border-neutral-500/15 bg-white px-4 py-3 text-[12.5px] dark:bg-neutral-900">
      <span>
        <b className="font-semibold">{report.candidates.length}</b> found in{" "}
        <b className="font-semibold">{report.messages_scanned}</b> messages
        <span className="text-neutral-500">
          {" "}
          · {report.files} file{report.files === 1 ? "" : "s"}
          {report.duplicates_removed > 0 && ` · ${report.duplicates_removed} duplicates merged`}
          {` · engine: ${report.extractor}`}
        </span>
      </span>
      {report.skipped.length > 0 && (
        <span
          className="text-neutral-500"
          title={report.skipped.map((s) => `${s.name}: ${s.reason}`).join("\n")}
        >
          {report.skipped.length} skipped ({[...new Set(report.skipped.map((s) => s.reason))].join(", ")})
        </span>
      )}
      {report.senders.length > 0 && (
        <label className="ml-auto flex items-center gap-2">
          <span className="text-neutral-500">You are</span>
          <select
            value={me}
            onChange={(e) => onMe(e.target.value)}
            className="rounded-md border border-neutral-500/25 bg-transparent px-2 py-1 text-[12.5px] outline-none focus:border-violet-500"
          >
            <option value={UNKNOWN_ME}>Not sure</option>
            {report.senders.map((s) => (
              <option key={s} value={s}>
                {s}
              </option>
            ))}
          </select>
        </label>
      )}
    </div>
  );
}

function CandidateRow({ row, me, onChange }: { row: Row; me: string; onChange: (p: Partial<Row>) => void }) {
  const { c } = row;
  const badge = confidenceBadge(c.confidence);
  const byMe = me !== UNKNOWN_ME && c.sender === me;
  const field =
    "rounded-md border border-transparent bg-transparent px-1.5 py-1 outline-none transition hover:border-neutral-500/20 focus:border-violet-500 focus:bg-white dark:focus:bg-neutral-950";

  return (
    <li
      className={`rounded-xl border bg-white p-3 transition dark:bg-neutral-900 ${
        row.include ? "border-violet-500/35 shadow-sm" : "border-neutral-500/15 opacity-70"
      }`}
    >
      <div className="flex items-start gap-3">
        <input
          type="checkbox"
          checked={row.include}
          onChange={(e) => onChange({ include: e.target.checked })}
          aria-label="Include this promise"
          className="mt-2 size-4 shrink-0 accent-violet-500"
        />
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-2">
            <input
              value={row.text}
              onChange={(e) => onChange({ text: e.target.value })}
              aria-label="Promise text"
              className={`${field} min-w-0 flex-1 text-[14px] font-medium`}
            />
            <span
              className={`shrink-0 rounded-full px-2 py-0.5 text-[11px] font-semibold ${badge.cls}`}
              title={`Confidence ${Math.round(c.confidence * 100)}%`}
            >
              {badge.label} · {Math.round(c.confidence * 100)}%
            </span>
          </div>

          <div className="mt-1 flex flex-wrap items-center gap-2 text-[12.5px]">
            <label className="flex items-center gap-1 text-neutral-500">
              👤
              <input
                value={row.person}
                placeholder="Person"
                onChange={(e) => onChange({ person: e.target.value, personEdited: true })}
                className={`${field} w-36 text-neutral-800 dark:text-neutral-200`}
              />
            </label>
            <label className="flex items-center gap-1 text-neutral-500">
              📅
              <input
                type="datetime-local"
                value={row.due}
                onChange={(e) => onChange({ due: e.target.value })}
                className={`${field} text-neutral-800 dark:text-neutral-200`}
              />
            </label>
            {row.due && (
              <button className="text-[11.5px] text-neutral-400 hover:text-neutral-700" onClick={() => onChange({ due: "" })}>
                clear date
              </button>
            )}
          </div>

          <p className="mt-1.5 px-1.5 text-[11.5px] text-neutral-500">
            {byMe ? "You" : c.sender} · {formatSent(c.sent_at)} · matched{" "}
            <mark className="rounded bg-violet-500/12 px-1 text-violet-700 dark:text-violet-300">{c.matched_phrase}</mark>
          </p>
          <p className="mt-0.5 line-clamp-2 px-1.5 text-[11.5px] text-neutral-400 italic" title={c.context}>
            “{c.context}”
          </p>
        </div>
      </div>
    </li>
  );
}
