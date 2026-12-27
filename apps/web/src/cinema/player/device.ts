// What the device can do with a <video>: iPhone has no element full screen and ignores a set volume.

interface WebkitVideo extends HTMLVideoElement {
  webkitEnterFullscreen?: () => void;
}

/** The only full screen an iPhone has: the video's own. */
const videoFullscreen = () =>
  typeof HTMLVideoElement !== 'undefined' && 'webkitEnterFullscreen' in HTMLVideoElement.prototype;

/** Whether a full screen button can do anything for a picture that is (or is not) a `<video>`. */
export function canFullscreen(hasVideo = true): boolean {
  if (typeof document === 'undefined') return false;
  return !!document.fullscreenEnabled || (hasVideo && videoFullscreen());
}

/** Leaves full screen, or enters it: the whole container where the browser can, else the video alone. */
export function toggleFullscreen(container: HTMLElement | null, video: HTMLVideoElement | null) {
  if (document.fullscreenElement) {
    void document.exitFullscreen();
    return;
  }
  if (document.fullscreenEnabled) {
    void container?.requestFullscreen?.();
    return;
  }
  try {
    (video as WebkitVideo | null)?.webkitEnterFullscreen?.();
  } catch {
    /* Safari refuses before the video's metadata has loaded; the next tap works. */
  }
}

/** iOS keeps `volume` at 1 whatever is written to it (mute still works), so a slider there does nothing. */
export function volumeAdjustable(): boolean {
  if (typeof document === 'undefined') return true;
  const probe = document.createElement('video');
  probe.volume = 0.5;
  return probe.volume === 0.5;
}
