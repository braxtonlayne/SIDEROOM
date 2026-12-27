// Server Settings > Discord bridge (BRG-UI-001). The entry exists only while the module is on (D-381). The owner
// pastes the bot token (sealed, never shown again) and switches the bridge off; the owner and MANAGE_GUILD map
// channels and post a test.
import { Button, NativeSelect, Notice, TextInput } from '@sideroom/ui';
import { Fragment, useEffect, useState } from 'react';
import { useT } from '../../../i18n';
import { useChannels } from '../../../store';
import { useResource } from '../hooks';
import type { SectionProps } from '../ServerSettings';
import { ActionStatus, Async, SectionHeader, useAction } from '../ui';
import * as api from './api';
import { useBridgeModule } from './moduleStore';
import { ConflictLog } from './ConflictLog';
import { ModeCard } from './ModeCard';
import { PlanView } from './PlanView';
import { SyncStatus } from './SyncStatus';
import { TeardownDialog } from './TeardownDialog';
import './bridge.css';

/** Text and announcement channels: the kinds a mirror can carry. */
const MAPPABLE = new Set([0, 5]);

const DIRECTIONS: api.BridgeDirection[] = ['both', 'to_discord', 'from_discord'];

/** D-1096: no mode card unless the operator allows the whole server. A bridge already in that mode keeps it,
 *  for the way back. */
const offersMode = (status: api.BridgeStatus) =>
  status.whole_server_available === true || status.mode === 'whole_guild';

export function BridgeSection({ guildId, viewer }: SectionProps) {
  const t = useT();
  const res = useResource(`bridge-${guildId}`, () => api.getBridge(guildId));
  // While the bot is connecting, look again every few seconds, so the screen says Connected on its own.
  const connecting = res.data?.state === 'connecting';
  const reload = res.reload;
  const [planning, setPlanning] = useState(false);
  const setWhole = useBridgeModule((s) => s.setWhole);
  const mode = res.data?.mode;
  useEffect(() => {
    if (mode) setWhole(guildId, mode === 'whole_guild');
  }, [mode, guildId, setWhole]);
  useEffect(() => {
    if (!connecting) return;
    const timer = setTimeout(() => void reload(), 3000);
    return () => clearTimeout(timer);
  }, [connecting, reload, res.data]);
  return (
    <>
      <SectionHeader
        title={t('settings.bridge.title')}
        description={t('settings.bridge.description')}
      />
      <div className="ss-form ss-bridge">
        <Notice variant="info" title={t('settings.bridge.privacyTitle')}>
          {t('settings.bridge.privacy')}
        </Notice>
        <Async res={res} label={t('settings.bridge.loading')}>
          {(status) => (
            <>
              {status.mode === 'whole_guild' && (
                <Notice variant="info" title={t('settings.bridgeSync.privacy.title')}>
                  {t('settings.bridgeSync.privacy.body', {
                    name: status.discord_guild_name ?? t('settings.bridgeSync.privacy.noName'),
                  })}
                </Notice>
              )}
              {status.token_set && offersMode(status) && (
                <ModeCard
                  guildId={guildId}
                  isOwner={viewer.isOwner}
                  status={status}
                  onPrepare={() => setPlanning(true)}
                  onChanged={async () => {
                    setPlanning(false);
                    await reload();
                  }}
                />
              )}
              {planning && status.whole_server_available && status.mode === 'selective' && (
                <PlanView
                  guildId={guildId}
                  isOwner={viewer.isOwner}
                  discordName={status.discord_guild_name ?? ''}
                  onClose={() => setPlanning(false)}
                  onStarted={async () => {
                    setPlanning(false);
                    await reload();
                  }}
                />
              )}
              {status.mode === 'whole_guild' && <SyncStatus guildId={guildId} />}
              {status.mode === 'whole_guild' && <ConflictLog guildId={guildId} />}
              <TokenCard
                guildId={guildId}
                isOwner={viewer.isOwner}
                status={status}
                onStatus={(next) => res.set(next)}
              />
              {status.token_set && status.mode === 'selective' && (
                <MapCard
                  guildId={guildId}
                  status={status}
                  onStatus={(next) => res.set(next)}
                  reload={res.reload}
                />
              )}
              <ErasureLeftovers status={status} />
              <SwitchOffCard guildId={guildId} isOwner={viewer.isOwner} />
            </>
          )}
        </Async>
      </div>
    </>
  );
}

// ---- the bot token and the invite link

function TokenCard({
  guildId,
  isOwner,
  status,
  onStatus,
}: {
  guildId: string;
  isOwner: boolean;
  status: api.BridgeStatus;
  onStatus: (next: api.BridgeStatus) => void;
}) {
  const t = useT();
  const act = useAction();
  const [token, setToken] = useState('');

  const save = () =>
    void act.run(async () => {
      const next = await api.putToken(guildId, token.trim());
      // The token was sent once; the field is cleared and the server keeps it sealed.
      setToken('');
      onStatus(next);
    }, t('settings.bridge.token.saved'));
  const revoke = () =>
    void act.run(async () => {
      await api.deleteToken(guildId);
      onStatus(await api.getBridge(guildId));
    }, t('settings.bridge.token.revoked'));

  return (
    <section className="ss-card" aria-labelledby="ss-bridge-token">
      <h2 id="ss-bridge-token">{t('settings.bridge.token.title')}</h2>
      {status.token_set ? (
        <>
          <p className="ss-sub" role="status">
            {status.state === 'connected'
              ? t('settings.bridge.token.connected', {
                  name: status.discord_guild_name ?? status.discord_guild_id ?? '',
                })
              : status.state === 'connecting'
                ? t('settings.bridge.token.connecting')
                : t('settings.bridge.token.problem', {
                    error:
                      status.problem === 'token_invalid'
                        ? t('settings.bridge.token.invalid')
                        : t('settings.bridge.token.disconnected'),
                  })}
          </p>
          {status.message_content_intent === false && (
            <Notice variant="warning" title={t('settings.bridge.token.intentTitle')}>
              {t('settings.bridge.token.intentBody')}
            </Notice>
          )}
          {status.invite_url && (
            <p>
              <a href={status.invite_url} target="_blank" rel="noopener noreferrer">
                {t('settings.bridge.token.invite')}
              </a>
              <span className="ss-sub"> {t('settings.bridge.token.inviteHint')}</span>
            </p>
          )}
          {isOwner ? (
            <div className="ss-actions">
              <Button size="sm" variant="secondary" disabled={act.busy} onClick={revoke}>
                {t('settings.bridge.token.revoke')}
              </Button>
            </div>
          ) : (
            <p className="ss-sub">{t('settings.bridge.token.ownerOnlyRevoke')}</p>
          )}
        </>
      ) : isOwner ? (
        <>
          <ol className="ss-bridge-steps">
            <li>
              {t('settings.bridge.token.step1')}{' '}
              <a href={api.DEVELOPER_PORTAL_URL} target="_blank" rel="noopener noreferrer">
                {t('settings.bridge.token.portal')}
              </a>
            </li>
            <li>{t('settings.bridge.token.step2')}</li>
            <li>{t('settings.bridge.token.step3')}</li>
          </ol>
          <TextInput
            label={t('settings.bridge.token.field')}
            hint={t('settings.bridge.token.fieldHint')}
            type="password"
            autoComplete="off"
            spellCheck={false}
            value={token}
            onChange={(e) => setToken(e.target.value)}
          />
          <div className="ss-actions">
            <Button disabled={act.busy || token.trim() === ''} onClick={save}>
              {t('settings.bridge.token.save')}
            </Button>
          </div>
        </>
      ) : (
        <p className="ss-sub">{t('settings.bridge.token.ownerOnlyPaste')}</p>
      )}
      <ActionStatus error={act.error} done={act.done} />
    </section>
  );
}

// ---- the channel mapping table

function MapCard({
  guildId,
  status,
  onStatus,
  reload,
}: {
  guildId: string;
  status: api.BridgeStatus;
  onStatus: (next: api.BridgeStatus) => void;
  reload: () => Promise<void>;
}) {
  const t = useT();
  const channels = useChannels(guildId).filter((c) => MAPPABLE.has(c.type));
  const discord = useResource(`bridge-discord-${guildId}`, () => api.listDiscordChannels(guildId));
  const act = useAction();
  const [ours, setOurs] = useState('');
  const [theirs, setTheirs] = useState('');
  const [direction, setDirection] = useState<api.BridgeDirection>('both');

  const mapped = new Set(status.maps.map((m) => m.channel_id));
  const free = channels.filter((c) => !mapped.has(c.id));
  const nameOf = (id: string) => channels.find((c) => c.id === id)?.name ?? id;
  const directionLabel = (d: api.BridgeDirection) =>
    d === 'both'
      ? t('settings.bridge.map.both')
      : d === 'to_discord'
        ? t('settings.bridge.map.toDiscord')
        : t('settings.bridge.map.fromDiscord');

  const add = () =>
    void act.run(async () => {
      await api.createMap(guildId, {
        channel_id: ours,
        discord_channel_id: theirs,
        direction,
      });
      setOurs('');
      setTheirs('');
      await reload();
    }, t('settings.bridge.map.added'));
  const remove = (m: api.BridgeMap) =>
    void act.run(async () => {
      await api.deleteMap(guildId, m.id);
      onStatus({ ...status, maps: status.maps.filter((x) => x.id !== m.id) });
    }, t('settings.bridge.map.removed'));
  const test = (m: api.BridgeMap) =>
    void act.run(
      async () => {
        await api.testMap(guildId, m.id);
      },
      t('settings.bridge.map.tested', { name: nameOf(m.channel_id) }),
    );

  return (
    <section className="ss-card" aria-labelledby="ss-bridge-maps">
      <h2 id="ss-bridge-maps">{t('settings.bridge.map.title')}</h2>
      <p className="ss-sub">{t('settings.bridge.map.encrypted')}</p>
      {status.maps.length === 0 ? (
        <p className="ss-na">{t('settings.bridge.map.none')}</p>
      ) : (
        <table className="ss-table ss-bridge-maps" aria-label={t('settings.bridge.map.title')}>
          <thead>
            <tr>
              <th scope="col">{t('settings.bridge.map.colOurs')}</th>
              <th scope="col">{t('settings.bridge.map.colTheirs')}</th>
              <th scope="col">{t('settings.bridge.map.colDirection')}</th>
              <th scope="col">
                <span className="ss-bridge-sr">{t('settings.bridge.map.colActions')}</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {status.maps.map((m) => (
              <Fragment key={m.id}>
                <tr className={m.shared_on_instance ? 'ss-bridge-row-shared' : undefined}>
                  <td data-label={t('settings.bridge.map.colOurs')}>#{nameOf(m.channel_id)}</td>
                  <td data-label={t('settings.bridge.map.colTheirs')}>
                    #{m.discord_channel_name ?? m.discord_channel_id}
                  </td>
                  <td data-label={t('settings.bridge.map.colDirection')}>
                    {directionLabel(m.direction)}
                  </td>
                  <td className="ss-bridge-map-actions">
                    <div className="ss-actions">
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={act.busy}
                        aria-label={t('settings.bridge.map.test', { name: nameOf(m.channel_id) })}
                        onClick={() => test(m)}
                      >
                        {t('settings.bridge.map.testShort')}
                      </Button>
                      <Button
                        size="sm"
                        variant="danger"
                        disabled={act.busy}
                        aria-label={t('settings.bridge.map.remove', { name: nameOf(m.channel_id) })}
                        onClick={() => remove(m)}
                      >
                        {t('settings.bridge.map.removeShort')}
                      </Button>
                    </div>
                  </td>
                </tr>
                {m.shared_on_instance && (
                  <tr className="ss-bridge-shared">
                    <td colSpan={4}>
                      <Notice variant="warning">{t('settings.bridge.shared.warning')}</Notice>
                    </td>
                  </tr>
                )}
              </Fragment>
            ))}
          </tbody>
        </table>
      )}
      <fieldset className="ss-bridge-add">
        <legend>{t('settings.bridge.map.addTitle')}</legend>
        <label className="ss-field-label">
          {t('settings.bridge.map.fieldOurs')}
          <NativeSelect
            className="ss-form-pick"
            value={ours}
            onChange={(e) => setOurs(e.target.value)}
          >
            <option value="">{t('settings.bridge.map.choose')}</option>
            {free.map((c) => (
              <option key={c.id} value={c.id}>
                #{c.name}
              </option>
            ))}
          </NativeSelect>
        </label>
        <label className="ss-field-label">
          {t('settings.bridge.map.fieldTheirs')}
          <NativeSelect
            className="ss-form-pick"
            value={theirs}
            onChange={(e) => setTheirs(e.target.value)}
          >
            <option value="">{t('settings.bridge.map.choose')}</option>
            {(discord.data ?? []).map((c) => (
              <option key={c.id} value={c.id}>
                #{c.name}
              </option>
            ))}
          </NativeSelect>
        </label>
        <label className="ss-field-label">
          {t('settings.bridge.map.fieldDirection')}
          <NativeSelect
            className="ss-form-pick"
            value={direction}
            onChange={(e) => setDirection(e.target.value as api.BridgeDirection)}
          >
            {DIRECTIONS.map((d) => (
              <option key={d} value={d}>
                {directionLabel(d)}
              </option>
            ))}
          </NativeSelect>
        </label>
        {discord.error && <Notice variant="warning">{discord.error}</Notice>}
        <div className="ss-actions">
          <Button disabled={act.busy || !ours || !theirs} onClick={add}>
            {t('settings.bridge.map.add')}
          </Button>
        </div>
      </fieldset>
      <ActionStatus error={act.error} done={act.done} />
    </section>
  );
}

// ---- Discord messages of deleted accounts the bridge could not remove (D-626)

function ErasureLeftovers({ status }: { status: api.BridgeStatus }) {
  const t = useT();
  const list = status.erasure_leftovers ?? [];
  if (list.length === 0) return null;
  const nameOf = (id: string) =>
    status.maps.find((m) => m.discord_channel_id === id)?.discord_channel_name ?? id;
  return (
    <section className="ss-card" aria-labelledby="ss-bridge-erasure">
      <h2 id="ss-bridge-erasure">{t('settings.bridge.erasure.title')}</h2>
      <Notice variant="warning">{t('settings.bridge.erasure.notice')}</Notice>
      <ul className="ss-bridge-erasure">
        {list.map((e) => (
          <li key={`${e.discord_channel_id}-${e.discord_message_id}`}>
            {t('settings.bridge.erasure.entry', {
              channel: nameOf(e.discord_channel_id),
              id: e.discord_message_id,
            })}
          </li>
        ))}
      </ul>
    </section>
  );
}

// ---- switch off

function SwitchOffCard({ guildId, isOwner }: { guildId: string; isOwner: boolean }) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const setModule = useBridgeModule((s) => s.set);
  const whole = useBridgeModule((s) => s.wholeByGuild[guildId] === true);
  return (
    <section className="ss-card" aria-labelledby="ss-bridge-off">
      <h2 id="ss-bridge-off">{t('settings.bridge.off.title')}</h2>
      <p className="ss-sub">{t('settings.bridge.off.body')}</p>
      {isOwner ? (
        <div className="ss-actions">
          <Button variant="danger" onClick={() => setOpen(true)}>
            {t('settings.bridge.off.button')}
          </Button>
        </div>
      ) : (
        <p className="ss-sub">{t('settings.bridge.off.ownerOnly')}</p>
      )}
      {open && (
        <TeardownDialog
          guildId={guildId}
          whole={whole}
          onClose={(after) => {
            setOpen(false);
            // The entry goes with the module: Server Settings moves to the first section that is left.
            if (after) setModule(guildId, false);
          }}
        />
      )}
    </section>
  );
}
