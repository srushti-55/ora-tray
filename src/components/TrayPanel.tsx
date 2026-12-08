// Tray popover: open promises grouped into Overdue / Today / Upcoming.
// Refreshes on events from Rust (window shown, DB changed); it never polls.
import { useCallback, useEffect, useMemo, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  api,
  CAPTURE_SHORTCUT_LABEL,
  errorMessage,
  onPromisesChanged,
  onWindowShown,
  subscribe,
  type OraPromise,
  type SnoozeOption,
} from "../lib/api";
import { formatDue, formatOverdue, groupPromises } from "../lib/time";
import { CheckIcon, ClockIcon, ImportIcon, PlusIcon, SyncIcon } from "./icons";

const LABEL = "tray-panel";

export function TrayPanel() {
  const [open, setOpen] = useState<OraPromise[]>([]);
  /** Ticked this session: still shown (struck through) so a mis-click can be undone. */
  const [justDone, setJustDone] = useState<Map<string, OraPromise>>(new Map());
  const [now, setNow] = useState(() => new Date());
  const [loaded, setLoaded] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [snoozeFor, setSnoozeFor] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      setOpen(await api.listOpenPromises());
      setNow(new Date());
    } catch (e) {
      setNotice(errorMessage(e));
    } finally {
      setLoaded(true);
    }
  }, []);

  useEffect(() => {
    void load();
    const offChanged = subscribe(onPromisesChanged(() => void load()));
    const offShown = subscribe(
      onWindowShown(LABEL, () => {
        setJustDone(new Map());
        setSnoozeFor(null);
        setNotice(null);
        void load();
      }),
    );
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") void getCurrentWindow().hide();
    };
    window.addEventListener("keydown", onKey);
    return () => {
      offChanged();
      offShown();
      window.removeEventListener("keydown", onKey);
    };
  }, [load]);

  const visible = useMemo(() => {
    const openIds = new Set(open.map((p) => p.id));
    return [...open, ...[...justDone.values()].filter((p) => !openIds.has(p.id))];
  }, [open, justDone]);
  const groups = useMemo(() => groupPromises(visible, now), [visible, now]);
  const overdueCount = groups.overdue.filter((p) => !justDone.has(p.id)).length;

  async function toggleDone(p: OraPromise) {
    const undo = justDone.has(p.id);
    setJustDone((m) => {
      const next = new Map(m);
      if (undo) next.delete(p.id);
      else next.set(p.id, p);
      return next;
    });
    try {
      await api.setPromiseDone(p.id, !undo);
    } catch (e) {
      setNotice(errorMessage(e));
      void load();
    }
  }

  async function snooze(p: OraPromise, option: SnoozeOption) {
    setSnoozeFor(null);
    try {
      await api.snoozePromise(p.id, option);
    } catch (e) {
      setNotice(errorMessage(e));
    }
  }

  const sections: { key: string; title: string; items: OraPromise[]; tone: Tone }[] = [
    { key: "overdue", title: "Overdue", items: groups.overdue, tone: "overdue" },
    { key: "today", title: "Today", items: groups.today, tone: "today" },
    { key: "upcoming", title: "Upcoming", items: groups.upcoming, tone: "upcoming" },
    { key: "someday", title: "No date", items: groups.someday, tone: "upcoming" },
  ];
  const openCount = open.length;

  return (
    <div className="h-screen p-2">
      <div className="panel-surface flex h-full flex-col overflow-hidden rounded-2xl">
        {/* Header */}
        <header className="flex items-center gap-3 px-4 pt-4 pb-3">
          <div className="min-w-0 flex-1">
            <h1 className="text-[15px] font-semibold tracking-tight text-neutral-900 dark:text-neutral-50">Promises</h1>
            <p className="text-[12px] text-neutral-500">
              {openCount === 0 ? "All clear" : `${openCount} open`}
              {overdueCount > 0 && <span className="text-rose-500"> · {overdueCount} overdue</span>}
            </p>
          </div>
          <button
            onClick={() => void api.openQuickCapture()}
            title={`Quick capture (${CAPTURE_SHORTCUT_LABEL})`}
            className="btn-icon bg-violet-500 text-white hover:bg-violet-600"
          >
            <PlusIcon />
          </button>
        </header>

        {/* List */}
        <main className="min-h-0 flex-1 overflow-y-auto px-2 pb-2">
          {loaded && visible.length === 0 ? (
            <EmptyState />
          ) : (
            sections
              .filter((s) => s.items.length > 0)
              .map((s) => (
                <section key={s.key} className="mb-1">
                  <h2
                    className={`sticky top-0 z-10 px-2 pt-2 pb-1 text-[11px] font-semibold tracking-wide uppercase backdrop-blur-sm ${toneHeading[s.tone]}`}
                  >
                    {s.title} <span className="font-normal opacity-60">{s.items.length}</span>
                  </h2>
                  <ul>
                    {s.items.map((p) => (
                      <PromiseRow
                        key={p.id}
                        promise={p}
                        tone={s.tone}
                        now={now}
                        done={justDone.has(p.id)}
                        snoozeOpen={snoozeFor === p.id}
                        onToggleDone={() => void toggleDone(p)}
                        onSnoozeMenu={() => setSnoozeFor((id) => (id === p.id ? null : p.id))}
                        onSnooze={(o) => void snooze(p, o)}
                      />
                    ))}
                  </ul>
                </section>
              ))
          )}
        </main>

        {/* Footer */}
        <footer className="flex items-center gap-2 border-t border-neutral-500/10 px-3 py-2.5">
          <button
            onClick={() => void api.openImport().catch((e) => setNotice(errorMessage(e)))}
            className="btn-ghost"
            title="Import promises from a WhatsApp chat or emails"
          >
            <ImportIcon className="size-3.5" /> Import
          </button>
          <button
            onClick={() => void api.openSync().catch((e) => setNotice(errorMessage(e)))}
            className="btn-ghost"
            title="Sync promises between your devices, end-to-end encrypted"
          >
            <SyncIcon className="size-3.5" /> Sync
          </button>
          <span className="ml-auto truncate text-[11px] text-neutral-400">
            {notice ?? (
              <>
                <kbd className="kbd">{CAPTURE_SHORTCUT_LABEL}</kbd> to capture
              </>
            )}
          </span>
        </footer>
      </div>
    </div>
  );
}

type Tone = "overdue" | "today" | "upcoming";

const toneHeading: Record<Tone, string> = {
  overdue: "text-rose-500",
  today: "text-violet-600 dark:text-violet-400",
  upcoming: "text-neutral-500",
};

function PromiseRow(props: {
  promise: OraPromise;
  tone: Tone;
  now: Date;
  done: boolean;
  snoozeOpen: boolean;
  onToggleDone: () => void;
  onSnoozeMenu: () => void;
  onSnooze: (o: SnoozeOption) => void;
}) {
  const { promise: p, tone, now, done, snoozeOpen } = props;
  return (
    <li className="group relative">
      <div className="flex items-start gap-3 rounded-xl px-2 py-2 transition-colors hover:bg-neutral-500/8">
        <button
          onClick={props.onToggleDone}
          role="checkbox"
          aria-checked={done}
          title={done ? "Undo" : "Mark done"}
          className={`mt-0.5 grid size-[18px] shrink-0 place-items-center rounded-full border-[1.5px] transition-all ${
            done
              ? "border-emerald-500 bg-emerald-500 text-white"
              : "border-neutral-300 text-transparent hover:border-emerald-500 hover:text-emerald-500 dark:border-neutral-600"
          }`}
        >
          <CheckIcon className="size-3" strokeWidth={3} />
        </button>

        <div className={`min-w-0 flex-1 transition-opacity ${done ? "opacity-45" : ""}`}>
          <p
            className={`text-[13.5px] leading-snug text-neutral-800 dark:text-neutral-100 ${done ? "line-through" : ""}`}
          >
            {p.text}
          </p>
          <div className="mt-0.5 flex flex-wrap items-center gap-x-2 text-[11.5px] text-neutral-500">
            {p.person && <span>👤 {p.person}</span>}
            {p.due_at !== null && (
              <span className={tone === "overdue" && !done ? "font-medium text-rose-500" : ""}>
                📅 {formatDue(p.due_at, now)}
                {tone === "overdue" && !done && ` · ${formatOverdue(p.due_at, now)}`}
              </span>
            )}
          </div>
        </div>

        {!done && (
          <button
            onClick={props.onSnoozeMenu}
            title="Snooze"
            aria-expanded={snoozeOpen}
            className={`btn-icon size-7 text-neutral-400 hover:bg-neutral-500/10 hover:text-neutral-700 dark:hover:text-neutral-200 ${
              snoozeOpen ? "bg-neutral-500/10 opacity-100" : "opacity-0 group-hover:opacity-100 focus:opacity-100"
            }`}
          >
            <ClockIcon className="size-[15px]" />
          </button>
        )}
      </div>

      {snoozeOpen && (
        <div className="mx-2 mb-1 ml-9 flex gap-1.5 animate-pop">
          {(
            [
              ["hour", "1 hour"],
              ["tomorrow", "Tomorrow 9:00"],
              ["next_week", "Next week"],
            ] as const
          ).map(([option, label]) => (
            <button key={option} onClick={() => props.onSnooze(option)} className="btn-chip">
              {label}
            </button>
          ))}
        </div>
      )}
    </li>
  );
}

function EmptyState() {
  return (
    <div className="flex h-full flex-col items-center justify-center gap-2 px-8 text-center">
      <div className="text-3xl">🌿</div>
      <p className="text-[13.5px] font-medium text-neutral-700 dark:text-neutral-200">No open promises</p>
      <p className="text-[12px] text-neutral-500">
        Press <kbd className="kbd">{CAPTURE_SHORTCUT_LABEL}</kbd> anywhere to capture one.
      </p>
    </div>
  );
}
