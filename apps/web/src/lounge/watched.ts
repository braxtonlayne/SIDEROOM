/** Whether the viewer can see the chat right now: nothing is marked read while they cannot. */
import { createContext, useSyncExternalStore } from 'react';

/** False while the phone layout shows another pane than the chat. */
export const ChatPaneShown = createContext(true);

const subscribe = (onChange: () => void) => {
  document.addEventListener('visibilitychange', onChange);
  return () => document.removeEventListener('visibilitychange', onChange);
};

/** False while the tab is in the background or the window is minimised. */
export const usePageVisible = () =>
  useSyncExternalStore(subscribe, () => document.visibilityState !== 'hidden');
