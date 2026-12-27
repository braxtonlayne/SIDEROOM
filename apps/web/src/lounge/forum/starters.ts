/** The preview of each forum post (its first message), kept until that message changes (p2-lounge-ui-13). */
import { create } from 'zustand';

export interface Starter {
  /** Id of the message the preview was made from. */
  id: string;
  text: string;
  thumb: string | null;
  /** Reactions on the opening message, all emoji together (LNG-FRM-003). */
  reactions: number;
}

interface Starters {
  /** `null`: the post has no message. A failed fetch is not stored, so it is tried again. */
  byThread: Record<string, Starter | null>;
  /** Bumped when a preview goes stale, so a shown card fetches again and drops an answer in flight. */
  stale: Record<string, number>;
  generation: number;
}

export const useStarters = create<Starters>()(() => ({ byThread: {}, stale: {}, generation: 0 }));

/** Forget every preview (sign-out, or after a gap in the live events). */
export function clearStarters(): void {
  useStarters.setState((s) => ({ byThread: {}, stale: {}, generation: s.generation + 1 }));
}

/** A message event in a thread: forget the preview if it may show something no longer true. */
export function dropStalePreview(event: string, data: Record<string, unknown>): void {
  const id = typeof data.channel_id === 'string' ? data.channel_id : '';
  if (!id) return;
  const s = useStarters.getState();
  const cached = s.byThread[id];
  if (event === 'MESSAGE_CREATE') {
    // A new reply changes nothing, unless there was no first message or an older one was restored.
    if (cached !== null && data.restored !== true) return;
  } else if (cached) {
    const hit =
      event === 'MESSAGE_DELETE_BULK'
        ? Array.isArray(data.ids) && data.ids.includes(cached.id)
        : data.id === cached.id;
    if (!hit) return;
  }
  const byThread = { ...s.byThread };
  delete byThread[id];
  useStarters.setState({ byThread, stale: { ...s.stale, [id]: (s.stale[id] ?? 0) + 1 } });
}
