// The iframe host of an Activity (DEV-ACT-004, hardened by ARC-SBX-001): a frame served from the Activity's own
// cookieless origin and the postMessage bridge to it. The sandbox is `allow-scripts allow-pointer-lock` and
// nothing else: no `allow-same-origin`, so the frame's origin is opaque (no cookies, no storage, no reach into
// this app or the Activity host's other documents), no forms, popups, modals or downloads. Networking, identity,
// storage and saving files all go through the validated bridge in host.ts. A strict `allow` list delegates
// nothing but full screen, and a message is believed only when it comes from this frame's window.
import { Button, Modal } from '@sideroom/ui';
import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react';
import type { ShelfObjectPick } from '@sideroom/embedded-app-sdk';
import { useT } from '../i18n';
import { useUsers } from '../lounge/data';
import { useVoiceParticipants } from '../voice/hooks';
import {
  activityBase,
  httpAssetsApi,
  httpOAuthApi,
  mintProxyToken,
  mintShelfObjectUrl,
} from './api';
import { createActivityHost, hostOf, OPAQUE_ORIGIN, type HostEnv, type VoicePerson } from './host';
import { createBridgeStorage, downloadBytes } from './bridgeStorage';
import { reportPresence } from './presence';
import { activityDataPort } from '../voice/dataPort';
import { bridgeFor, guestAwareData, guestParticipants, onGuestRoster } from './guestBridge';
import { GUEST_PLAY, restoreGuestBridge } from './ShareLinkDialog';
import { useStore } from '../store/store';
import type { ActivityInstance } from './types';
import { useTestDeployment } from '../testdeploy/flag';

type Ask = Parameters<HostEnv['confirm']>[0];

// D-466: the picker is its own chunk; nothing loads until a game asks the member to choose a file.
const ShelfPicker = lazy(() => import('./ShelfPicker'));

/** The whole sandbox: scripts and pointer lock. Never add `allow-same-origin`; a test pins this string. */
export const ACTIVITY_SANDBOX = 'allow-scripts allow-pointer-lock';

export function ActivityFrame({
  instance,
  channelName,
}: {
  instance: ActivityInstance;
  channelName: string;
}) {
  const t = useT();
  const users = useUsers();
  const frame = useRef<HTMLIFrameElement | null>(null);
  const [ask, setAsk] = useState<{ ask: Ask; answer: (ok: boolean) => void } | null>(null);
  // D-466: the open shelf picker (one at a time; the host refuses a second call while this is set).
  const [pick, setPick] = useState<{
    req: { accept: string[]; maxSize: number | null };
    done: (p: ShelfObjectPick | null) => void;
  } | null>(null);
  // OPS-TDEP-001: a test deployment serves the Activity from a path on this host (same sandbox, opaque origin).
  const sameHost = useTestDeployment((s) => s.on);
  const origin = useMemo(
    () => activityBase(instance.application_id, window.location, sameHost),
    [instance.application_id, sameHost],
  );

  // The host reads the latest instance and users through refs, so one host serves the frame's whole life.
  const latest = useRef({ instance, users, channelName });
  latest.current = { instance, users, channelName };

  const host = useMemo(
    () =>
      createActivityHost({
        origin,
        senderOrigin: OPAQUE_ORIGIN,
        applicationId: instance.application_id,
        instance: () => latest.current.instance,
        channel: () => ({
          id: latest.current.instance.channel_id,
          guild_id: latest.current.instance.guild_id,
          name: latest.current.channelName,
        }),
        users: (ids) =>
          ids.flatMap((id) => {
            const u = latest.current.users[id];
            if (!u) return [];
            return [
              {
                id: u.id,
                username: u.username,
                global_name: u.displayName,
                avatar: null,
                avatar_url: u.avatarUrl ? new URL(u.avatarUrl, window.location.origin).href : null,
                bot: u.bot ?? false,
              },
            ];
          }),
        oauth: httpOAuthApi,
        confirm: (a) => new Promise<boolean>((answer) => setAsk({ ask: a, answer })),
        openLink: (url) => void window.open(url, '_blank', 'noopener,noreferrer'),
        // An opaque-origin frame cannot be named as a target origin, so the window itself is the address: the
        // reference is this component's own iframe, and the frame navigating away drops its messages.
        post: (f) => frame.current?.contentWindow?.postMessage(f, '*'),
        storage: createBridgeStorage(
          useStore.getState().currentUserId ?? null,
          instance.application_id,
        ),
        saveFile: downloadBytes,
        // D-389: the same per-object URL route the Study uses, with this member's own session.
        shelfObjectUrl: mintShelfObjectUrl,
        // D-466: the member's choice in the app's own dialog is their yes for that one object. Closing the frame
        // (the host aborts the signal) closes the dialog and answers "cancelled".
        pickShelfObject: (req, signal) =>
          new Promise<ShelfObjectPick | null>((resolve) => {
            const done = (p: ShelfObjectPick | null) => {
              signal.removeEventListener('abort', cancel);
              setPick(null);
              resolve(p);
            };
            const cancel = () => done(null);
            if (signal.aborted) return cancel();
            signal.addEventListener('abort', cancel);
            setPick({ req, done });
          }),
        proxyToken: mintProxyToken,
        guests: () => guestParticipants(latest.current.instance.id),
        selfId: () => useStore.getState().currentUserId ?? null,
        data:
          instance.channel_type === 'voice'
            ? guestAwareData(activityDataPort, (id) => {
                const now = latest.current.instance;
                return now.id === id && now.capabilities?.includes(GUEST_PLAY)
                  ? (now.guest_link_creators ?? [])
                  : [];
              })
            : undefined,
        setPresence: (activity) => reportPresence({ activity }),
        assets: () => httpAssetsApi.list(instance.application_id),
      }),
    [origin, instance.application_id, instance.channel_type],
  );

  // A reload of this tab seats the guest bridge again when it still holds a live link (ARC-GST-002).
  useEffect(() => {
    restoreGuestBridge(latest.current.instance);
  }, [instance.id]);

  // The guests of a guest link are in the game's participant list; tell the game when they come and go.
  useEffect(
    () =>
      onGuestRoster((id) => {
        if (id === latest.current.instance.id) host.participantsChanged();
      }),
    [host],
  );

  // The Activity's Rich Presence goes away with the frame.
  useEffect(() => () => host.dispose(), [host]);

  useEffect(() => {
    const onMessage = (e: MessageEvent) => {
      if (!frame.current || e.source !== frame.current.contentWindow) return;
      void host.handle(e.data, e.origin);
    };
    window.addEventListener('message', onMessage);
    return () => window.removeEventListener('message', onMessage);
  }, [host]);

  // Voice events (J-14) are about the voice channel the instance runs in; a text-channel instance has none.
  const voice = useVoiceParticipants(
    instance.channel_type === 'voice' ? instance.channel_id : undefined,
  );
  useEffect(() => {
    if (instance.channel_type !== 'voice') return;
    host.voiceChanged(
      voice.map((p): VoicePerson => ({
        userId: p.userId,
        speaking: p.speaking,
        muted: p.muted,
        deafened: p.deafened,
        serverMuted: p.serverMuted,
        serverDeafened: p.serverDeafened,
        suppressed: p.suppressed,
      })),
    );
  }, [host, voice, instance.channel_type]);

  // D-388: the host moved (a `host_handoff` game whose host left). Tell the Activity, and the guests through this
  // tab's guest bridge when it has one, so everybody sends inputs to the new host.
  const currentHost = hostOf(instance);
  useEffect(() => {
    host.hostChanged();
    bridgeFor(instance.id)?.setHost(currentHost);
  }, [host, instance.id, currentHost]);

  // Tell the Activity when people join or leave.
  const roster = instance.participants.map((p) => p.user_id).join(',');
  useEffect(() => {
    host.participantsChanged();
  }, [host, roster]);

  const decide = (ok: boolean) => {
    ask?.answer(ok);
    setAsk(null);
  };

  return (
    <>
      <iframe
        ref={frame}
        className="act-frame"
        title={t('activities.frame.title', { name: instance.application_name })}
        src={`${origin}/`}
        sandbox={ACTIVITY_SANDBOX}
        allow="fullscreen"
        referrerPolicy="no-referrer"
      />
      {pick && (
        <Suspense fallback={null}>
          <ShelfPicker
            appName={instance.application_name}
            req={pick.req}
            onDone={(p) => pick.done(p)}
          />
        </Suspense>
      )}
      {ask && (
        <Modal
          open
          onClose={() => decide(false)}
          title={
            ask.ask.kind === 'authorize'
              ? t('activities.confirm.authorizeTitle', { name: instance.application_name })
              : ask.ask.kind === 'save'
                ? t('activities.confirm.saveTitle', { name: instance.application_name })
                : ask.ask.kind === 'shelf'
                  ? t('activities.confirm.shelfTitle', { name: instance.application_name })
                  : t('activities.confirm.linkTitle', { name: instance.application_name })
          }
          description={
            ask.ask.kind === 'authorize'
              ? t('activities.confirm.authorizeBody', { scopes: ask.ask.scopes.join(', ') })
              : ask.ask.kind === 'save'
                ? t('activities.confirm.saveBody', { file: ask.ask.name, size: ask.ask.size })
                : ask.ask.kind === 'shelf'
                  ? t('activities.confirm.shelfBody')
                  : ask.ask.url
          }
          footer={
            <>
              <Button variant="ghost" onClick={() => decide(false)}>
                {t('activities.confirm.deny')}
              </Button>
              <Button onClick={() => decide(true)}>
                {ask.ask.kind === 'authorize'
                  ? t('activities.confirm.authorize')
                  : ask.ask.kind === 'save'
                    ? t('activities.confirm.save')
                    : ask.ask.kind === 'shelf'
                      ? t('activities.confirm.shelfAllow')
                      : t('activities.confirm.openLink')}
              </Button>
            </>
          }
        >
          {ask.ask.kind === 'link' ? (
            <p className="act-muted">{t('activities.confirm.linkWarning')}</p>
          ) : null}
        </Modal>
      )}
    </>
  );
}
