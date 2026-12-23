import { Channel, invoke, isTauri } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { asError } from './format';
import type { Act } from './types/Act';
import type { ActError } from './types/ActError';
import type { AppState } from './types/AppState';
import type { Subject } from './types/Subject';
import type { TranscriptPage } from './types/TranscriptPage';
import type { TurnKind } from './types/TurnKind';

/** Everything the page asks of the app. This file is the only one that knows Tauri. */
export interface Core {
  /** Calls `onState` now and after every change. */
  watch(onState: (state: AppState) => void): Promise<void>;
  /** The project's id; without a path the owner picks the folder, `null` when they do not. */
  openFolder(path?: string): Promise<string | null>;
  closeProject(id: string): Promise<void>;
  /** `null` when it was carried out. */
  act(project: string, act: Act): Promise<ActError | null>;
  setAtOnce(n: number): Promise<void>;
  setNotifications(on: boolean): Promise<void>;
  pauseAll(): Promise<void>;
  resumeAll(): Promise<void>;
  quit(): Promise<void>;
  /**
   * Reads a transcript and what is written to it, until the returned function is called. One at
   * a time: the next one ends it, too.
   */
  follow(project: string, issue: number, file: string, onPage: (page: TranscriptPage) => void, onError: (text: string) => void): () => void;
  openLink(url: string): Promise<void>;
  /**
   * The app asks to show something: a clicked notification with the turn it told about, or
   * `afterhours <folder>` again.
   */
  onSelect(show: (project: string, subject: Subject, kind?: TurnKind) => void): void;
  /** A folder is held over the window (`true`), or left it or was dropped (`false`). */
  onDrag(over: (is: boolean) => void, dropped: (path: string) => void): void;
}

/** The app when the page runs in its window, else an invented one to try the page with. */
export async function connect(): Promise<Core> {
  return isTauri() ? app() : (await import('./core.fake')).fake();
}

function app(): Core {
  /** Counts the transcripts asked for, so a late answer of an old one is known as such. */
  let following = 0;
  return {
    watch(onState) {
      const channel = new Channel<AppState>();
      channel.onmessage = onState;
      return invoke('watch', { channel });
    },
    openFolder: async (path) => (await invoke<string | null>('open_folder', { path })) ?? null,
    closeProject: (id) => invoke('close_project', { id }),
    async act(project, act) {
      try {
        return (await invoke<ActError | null>('act', { project, act })) ?? null;
      } catch (error) {
        return asError(error);
      }
    },
    setAtOnce: (n) => invoke('set_at_once', { n }),
    setNotifications: (on) => invoke('set_notifications', { on }),
    pauseAll: () => invoke('pause_all'),
    resumeAll: () => invoke('resume_all'),
    quit: () => invoke('quit'),
    follow(project, issue, file, onPage, onError) {
      const mine = ++following;
      const channel = new Channel<TranscriptPage>();
      channel.onmessage = (page) => {
        if (mine === following) onPage(page);
      };
      invoke('follow', { project, issue, file, channel }).catch((error) => {
        if (mine === following) onError(asError(error).text);
      });
      return () => {
        if (mine !== following) return;
        // Nothing is shown from here on. Only when no other transcript follows at once is the
        // app told: `follow` ends the last one itself, and the two could overtake each other.
        const ended = ++following;
        setTimeout(() => {
          if (ended === following) invoke('unfollow').catch(() => {});
        }, 100);
      };
    },
    openLink: (url) => invoke('open_link', { url }),
    onSelect(show) {
      listen<{ project: string; subject: Subject; kind: TurnKind | null }>('select', ({ payload }) =>
        show(payload.project, payload.subject, payload.kind ?? undefined),
      ).catch((error) => console.error('no select events', error));
    },
    onDrag(over, dropped) {
      getCurrentWebview()
        .onDragDropEvent(({ payload }) => {
          over(payload.type === 'enter' || payload.type === 'over');
          if (payload.type === 'drop') payload.paths.forEach(dropped);
        })
        .catch((error) => console.error('no drag and drop', error));
    },
  };
}
