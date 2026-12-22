import type { Step } from './types/Step';

/** `40 s`, `12 min`, `1 h 5 min`, `3 d`. */
export function duration(seconds: number): string {
  const whole = Math.max(0, Math.floor(seconds));
  if (whole < 60) return `${whole} s`;
  const minutes = Math.floor(whole / 60);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) {
    const rest = minutes % 60;
    return rest === 0 || hours >= 10 ? `${hours} h` : `${hours} h ${rest} min`;
  }
  return `${Math.floor(hours / 24)} d`;
}

/** `just now`, `12 min ago`. */
export function ago(seconds: number): string {
  return seconds < 60 ? 'just now' : `${duration(seconds)} ago`;
}

/** The clock time of a moment, with the weekday when it is not today. */
export function clockTime(unixSeconds: number, now: number): string {
  const at = new Date(unixSeconds * 1000);
  const time = at.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  if (at.toDateString() === new Date(now * 1000).toDateString()) return time;
  return `${at.toLocaleDateString([], { weekday: 'short', day: 'numeric', month: 'short' })}, ${time}`;
}

export const stepName: Record<Step, string> = {
  implement: 'Implement',
  review: 'Review',
  ci: 'CI',
};

export function plural(count: number, one: string, many = `${one}s`): string {
  return `${count} ${count === 1 ? one : many}`;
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

/** The daemon's words as a sentence. */
export function sentence(text: string): string {
  const upper = capital(text);
  return /[.!?]$/.test(upper) ? upper : `${upper}.`;
}
