// The viewer's own subtitle and audio choice in a party (nothing is sent to the others).
import { DropdownMenu, type MenuEntry } from '@sideroom/ui';
import type { ReactElement } from 'react';
import { playerSession, usePlayer } from '../cinema/player/session';
import { useT } from '../i18n';

export function TrackMenu() {
  const tr = useT();
  const s = playerSession();
  const tracks = usePlayer((x) => x.info?.subtitle_tracks);
  const subtitleId = usePlayer((x) => x.subtitleId);
  const audioTracks = usePlayer((x) => x.audioTracks);
  const audioId = usePlayer((x) => x.audioId);

  const items: MenuEntry[] = [];
  if (tracks?.length)
    items.push({
      type: 'radio-group',
      label: tr('cinema.controls.subtitles'),
      value: subtitleId ?? 'off',
      onValueChange: (v) => void s.setSubtitle(v === 'off' ? null : v),
      options: [
        { value: 'off', label: tr('cinema.controls.off') },
        ...tracks.map((t) => ({
          value: t.id,
          label: t.forced ? tr('cinema.controls.forced', { label: t.label }) : t.label,
        })),
      ],
    });
  if (audioTracks.length > 1)
    items.push({
      type: 'radio-group',
      label: tr('cinema.controls.audio'),
      value: audioId ?? '',
      onValueChange: (v) => s.setAudioTrack(v),
      options: audioTracks.map((t) => ({ value: t.id, label: t.label })),
    });
  if (!items.length) return null;

  const label = tracks?.length ? tr('watchparty.controls.captions') : tr('cinema.controls.audio');
  const menu = tracks?.length ? tr('cinema.controls.subtitles') : tr('cinema.controls.audio');
  const trigger: ReactElement<{ onClick?: () => void }> = (
    <button type="button" className="wp-btn wp-btn-text">
      {label}
    </button>
  );
  return <DropdownMenu trigger={trigger} items={items} label={menu} placement="top-end" />;
}
