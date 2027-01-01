// Signed CDN URLs of custom emoji and stickers last one hour (expressions.rs, URL_TTL_SECS). A URL is cached
// with its end time and fetched again a few minutes early, so a long session never draws an expired link (410).
import { useEffect, useRef, useState } from 'react';

export interface SignedUrlResponse {
  url: string;
  /** Unix seconds. */
  expires_at?: number;
}

const TTL_MS = 60 * 60_000;
const EARLY_MS = 5 * 60_000;

/** How long the URL may be trusted from now. A device clock that is far off must not make it look dead. */
function lifetime(expiresAt: number | undefined): number {
  const left = expiresAt === undefined ? TTL_MS : expiresAt * 1000 - Date.now();
  return left >= 2 * EARLY_MS ? Math.min(left, TTL_MS) : TTL_MS;
}

interface Entry {
  url: Promise<string | null>;
  staleAt: number;
}

export interface SignedUrlCache {
  /** The URL for `key`, fetched again once it is close to its end; null when it cannot be resolved. */
  get(key: string, fetcher: () => Promise<SignedUrlResponse>): Promise<string | null>;
  /** Milliseconds until `key` is fetched again, or null when nothing is cached. */
  staleIn(key: string): number | null;
  clear(): void;
}

export function createSignedUrlCache(): SignedUrlCache {
  const entries = new Map<string, Entry>();
  return {
    get(key, fetcher) {
      const hit = entries.get(key);
      if (hit && Date.now() < hit.staleAt) return hit.url;
      const entry: Entry = { url: Promise.resolve(null), staleAt: Number.POSITIVE_INFINITY };
      entry.url = fetcher()
        .then((r) => {
          entry.staleAt = Date.now() + lifetime(r.expires_at) - EARLY_MS;
          return r.url;
        })
        .catch(() => {
          if (entries.get(key) === entry) entries.delete(key);
          return null;
        });
      entries.set(key, entry);
      return entry.url;
    },
    staleIn(key) {
      const entry = entries.get(key);
      return entry && Number.isFinite(entry.staleAt) ? entry.staleAt - Date.now() : null;
    },
    clear: () => entries.clear(),
  };
}

/** The cached URL of `key`, replaced before it runs out while the caller stays on screen. */
export function useSignedUrl(
  cache: SignedUrlCache,
  key: string,
  load: () => Promise<string | null>,
): string | null {
  const [state, setState] = useState<{ key: string; url: string } | null>(null);
  const loadRef = useRef(load);
  loadRef.current = load;
  useEffect(() => {
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const run = () => {
      void loadRef.current().then((url) => {
        // A failed refresh keeps the last picture; the next mount tries again.
        if (!live || !url) return;
        setState({ key, url });
        const wait = cache.staleIn(key);
        if (wait !== null) timer = setTimeout(run, Math.max(wait, 1000));
      });
    };
    run();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [cache, key]);
  return state?.key === key ? state.url : null;
}
