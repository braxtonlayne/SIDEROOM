/**
 * This browser's side of Web Push, without the server client: small because `signOutPurge` is in the app's first
 * load. The device key holds the account that turned notifications on here (`1` before that was recorded).
 */
const DEVICE_KEY = 'sr.push.device';

let ended = false;

/** The session ended on this page: nothing may subscribe again. */
export const pushSessionEnded = () => ended;

export function pushOwner(): string | null {
  try {
    return localStorage.getItem(DEVICE_KEY);
  } catch {
    return null;
  }
}

export function setPushOwner(owner: string | null): void {
  try {
    if (owner === null) localStorage.removeItem(DEVICE_KEY);
    else localStorage.setItem(DEVICE_KEY, owner);
  } catch {
    /* not persisted */
  }
}

/** Never rejects: without push, or with a browser that refuses, the server still stops sending (D-1060). */
export async function dropLocalPush(): Promise<void> {
  try {
    const reg = await navigator.serviceWorker?.getRegistration();
    await (await reg?.pushManager?.getSubscription())?.unsubscribe();
  } catch {
    /* nothing to drop */
  }
}

/**
 * Sign-out: unsubscribe, keeping who had notifications on so their next sign-in registers again. An unrecorded
 * owner is forgotten, so another account is never subscribed in their place. A slow browser is not waited for, and
 * one where nobody turned notifications on is not asked at all.
 */
export function endPushSession(): Promise<void> {
  ended = true;
  const owner = pushOwner();
  if (!owner) return Promise.resolve();
  if (owner === '1') setPushOwner(null);
  return Promise.race([dropLocalPush(), new Promise<void>((done) => setTimeout(done, 2000))]);
}

/** Tests only. */
export function resetPushSession(): void {
  ended = false;
}
