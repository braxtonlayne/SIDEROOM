import { afterEach, describe, expect, it } from 'vitest';
import { resetStore, useStore } from '../../store';
import { applyCallEvent, resetCalls } from '../calls';

// VOICE-5: a session that connects while a DM call runs learns who is in it from `CALL_CREATE`.
describe('the voice states of a running call', () => {
  afterEach(() => {
    resetCalls();
    resetStore();
  });

  const inCall = () => Object.keys(useStore.getState().voiceStates['@me'] ?? {}).sort();

  it('go into the store with CALL_CREATE and leave it with CALL_DELETE', () => {
    applyCallEvent('CALL_CREATE', {
      channel_id: 'd1',
      ringing: [],
      voice_states: [
        { user_id: '2', channel_id: 'd1', session_id: 's2' },
        { user_id: '3', channel_id: 'd1', session_id: 's3' },
      ],
    });
    expect(inCall()).toEqual(['2', '3']);
    expect(useStore.getState().voiceStates['@me']?.['2']?.channel_id).toBe('d1');
    // A newer snapshot replaces the older one for that call.
    applyCallEvent('CALL_CREATE', {
      channel_id: 'd1',
      ringing: [],
      voice_states: [{ user_id: '2', channel_id: 'd1' }],
    });
    expect(inCall()).toEqual(['2']);
    applyCallEvent('CALL_DELETE', { channel_id: 'd1' });
    expect(inCall()).toEqual([]);
  });
});
