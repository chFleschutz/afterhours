import type { ActError } from './types/ActError';
import type { Pr } from './types/Pr';
import type { Step } from './types/Step';

// English texts with a 24-hour clock, whatever Windows is set to: the words are English, too.
const NUMBERS = new Intl.NumberFormat('en-US');
const TIME = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit' });
const DAY = new Intl.DateTimeFormat('en-GB', { weekday: 'short', day: 'numeric', month: 'short' });

/** `now`, `12 min`, `1 h 5 min`, `3 d`. */
export function duration(seconds: number): string {
  const minutes = Math.floor(Math.max(0, seconds) / 60);
  if (minutes < 1) return 'now';
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours >= 48) return `${Math.floor(hours / 24)} d`;
  const rest = minutes % 60;
  return rest === 0 || hours >= 10 ? `${hours} h` : `${hours} h ${rest} min`;
}

/** How long something took: `40 s`, else as {@link duration}. */
export function took(seconds: number): string {
  return seconds < 60 ? `${Math.max(0, Math.floor(seconds))} s` : duration(seconds);
}

/** `23:12`. */
export function clock(at: number): string {
  return TIME.format(at * 1000);
}

/** `Mon 21 Dec`. */
export function day(at: number): string {
  return DAY.format(at * 1000).replace(',', '');
}

/** `23:12` today, `yesterday, 23:12`, `Mon 21 Dec, 23:12` before that; the same for tomorrow. */
export function when(at: number, now: number): string {
  const days = daysBetween(at, now);
  if (days === 0) return clock(at);
  if (days === 1) return `yesterday, ${clock(at)}`;
  if (days === -1) return `tomorrow, ${clock(at)}`;
  return `${day(at)}, ${clock(at)}`;
}

/** Midnights between two moments; more than 0 when `at` is before `now`. */
function daysBetween(at: number, now: number): number {
  const midnight = (seconds: number) => new Date(seconds * 1000).setHours(0, 0, 0, 0);
  // Rounded: a day with a clock change has 23 or 25 hours.
  return Math.round((midnight(now) - midnight(at)) / 86_400_000);
}

export function count(value: number): string {
  return NUMBERS.format(value);
}

/** `Both`, `All 3`: every one of `value` things, for two or more. */
export function every(value: number): string {
  return value === 2 ? 'Both' : `All ${count(value)}`;
}

export function plural(value: number, one: string, many = `${one}s`): string {
  return `${count(value)} ${value === 1 ? one : many}`;
}

/** `+9,715 −460`. */
export function size(added: number, removed: number): string {
  return `+${count(added)} −${count(removed)}`;
}

export function prSize(pr: Pr): string {
  return `${plural(pr.files, 'file')}, ${size(pr.added, pr.removed)}`;
}

/** `#7`, `#7 and #9`, `#7, #9 and #12`. */
export function numbers(issues: number[]): string {
  const names = issues.map((issue) => `#${issue}`);
  const last = names.pop() ?? '';
  return names.length > 0 ? `${names.join(', ')} and ${last}` : last;
}

export function capital(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

/** The app's words as a sentence. */
export function sentence(text: string): string {
  const upper = capital(text.trim());
  return upper === '' || /[.!?…:]$/.test(upper) ? upper : `${upper}.`;
}

const STEPS: Record<Step, string> = { implement: 'Implement', review: 'Review', ci: 'CI', finish: 'Last tests', gate: 'Gate' };

/** A step this page does not know shows under its own name. */
export function stepName(step: Step): string {
  return STEPS[step] ?? capital(String(step));
}

/** `Review: Edit forces.cppm`; what the driver does itself, or waits for, says it alone. */
export function doing(step: Step, now: string | null): string {
  if (!now) return stepName(step);
  return /^(Waits|Prepares|Goes)\b/.test(now) ? now : `${stepName(step)}: ${now}`;
}

/** Whether the app opens this link; it opens nothing but GitHub and Claude. */
export function opens(url: string): boolean {
  return /^https:\/\/(github\.com|claude\.ai)\//.test(url);
}

/** A text cut at its `#123`s, so each can lead to its issue. `owner/name#123` is not one of this project. */
export function references(text: string): { text: string; issue: number | null }[] {
  return text
    .split(/(?<![\w.-])(#\d+)\b/)
    .filter((part) => part !== '')
    .map((part) => ({ text: part, issue: /^#\d+$/.test(part) ? Number(part.slice(1)) : null }));
}

/** What a failed command says, whatever it threw. */
export function asError(thrown: unknown): ActError {
  if (typeof thrown === 'object' && thrown !== null && 'text' in thrown && typeof thrown.text === 'string') {
    const kind = 'kind' in thrown ? (thrown.kind as ActError['kind']) : 'rejected';
    return { kind, text: thrown.text };
  }
  return { kind: 'rejected', text: sentence(thrown instanceof Error ? thrown.message : String(thrown)) };
}
