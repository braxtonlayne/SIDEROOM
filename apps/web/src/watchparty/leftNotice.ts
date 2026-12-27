// "You left the watch party." (D-1075): which party the viewer left by starting something else. It is its own
// small store so the player pages can show it without loading the party code.
import { createStore } from 'zustand/vanilla';

export const leftParty = createStore<{ id: string | null }>(() => ({ id: null }));
