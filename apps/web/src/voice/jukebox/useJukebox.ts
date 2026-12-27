// The strip's view of the tab's one jukebox (session.ts) for its channel.
import { useEffect, useState, useSyncExternalStore } from 'react';
import { httpJukeboxApi } from './api';
import type { JukeboxController, JukeboxSnapshot } from './controller';
import { jukeboxController, releaseJukebox } from './session';
import type { JukeboxApi } from './types';

export interface UseJukebox {
  snapshot: JukeboxSnapshot;
  controller: JukeboxController | null;
}

const OFF: JukeboxSnapshot = { state: null, status: 'off', driftMs: null };
const NOOP = () => () => undefined;

export function useJukebox(
  channelId: string | undefined,
  api: JukeboxApi = httpJukeboxApi,
): UseJukebox {
  const [controller, setController] = useState<JukeboxController | null>(null);

  useEffect(() => setController(jukeboxController(api)), [api]);
  useEffect(() => {
    if (!controller || !channelId) return;
    return () => releaseJukebox(controller, channelId);
  }, [controller, channelId]);

  const snapshot = useSyncExternalStore(
    controller ? controller.subscribe : NOOP,
    controller ? controller.getSnapshot : () => OFF,
    () => OFF,
  );
  // Listening to another channel's jukebox reads as off here.
  return { snapshot: controller?.channel === channelId ? snapshot : OFF, controller };
}
