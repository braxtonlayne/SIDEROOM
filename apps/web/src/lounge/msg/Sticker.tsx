import { Tooltip } from '@sideroom/ui';
import { useState } from 'react';
import { apiFetch } from '../../api/client';
import { useT } from '../../i18n';
import { useSavedPrefs } from '../../settings/user/prefs';
import type { StickerItem } from '../data';
import { createSignedUrlCache, useSignedUrl, type SignedUrlResponse } from './signedUrl';
import { useAnimatedSrc } from './staticFrame';

const cache = createSignedUrlCache();
const keyOf = (guildId: string | undefined, id: string) => `${guildId ?? ''}:${id}`;

/** Signed CDN URL of a guild sticker (cached until shortly before it ends; null when it cannot be resolved). */
export function stickerUrl(guildId: string | undefined, id: string): Promise<string | null> {
  // A guild's own sticker, else a default-pack sticker (platform sticker, no server of its own, D-289).
  return cache.get(keyOf(guildId, id), () =>
    (guildId
      ? apiFetch<SignedUrlResponse>(`/guilds/${guildId}/stickers/${id}/url?size=256`, {
          retries: 0,
        })
      : Promise.reject(new Error('no server'))
    ).catch(() => apiFetch<SignedUrlResponse>(`/stickers/${id}/url?size=256`, { retries: 0 })),
  );
}

/** Test hook. */
export const resetStickerCache = () => cache.clear();

/** A sticker in a message (LNG-MSGUI-020): PNG/APNG/GIF render as images, with the name as tooltip. */
export function Sticker({
  sticker,
  guildId,
}: {
  sticker: StickerItem;
  guildId: string | undefined;
}) {
  const t = useT();
  const url = useSignedUrl(cache, keyOf(guildId, sticker.id), () =>
    stickerUrl(guildId, sticker.id),
  );
  const [active, setActive] = useState(false);
  const shown = useAnimatedSrc(url, useSavedPrefs().stickerAnimation, active);
  return (
    <Tooltip content={sticker.name}>
      <span
        className="lng-sticker"
        tabIndex={0}
        onMouseEnter={() => setActive(true)}
        onMouseLeave={() => setActive(false)}
        onFocus={() => setActive(true)}
        onBlur={() => setActive(false)}
      >
        {shown ? (
          <img
            src={shown}
            alt={t('lounge.sticker.label', { name: sticker.name })}
            width={160}
            height={160}
          />
        ) : (
          <span
            className="lng-sticker-ph"
            role="img"
            aria-label={t('lounge.sticker.label', { name: sticker.name })}
          />
        )}
      </span>
    </Tooltip>
  );
}
