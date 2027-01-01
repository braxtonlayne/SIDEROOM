import { Button, Notice, Radio, RadioGroup, Select, Switch, useToast } from '@sideroom/ui';
import { useEffect, useState } from 'react';
import { useT, type MessageKey } from '../../../i18n';
import {
  errorText,
  getGuildSettings,
  getNotificationDefaults,
  listGuilds,
  patchGuildSettings,
  patchNotificationDefaults,
  useResource,
  type GuildLite,
  type GuildSettings,
} from '../api';
import { WebPushCard } from '../../../pwa/WebPushCard';
import { Card, fmtDate, Loaded, SectionTitle } from '../parts';
import { useVoiceSettings } from '../../../voice/settings';
import { KeywordsCard } from './KeywordsCard';
import { PlatformDmCard } from './AccountSwitchCards';
import { setNotifDefault } from '../../../lounge/shell/notifDefaults';
import type { PrefsFormProps } from './Appearance';

type Perm = NotificationPermission | 'unsupported';
const permission = (): Perm =>
  typeof Notification === 'undefined' ? 'unsupported' : Notification.permission;

/** Mute choices, in seconds (`-1` = until turned back on); the server accepts exactly these. */
export const MUTE_OPTIONS: { value: string; label: MessageKey }[] = [
  { value: 'off', label: 'settings.notifications.muteOff' },
  { value: '900', label: 'settings.notifications.mute15m' },
  { value: '3600', label: 'settings.notifications.mute1h' },
  { value: '10800', label: 'settings.notifications.mute3h' },
  { value: '28800', label: 'settings.notifications.mute8h' },
  { value: '86400', label: 'settings.notifications.mute24h' },
  { value: '-1', label: 'settings.notifications.muteForever' },
];
const LEVEL_OPTIONS: { value: string; label: MessageKey }[] = [
  { value: 'inherit', label: 'settings.notifications.levelInherit' },
  { value: '0', label: 'settings.notifications.levelAll' },
  { value: '1', label: 'settings.notifications.levelMentions' },
  { value: '2', label: 'settings.notifications.levelNothing' },
];

/** The server keeps no chosen window for a timed mute, only when it ends; one that has ended is not a mute. */
const muteValue = (s: GuildSettings) => {
  if (!s.muted) return 'off';
  const end = s.mute_config?.end_time;
  if (end) return Date.parse(end) <= Date.now() ? 'off' : 'until';
  return String(s.mute_config?.selected_time_window ?? -1);
};
const levelValue = (s: GuildSettings) =>
  s.message_notifications === null ? 'inherit' : String(s.message_notifications);

function ServerRow({ guild }: { guild: GuildLite }) {
  const t = useT();
  const toast = useToast();
  const res = useResource(() => getGuildSettings(guild.id));
  const [error, setError] = useState<string | null>(null);
  const apply = async (body: Parameters<typeof patchGuildSettings>[1]) => {
    setError(null);
    try {
      const next = await patchGuildSettings(guild.id, body);
      res.setData(next);
      toast.show({
        title: t('settings.notifications.updated', { name: guild.name }),
        duration: 1500,
      });
    } catch (e) {
      setError(errorText(e));
    }
  };
  return (
    <li>
      <div className="us-row-main">
        <strong>{guild.name}</strong>
        {error && (
          <p role="alert" className="us-muted">
            {error}
          </p>
        )}
      </div>
      {res.data ? (
        <div className="us-actions">
          <Select
            aria-label={t('settings.notifications.forAria', { name: guild.name })}
            options={LEVEL_OPTIONS.map((o) => ({ value: o.value, label: t(o.label) }))}
            value={levelValue(res.data)}
            onValueChange={(v) =>
              void apply({ message_notifications: v === 'inherit' ? null : Number(v) })
            }
          />
          <Select
            aria-label={t('settings.notifications.muteAria', { name: guild.name })}
            options={[
              ...(muteValue(res.data) === 'until'
                ? [
                    {
                      value: 'until',
                      label: t('settings.notifications.muteUntil', {
                        time: fmtDate(res.data.mute_config?.end_time ?? ''),
                      }),
                    },
                  ]
                : []),
              ...MUTE_OPTIONS.map((o) => ({ value: o.value, label: t(o.label) })),
            ]}
            value={muteValue(res.data)}
            onValueChange={(v) => {
              if (v === 'until') return;
              void apply(
                v === 'off'
                  ? { muted: false }
                  : { muted: true, mute_config: { selected_time_window: Number(v) } },
              );
            }}
          />
        </div>
      ) : res.loading ? (
        <span className="us-muted">{t('settings.notifications.loading')}</span>
      ) : (
        <span className="us-muted">{errorText(res.error)}</span>
      )}
    </li>
  );
}

const DEFAULT_LEVELS: { value: string; label: MessageKey }[] = [
  { value: 'inherit', label: 'settings.notifications.levelFollow' },
  { value: '0', label: 'settings.notifications.levelAll' },
  { value: '1', label: 'settings.notifications.levelMentions' },
  { value: '2', label: 'settings.notifications.levelNothing' },
];

/** The account's default level (`/users/@me/notification-defaults`), used where a server doesn't override it. */
function DefaultLevelCard() {
  const t = useT();
  const toast = useToast();
  const res = useResource(getNotificationDefaults);
  const [error, setError] = useState<string | null>(null);
  const choose = async (value: string) => {
    setError(null);
    const before = res.data;
    const level = value === 'inherit' ? null : Number(value);
    res.setData({ message_notifications: level });
    try {
      const saved = await patchNotificationDefaults(level);
      res.setData(saved);
      // The open app's desktop decision follows the new level at once (D-732).
      setNotifDefault(saved.message_notifications);
      toast.show({ title: t('settings.notifications.defaultUpdated'), duration: 1500 });
    } catch (e) {
      if (before) res.setData(before);
      setError(errorText(e));
    }
  };
  return (
    <Card
      id="us-notify-default"
      title={t('settings.notifications.defaultTitle')}
      description={t('settings.notifications.defaultDesc')}
    >
      <Loaded res={res} what={t('settings.notifications.defaultWhat')}>
        {(d) => (
          <RadioGroup
            legend={t('settings.notifications.defaultTitle')}
            value={String(d.message_notifications ?? 'inherit')}
            onValueChange={(v) => void choose(v)}
          >
            {DEFAULT_LEVELS.map((l) => (
              <Radio key={l.value} value={l.value} label={t(l.label)} />
            ))}
          </RadioGroup>
        )}
      </Loaded>
      {error && (
        <Notice variant="danger" title={t('settings.notifications.saveError')}>
          {error}
        </Notice>
      )}
    </Card>
  );
}

export function NotificationsSection({ prefs, setPrefs }: PrefsFormProps) {
  const t = useT();
  const guilds = useResource(listGuilds);
  // The one ring setting (Voice & Video, "Incoming call ring"); it saves at once.
  const ringOn = useVoiceSettings((s) => s.settings.soundRing);
  const updateVoice = useVoiceSettings((s) => s.update);
  const [perm, setPerm] = useState<Perm>(permission);
  useEffect(() => setPerm(permission()), []);
  const ask = async () => {
    if (typeof Notification === 'undefined') return;
    const result = await Notification.requestPermission();
    setPerm(result);
    if (result === 'granted') setPrefs({ desktopNotifications: true });
  };
  return (
    <>
      <SectionTitle>{t('settings.notifications.title')}</SectionTitle>
      <DefaultLevelCard />
      <KeywordsCard />
      <Card id="us-desktop" title={t('settings.notifications.desktop')}>
        {perm === 'unsupported' ? (
          <Notice variant="info">{t('settings.notifications.unsupported')}</Notice>
        ) : perm === 'denied' ? (
          <Notice variant="warning" title={t('settings.notifications.blockedTitle')}>
            {t('settings.notifications.blockedBody')}
          </Notice>
        ) : perm === 'default' ? (
          <Button variant="secondary" onClick={() => void ask()}>
            {t('settings.notifications.enable')}
          </Button>
        ) : (
          <Switch
            label={t('settings.notifications.show')}
            checked={prefs.desktopNotifications}
            onChange={(e) => setPrefs({ desktopNotifications: e.target.checked })}
          />
        )}
      </Card>
      <Card id="us-sounds" title={t('settings.notifications.sounds')}>
        <div className="us-stack">
          <Switch
            label={t('settings.notifications.soundMessage')}
            checked={prefs.soundMessage}
            onChange={(e) => setPrefs({ soundMessage: e.target.checked })}
          />
          <Switch
            label={t('settings.notifications.soundMention')}
            checked={prefs.soundMention}
            onChange={(e) => setPrefs({ soundMention: e.target.checked })}
          />
          <Switch
            label={t('settings.notifications.soundCall')}
            checked={ringOn}
            onChange={(e) => updateVoice({ soundRing: e.target.checked })}
          />
        </div>
      </Card>
      <Card id="us-badges" title={t('settings.notifications.unread')}>
        <div className="us-stack">
          <Switch
            label={t('settings.notifications.badge')}
            description={t('settings.notifications.badgeDesc')}
            checked={prefs.unreadBadge}
            onChange={(e) => setPrefs({ unreadBadge: e.target.checked })}
          />
          <Switch
            label={t('settings.notifications.blink')}
            description={t('settings.notifications.blinkDesc')}
            checked={prefs.titleBlink}
            onChange={(e) => setPrefs({ titleBlink: e.target.checked })}
          />
          <Switch
            label={t('settings.notifications.dmToasts')}
            description={t('settings.notifications.dmToastsDesc')}
            checked={prefs.dmToasts}
            onChange={(e) => setPrefs({ dmToasts: e.target.checked })}
          />
          <Switch
            label={t('settings.notifications.reactions')}
            description={t('settings.notifications.reactionsDesc')}
            checked={prefs.reactionNotifications}
            onChange={(e) => setPrefs({ reactionNotifications: e.target.checked })}
          />
        </div>
      </Card>
      <Card
        id="us-push"
        title={t('settings.notifications.pushTitleNow')}
        description={t('settings.notifications.pushDescNow')}
      >
        <WebPushCard />
      </Card>
      <PlatformDmCard />
      <Card
        id="us-servers"
        title={t('settings.notifications.serversTitle')}
        description={t('settings.notifications.serversDesc')}
      >
        <Loaded res={guilds} what={t('settings.notifications.serversWhat')}>
          {(rows) =>
            rows.length === 0 ? (
              <p className="us-muted">{t('settings.notifications.noServers')}</p>
            ) : (
              <ul className="us-list">
                {rows.map((g) => (
                  <ServerRow key={g.id} guild={g} />
                ))}
              </ul>
            )
          }
        </Loaded>
      </Card>
    </>
  );
}
