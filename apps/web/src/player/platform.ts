/**
 * D-1077: iPhone and iPad (every browser there is WebKit). A locked screen or the ringer switch silences Web
 * Audio, so music there plays the element directly and the equaliser and crossfade are not offered.
 * iPadOS calls itself a Mac, hence the touch check.
 */
export function isIosDevice(nav: Navigator | undefined = globalThis.navigator): boolean {
  if (!nav) return false;
  return (
    /iPad|iPhone|iPod/.test(nav.userAgent) ||
    (/Macintosh/.test(nav.userAgent) && nav.maxTouchPoints > 1)
  );
}

/** `navigator.audioSession` (Safari 16.4+): undefined everywhere else. */
export function iosAudioSession(): { type: string } | undefined {
  if (!isIosDevice()) return undefined;
  return (globalThis.navigator as Navigator & { audioSession?: { type: string } }).audioSession;
}
