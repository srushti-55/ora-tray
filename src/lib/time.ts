// Local-time presentation of `due_at` (Unix seconds, UTC). Rust stores UTC; only the UI
// converts to the user's locale and timezone.
import type { OraPromise } from "./api";

const DAY_MS = 86_400_000;

function startOfDay(d: Date): number {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
}

/** Whole calendar days from `now` to `d` (DST-safe). */
export function calendarDayDiff(d: Date, now: Date): number {
  return Math.round((startOfDay(d) - startOfDay(now)) / DAY_MS);
}

const timeFmt = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", hour12: false });
const weekdayFmt = new Intl.DateTimeFormat(undefined, { weekday: "short" });
const dateFmt = new Intl.DateTimeFormat(undefined, { weekday: "short", day: "numeric", month: "short" });
const dateYearFmt = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", year: "numeric" });

/** "Today, 17:00" · "Tomorrow, 09:00" · "Fri, 17:00" · "Mon 21 Dec, 09:00" · "3 Jan 2027, 17:00" */
export function formatDue(dueAt: number, now: Date = new Date()): string {
  const d = new Date(dueAt * 1000);
  const time = timeFmt.format(d);
  const diff = calendarDayDiff(d, now);
  if (diff === 0) return `Today, ${time}`;
  if (diff === 1) return `Tomorrow, ${time}`;
  if (diff === -1) return `Yesterday, ${time}`;
  if (diff > 1 && diff < 7) return `${weekdayFmt.format(d)}, ${time}`;
  if (d.getFullYear() === now.getFullYear()) return `${dateFmt.format(d)}, ${time}`;
  return `${dateYearFmt.format(d)}, ${time}`;
}

/** "5m late" · "3h late" · "2d late" */
export function formatOverdue(dueAt: number, now: Date = new Date()): string {
  const mins = Math.max(1, Math.floor((now.getTime() - dueAt * 1000) / 60_000));
  if (mins < 60) return `${mins}m late`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours}h late`;
  return `${Math.floor(hours / 24)}d late`;
}

export interface Groups {
  overdue: OraPromise[];
  today: OraPromise[];
  upcoming: OraPromise[];
  /** No due date. */
  someday: OraPromise[];
}

/** Overdue / Today / Upcoming, each sorted by due date; undated ones go to `someday`. */
export function groupPromises(list: OraPromise[], now: Date = new Date()): Groups {
  const groups: Groups = { overdue: [], today: [], upcoming: [], someday: [] };
  const nowS = now.getTime() / 1000;
  for (const p of list) {
    if (p.due_at === null) groups.someday.push(p);
    else if (p.due_at < nowS) groups.overdue.push(p);
    else if (calendarDayDiff(new Date(p.due_at * 1000), now) === 0) groups.today.push(p);
    else groups.upcoming.push(p);
  }
  const byDue = (a: OraPromise, b: OraPromise) => (a.due_at ?? 0) - (b.due_at ?? 0);
  groups.overdue.sort(byDue);
  groups.today.sort(byDue);
  groups.upcoming.sort(byDue);
  groups.someday.sort((a, b) => b.created_at - a.created_at);
  return groups;
}

const pad = (n: number) => String(n).padStart(2, "0");

/** Unix seconds → value for `<input type="datetime-local">` (local time). */
export function toLocalInput(ts: number | null): string {
  if (ts === null) return "";
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** `datetime-local` value → Unix seconds, or null when empty/invalid. */
export function fromLocalInput(value: string): number | null {
  if (!value) return null;
  const ms = new Date(value).getTime(); // no "Z": parsed as local time
  return Number.isNaN(ms) ? null : Math.floor(ms / 1000);
}

const sentFmt = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit", hour12: false });
export function formatSent(ts: number): string {
  return sentFmt.format(new Date(ts * 1000));
}
