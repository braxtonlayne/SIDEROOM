/**
 * The one-time notice about activity sharing (D-1053): shown the first time a member opens a Cinema or Library
 * page, until they answer. The answer is saved to the account (`activity.notice_seen`), so it appears once, not
 * once per device. It is not a dialog: the page under it stays usable.
 */
import { Button, Notice } from '@sideroom/ui';
import { useState } from 'react';
import { useT } from '../../i18n';
import { rest, useStore } from '../../store';
import { ACTIVITY_KEY, useActivityLoad } from './activitySettings';
import './activity-notice.css';

const answered = (activity: unknown) =>
  typeof activity === 'object' &&
  activity !== null &&
  (activity as Record<string, unknown>).notice_seen === true;

export function ActivityNotice({ floating = false }: { floating?: boolean }) {
  const t = useT();
  // Nothing is shown before the account copy is read: an answer already given must not flash up again.
  const { loaded } = useActivityLoad();
  const seen = useStore((s) => answered(s.userSettings?.settings[ACTIVITY_KEY]));
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  if (!loaded || seen) return null;

  const answer = async (turnOff: boolean) => {
    setBusy(true);
    setFailed(false);
    try {
      const saved = await rest.patchUserSettings({
        [ACTIVITY_KEY]: turnOff
          ? { share_cinema: false, share_library: false, notice_seen: true }
          : { notice_seen: true },
      });
      useStore.getState().applyDispatch('SR_USER_SETTINGS_UPDATE', saved);
    } catch {
      setFailed(true);
    } finally {
      setBusy(false);
    }
  };

  return (
    <section
      className={floating ? 'activity-notice activity-notice-floating' : 'activity-notice'}
      aria-label={t('settings.activityNotice.label')}
    >
      <p>{t('settings.activityNotice.text')}</p>
      <div className="activity-notice-actions">
        <Button variant="secondary" size="sm" disabled={busy} onClick={() => void answer(false)}>
          {t('settings.activityNotice.keep')}
        </Button>
        <Button variant="secondary" size="sm" disabled={busy} onClick={() => void answer(true)}>
          {t('settings.activityNotice.turnOff')}
        </Button>
      </div>
      {failed && (
        <Notice variant="danger" role="alert">
          {t('settings.activity.saveFailed')}
        </Notice>
      )}
    </section>
  );
}
