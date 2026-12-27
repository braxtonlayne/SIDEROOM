import { useToast, type MenuEntry } from '@sideroom/ui';
import { useMemo } from 'react';
import { apiFetch } from '../../api/client';
import { useT } from '../../i18n';
import { useStore } from '../../store';
import type { Message as ApiMessage } from '../../store/types';
import type { Message } from '../data';

const ANNOUNCEMENT = 5;
/** Message flags: already published (1), or itself a published copy (2). */
const PUBLISHED_OR_COPY = 1 | 2;

/**
 * "Publish" in a message's menu (LNG-CHN-004): sends a message of an announcement channel to the channels
 * that follow it. Offered to its author and to people who may manage messages; the server decides.
 */
export function usePublishEntry(m: Message, isOwn: boolean, canManage: boolean): MenuEntry | null {
  const t = useT();
  const toast = useToast();
  const unpublished = useStore(
    (s) =>
      s.channels[m.channelId]?.type === ANNOUNCEMENT &&
      ((s.messages[m.id]?.flags ?? 0) & PUBLISHED_OR_COPY) === 0,
  );
  // A plain message (0) or a reply (19); the server refuses system messages.
  const allowed =
    unpublished &&
    (isOwn || canManage) &&
    !m.pending &&
    !m.failed &&
    !m.ephemeral &&
    (!m.type || m.type === 19);
  return useMemo(() => {
    if (!allowed) return null;
    const publish = async () => {
      try {
        const updated = await apiFetch<ApiMessage>(
          `/channels/${m.channelId}/messages/${m.id}/crosspost`,
          { method: 'POST' },
        );
        useStore.getState().applyDispatch('MESSAGE_UPDATE', updated);
        toast.show({ title: t('p116e.publish.done'), variant: 'success' });
      } catch {
        toast.show({ title: t('p116e.publish.failed'), variant: 'danger' });
      }
    };
    return { label: t('p116e.publish.menu'), onSelect: () => void publish() };
  }, [allowed, m.channelId, m.id, t, toast]);
}
