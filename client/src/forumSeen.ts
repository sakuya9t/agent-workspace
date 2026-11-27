import { useSyncExternalStore } from "react";

/**
 * The newest workspace-forum post this browser has shown, per daemon and
 * workspace. The right panel's forum button compares it with the forum's
 * `latest_post_id` to show a "new posts" dot; opening the forum moves it.
 *
 * Per browser rather than on the daemon: the daemon tracks what each *agent*
 * has read, but a user may look from a laptop and a phone, and "new to this
 * screen" is the useful answer for both.
 */

const KEY = "asm.forumSeen";

type Seen = Record<string, number>;

const listeners = new Set<() => void>();
let cache: Seen | null = null;

function load(): Seen {
  if (cache) return cache;
  try {
    const parsed: unknown = JSON.parse(localStorage.getItem(KEY) ?? "{}");
    cache = parsed && typeof parsed === "object" ? (parsed as Seen) : {};
  } catch {
    cache = {};
  }
  return cache;
}

const slot = (baseUrl: string, workspaceId: string) => `${baseUrl}|${workspaceId}`;

export function forumSeen(baseUrl: string, workspaceId: string): number {
  return load()[slot(baseUrl, workspaceId)] ?? 0;
}

/** Record that posts up to `postId` have been shown. Never moves backwards. */
export function markForumSeen(baseUrl: string, workspaceId: string, postId: number) {
  const seen = load();
  const k = slot(baseUrl, workspaceId);
  if ((seen[k] ?? 0) >= postId) return;
  cache = { ...seen, [k]: postId };
  try {
    localStorage.setItem(KEY, JSON.stringify(cache));
  } catch {
    // Private mode / full storage: the dot just reappears next visit.
  }
  listeners.forEach((l) => l());
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useForumSeen(baseUrl: string, workspaceId: string | null | undefined): number {
  return useSyncExternalStore(subscribe, () =>
    workspaceId ? forumSeen(baseUrl, workspaceId) : 0,
  );
}
