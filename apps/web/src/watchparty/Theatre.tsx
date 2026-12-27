// The theatre (WP-FE-002): the shared player on the left, Chat / Queue / People on the right, the control bar
// below the picture. The <video> belongs to the Cinema player session; the theatre only attaches it to its stage
// and hands it to the mini player when the viewer leaves, so playback and the voice call carry on.
import { Badge, Button, Icon, Modal, Tabs } from '@sideroom/ui';
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { canFullscreen, toggleFullscreen } from '../cinema/player/device';
import { playerSession } from '../cinema/player/session';
import { useT } from '../i18n';
import { httpPartyApi } from './api';
import { ChatPanel } from './ChatPanel';
import { ControlBar } from './ControlBar';
import { ExternalStage } from './ExternalStage';
import { GestureButton, MediaError, ReactionsOverlay, ReadyCheck, WaitingBanner } from './Overlays';
import { PeoplePanel } from './PeoplePanel';
import { PickMedia } from './PickMedia';
import { QueuePanel } from './QueuePanel';
import { partyController, useParty } from './runtime';
import { ShareDialog } from './ShareDialog';
import { WebcamBubbles } from './WebcamBubbles';
import { clock } from './sync';
import './watchparty.css';

export function Theatre({ onExit }: { onExit: () => void }) {
  const tr = useT();
  const s = playerSession();
  const c = partyController();
  const rootRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const party = useParty((x) => x.party);
  const notice = useParty((x) => x.notice);
  const drift = useParty((x) => x.driftMs);
  const [tab, setTab] = useState('chat');
  const [share, setShare] = useState(false);
  const [confirmEnd, setConfirmEnd] = useState(false);

  // The session owns the element: attach on mount, hand it to the mini player on the way out.
  useLayoutEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    s.attach(stage);
    s.setMode('full');
    return () => {
      s.detach(stage);
      // A link outside the catalog has no mini player: leaving the theatre stops its frame or element.
      const kind = c.state.party?.media?.kind ?? 'cinema';
      if (c.state.status === 'active' && kind === 'cinema') s.setMode('mini');
    };
  }, [s, c]);

  useEffect(() => {
    if (!notice) return;
    const t = setTimeout(() => c.clearNotice(), 4000);
    return () => clearTimeout(t);
  }, [notice, c]);

  const fullscreen = useCallback(
    () =>
      toggleFullscreen(
        (rootRef.current?.closest('[data-theme]') as HTMLElement | null) ?? rootRef.current,
        rootRef.current?.querySelector('video') ?? null,
      ),
    [],
  );

  if (!party) return null;
  const you = party.you;
  const media = party.media;
  const external = !!media && (media.kind === 'embed' || media.kind === 'direct');
  // An iPhone can only fill the screen with a video element, which a provider's frame does not give us.
  const fullscreenable = canFullscreen(media?.kind !== 'embed');
  const leave = async () => {
    await c.close({ leave: true });
    s.close();
    onExit();
  };
  const end = async () => {
    await httpPartyApi.end(party.id).catch(() => undefined);
    await c.close();
    s.close();
    onExit();
  };

  return (
    <div ref={rootRef} className="wp-root">
      <header className="wp-top">
        <Button
          variant="ghost"
          iconOnly
          aria-label={tr('watchparty.theatre.leaveTheatre')}
          onClick={onExit}
        >
          <Icon name="close" size={20} />
        </Button>
        <div className="wp-titleblock">
          <h1 className="wp-title">{media?.title ?? tr('watchparty.empty.theatreTitle')}</h1>
          {media?.episode_label && <p className="wp-sub">{media.episode_label}</p>}
        </div>
        <Badge variant="accent">
          {tr('watchparty.theatre.watching', { n: party.participants.length })}
        </Badge>
        {media?.age_restricted && <Badge variant="danger">18+</Badge>}
        <span className="wp-spacer" />
        <Button size="sm" variant="secondary" onClick={() => setShare(true)}>
          {tr('watchparty.theatre.invite')}
        </Button>
        {you?.can_manage && (
          <Button size="sm" variant="danger" onClick={() => setConfirmEnd(true)}>
            {tr('watchparty.theatre.endParty')}
          </Button>
        )}
        <Button size="sm" variant="ghost" onClick={() => void leave()}>
          {tr('watchparty.theatre.leave')}
        </Button>
      </header>

      <div className="wp-body">
        <section className="wp-stage-wrap" aria-label={tr('watchparty.theatre.sharedPlayer')}>
          <div ref={stageRef} className={external ? 'wp-stage wp-stage-off' : 'wp-stage'} />
          {external && (
            <div className="wp-ext">
              <ExternalStage />
            </div>
          )}
          {!media && <PickMedia />}
          {media && <MediaError />}
          <WebcamBubbles />
          <ReactionsOverlay />
          <WaitingBanner />
          <GestureButton />
          <ReadyCheck />
          {notice && (
            <p className="wp-notice" role="status">
              {notice}
            </p>
          )}
          <ControlBar
            onFullscreen={fullscreen}
            canFullscreen={fullscreenable}
            onShare={() => setShare(true)}
          />
          <p className="wp-sr-only" role="status">
            {tr(
              party.playback.playing
                ? 'watchparty.theatre.playingAt'
                : party.playback.auto_paused
                  ? 'watchparty.theatre.waitingAt'
                  : 'watchparty.theatre.pausedAt',
              { pos: clock(party.playback.expected_position_ms) },
            )}
          </p>
          <p className="wp-drift" aria-hidden="true" data-testid="drift">
            {Math.abs(drift) >= 250 ? `${drift > 0 ? '+' : ''}${drift} ms` : ''}
          </p>
        </section>

        <aside className="wp-panel" aria-label={tr('watchparty.theatre.panel')}>
          <Tabs
            label={tr('watchparty.theatre.panel')}
            value={tab}
            onValueChange={setTab}
            items={[
              { id: 'chat', label: tr('watchparty.theatre.tabChat'), content: <ChatPanel /> },
              {
                id: 'queue',
                label: party.queue.length
                  ? tr('watchparty.theatre.tabQueueCount', { n: party.queue.length })
                  : tr('watchparty.theatre.tabQueue'),
                content: <QueuePanel />,
              },
              { id: 'people', label: tr('watchparty.theatre.tabPeople'), content: <PeoplePanel /> },
            ]}
          />
        </aside>
      </div>

      <ShareDialog open={share} onClose={() => setShare(false)} party={party} />
      <Modal
        open={confirmEnd}
        onClose={() => setConfirmEnd(false)}
        title={tr('watchparty.theatre.endTitle')}
        description={tr('watchparty.theatre.endDescription')}
        size="sm"
        footer={
          <>
            <Button variant="ghost" onClick={() => setConfirmEnd(false)}>
              {tr('watchparty.theatre.keepWatching')}
            </Button>
            <Button variant="danger" onClick={() => void end()}>
              {tr('watchparty.theatre.endParty')}
            </Button>
          </>
        }
      />
    </div>
  );
}
