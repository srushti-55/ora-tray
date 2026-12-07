// Spotlight-style capture bar. Parses on every keystroke; Enter saves, Escape closes.
import { useEffect, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { api, errorMessage, onWindowShown, subscribe, type ParsedCapture } from "../lib/api";
import { formatDue } from "../lib/time";
import { SparkIcon } from "./icons";

const LABEL = "quick-capture";
const PLACEHOLDERS = [
  "Send deck to Yash Friday 5pm",
  "Call mum tomorrow",
  "Review Priya's PR in 2 hours",
  "Invoice @Sam EOD",
];

export function QuickCapture() {
  const [input, setInput] = useState("");
  const [preview, setPreview] = useState<ParsedCapture | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [placeholder, setPlaceholder] = useState(PLACEHOLDERS[0]);
  const inputRef = useRef<HTMLInputElement>(null);
  const requestSeq = useRef(0);

  useEffect(
    () =>
      subscribe(
        onWindowShown(LABEL, () => {
          setError(null);
          setPlaceholder(PLACEHOLDERS[Math.floor(Math.random() * PLACEHOLDERS.length)]);
          inputRef.current?.focus();
          inputRef.current?.select();
        }),
      ),
    [],
  );

  async function updatePreview(value: string) {
    setInput(value);
    setError(null);
    const seq = ++requestSeq.current;
    if (!value.trim()) {
      setPreview(null);
      return;
    }
    try {
      const parsed = await api.previewQuickCapture(value);
      if (seq === requestSeq.current) setPreview(parsed); // drop out-of-order replies
    } catch (e) {
      if (seq === requestSeq.current) setError(errorMessage(e));
    }
  }

  async function save() {
    if (!input.trim() || saving) return;
    setSaving(true);
    try {
      await api.saveQuickCapture(input);
      requestSeq.current++;
      setInput("");
      setPreview(null);
      await getCurrentWindow().hide();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setSaving(false);
    }
  }

  function onKeyDown(e: KeyboardEvent<HTMLInputElement>) {
    if (e.key === "Enter") {
      e.preventDefault();
      void save();
    } else if (e.key === "Escape") {
      e.preventDefault();
      void getCurrentWindow().hide();
    }
  }

  const canSave = !!preview?.text && !saving;

  return (
    <div className="h-screen p-3">
      <div className="panel-surface flex flex-col overflow-hidden rounded-2xl">
        <div className="flex items-center gap-3 px-4 py-3.5">
          <SparkIcon className="size-5 shrink-0 text-violet-500" />
          <input
            ref={inputRef}
            autoFocus
            value={input}
            onChange={(e) => void updatePreview(e.target.value)}
            onKeyDown={onKeyDown}
            placeholder={placeholder}
            spellCheck={false}
            aria-label="Describe your promise"
            className="min-w-0 flex-1 bg-transparent text-[19px] font-light tracking-tight text-neutral-900 outline-none placeholder:text-neutral-400 dark:text-neutral-50 dark:placeholder:text-neutral-500"
          />
          <kbd
            className={`rounded-md px-1.5 py-0.5 text-[11px] font-medium transition-opacity ${
              canSave ? "bg-violet-500 text-white opacity-100" : "bg-neutral-500/10 text-neutral-500 opacity-60"
            }`}
          >
            ↵
          </kbd>
        </div>

        <div className="flex min-h-11 items-center gap-2 border-t border-neutral-500/10 px-4 py-2 text-[12.5px]">
          {error ? (
            <span className="text-rose-500">{error}</span>
          ) : preview ? (
            <PreviewPills preview={preview} />
          ) : (
            <span className="text-neutral-400 dark:text-neutral-500">
              Try a person (“to Yash”) and a time (“Friday 5pm”, “in 2 hours”, “EOD”).
            </span>
          )}
          <span className="ml-auto shrink-0 text-neutral-400 dark:text-neutral-500">esc to close</span>
        </div>
      </div>
    </div>
  );
}

function PreviewPills({ preview }: { preview: ParsedCapture }) {
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-1.5" aria-live="polite">
      {preview.text ? (
        <Pill className="max-w-64 bg-neutral-500/10 text-neutral-700 dark:text-neutral-200">
          <span className="truncate">{preview.text}</span>
        </Pill>
      ) : (
        <span className="text-neutral-400">What did you promise?</span>
      )}
      {preview.person && (
        <Pill className="bg-sky-500/12 text-sky-700 dark:text-sky-300">👤 {preview.person}</Pill>
      )}
      {preview.due_at !== null && (
        <Pill className="bg-violet-500/12 text-violet-700 dark:text-violet-300">📅 {formatDue(preview.due_at)}</Pill>
      )}
    </div>
  );
}

function Pill({ className = "", children }: { className?: string; children: ReactNode }) {
  return (
    <span className={`inline-flex items-center gap-1 rounded-full px-2.5 py-1 font-medium animate-pop ${className}`}>
      {children}
    </span>
  );
}
