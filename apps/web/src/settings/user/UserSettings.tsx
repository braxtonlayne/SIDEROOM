import {
  Button,
  ConfirmDialog,
  Notice,
  SettingsLayout,
  ThemeProvider,
  ToastProvider,
  useMediaQuery,
  useToast,
} from '@sideroom/ui';
import { useRouter } from '@tanstack/react-router';
import { useEffect, useMemo, useRef, useState } from 'react';
import pkg from '../../../package.json';
import { useT } from '../../i18n';
import { ApiError } from '../../api/client';
import { useStoreThemes, useStoreThemeStyle } from '../../packages/themes';
import { errorText, getMe, logout, useResource } from './api';
import { markNewsSeen } from '../../lib/whatsNew';
import { setSettingsReturn, USER_SETTINGS_SECTIONS, type UserSettingsSectionId } from './nav';
import { applyPrefs, prefsEqual, usePrefsStore, useSavedPrefs, type UserPrefs } from './prefs';
import { usePlatformThemeDefaults } from './platformThemes';
import { usePrefsSync } from './prefsSync';
import type { SettingsEntry } from './searchIndex';
import { AccessibilitySection } from './sections/Accessibility';
import { AccountSection } from './sections/Account';
import { ActivitySection } from './sections/Activity';
import { AdvancedSection, LanguageSection } from './sections/App';
import { StreamerSection } from './sections/Streamer';
import { VoiceVideoSection } from './sections/VoiceVideo';
import { AppearanceSection } from './sections/Appearance';
import { AuthorizedAppsSection } from './sections/AuthorizedApps';
import { ConnectionsSection } from './sections/Connections';
import { DevicesSection } from './sections/Devices';
import { InvitesSection } from './sections/Invites';
import { StorageSection } from './storage/StorageSection';
import { KeybindsSection } from './sections/Keybinds';
import { ModulesSection } from './sections/Modules';
import { NotificationsSection } from './sections/Notifications';
import { PrivacySection } from './sections/Privacy';
import { ProfileSection, useProfileForm } from './sections/Profile';
import { TextImagesSection } from './sections/TextImages';
import { SettingsSearch } from './SettingsSearch';
import { SupportSection } from '../../support/SupportPanel';
import { useSettingsLayoutLabels } from '../../components/useSettingsLayoutLabels';

export interface UserSettingsProps {
  section: UserSettingsSectionId;
  onSelect: (section: UserSettingsSectionId) => void;
  onClose: () => void;
  /** The session is gone (log out, log out everywhere, or a 401): leave for the sign-in page. */
  onSignedOut: () => void;
  /** Render in flow instead of covering the viewport (tests). */
  inline?: boolean;
}

function Body({
  section,
  onSelect,
  onClose,
  onSignedOut,
  inline,
  draft,
  setPrefs,
  resetDraft,
}: UserSettingsProps & {
  draft: UserPrefs;
  setPrefs: (patch: Partial<UserPrefs>) => void;
  resetDraft: () => void;
}) {
  const t = useT();
  const layoutLabels = useSettingsLayoutLabels();
  const toast = useToast();
  const saved = useSavedPrefs();
  const savePrefs = usePrefsStore((s) => s.save);
  const profileSeen = useRef(false);
  if (section === 'profile') profileSeen.current = true;
  const profile = useProfileForm(profileSeen.current);
  const me = useResource(getMe);
  const [saving, setSaving] = useState(false);
  const [confirmOut, setConfirmOut] = useState(false);
  const [outBusy, setOutBusy] = useState(false);
  const [outError, setOutError] = useState<string | null>(null);
  const router = useRouter();
  // T-07 (D-373): What's New is the changelog page now. Leaving Settings for it drops the return target (the
  // page has its own way back) and clears the help button's badge.
  const openNews = () => {
    setSettingsReturn(null);
    markNewsSeen();
    void router.navigate({ to: '/help/whats-new' });
  };
  const [scrollTo, setScrollTo] = useState<string | null>(null);

  // A 401 means the session ended (expired, revoked elsewhere): go to sign-in.
  useEffect(() => {
    if (me.error instanceof ApiError && me.error.status === 401) onSignedOut();
  }, [me.error, onSignedOut]);

  // Search picked a card: once its section is on screen, bring the card into view.
  useEffect(() => {
    if (!scrollTo) return;
    const timer = setTimeout(() => {
      document.getElementById(scrollTo)?.scrollIntoView?.({ block: 'start' });
      setScrollTo(null);
    }, 0);
    return () => clearTimeout(timer);
  }, [scrollTo, section]);
  const onSearchPick = (e: SettingsEntry) => {
    onSelect(e.section);
    setScrollTo(e.card ?? null);
  };

  const prefsDirty = !prefsEqual(saved, draft);
  const dirty = prefsDirty || profile.dirty;

  const onSave = async () => {
    setSaving(true);
    try {
      if (prefsDirty) {
        savePrefs(draft);
        resetDraft();
      }
      if (profile.dirty) await profile.save();
      toast.show({ title: t('settings.saved'), duration: 2000 });
    } catch (e) {
      toast.show({
        title: t('settings.userSettings.saveError'),
        description: e instanceof Error ? e.message : undefined,
        variant: 'danger',
      });
    } finally {
      setSaving(false);
    }
  };
  const onReset = () => {
    resetDraft();
    profile.reset();
  };

  const doLogout = async () => {
    setOutBusy(true);
    setOutError(null);
    try {
      await logout();
      onSignedOut();
    } catch (e) {
      setOutError(errorText(e));
      setOutBusy(false);
    }
  };

  const prefsProps = { prefs: draft, setPrefs };
  return (
    <>
      <SettingsLayout
        labels={layoutLabels}
        inline={inline}
        title={t('settings.group.user')}
        sections={USER_SETTINGS_SECTIONS.map((s) => ({ id: s.id, label: s.label, group: s.group }))}
        activeId={section}
        onSelect={(id) => onSelect(id as UserSettingsSectionId)}
        onClose={onClose}
        dirty={dirty}
        saving={saving}
        onSave={() => void onSave()}
        onReset={onReset}
        sidebarHeader={<SettingsSearch onPick={onSearchPick} />}
        sidebarFooter={
          <>
            <Button variant="secondary" onClick={openNews}>
              {t('settings.userSettings.whatsNew')}
            </Button>
            <Button variant="danger" className="us-logout" onClick={() => setConfirmOut(true)}>
              {t('settings.userSettings.logOut')}
            </Button>
            <p className="us-version">SIDE ROOM {pkg.version}</p>
          </>
        }
      >
        {section === 'account' && <AccountSection me={me} onSignedOut={onSignedOut} />}
        {section === 'profile' && <ProfileSection form={profile} />}
        {section === 'privacy' && <PrivacySection />}
        {section === 'activity' && <ActivitySection />}
        {section === 'apps' && <AuthorizedAppsSection />}
        {section === 'modules' && <ModulesSection />}
        {section === 'devices' && <DevicesSection onSignedOut={onSignedOut} />}
        {section === 'connections' && <ConnectionsSection />}
        {section === 'invites' && <InvitesSection />}
        {section === 'storage' && <StorageSection />}
        {section === 'support' && <SupportSection />}
        {section === 'appearance' && <AppearanceSection {...prefsProps} />}
        {section === 'accessibility' && <AccessibilitySection {...prefsProps} />}
        {section === 'text' && <TextImagesSection {...prefsProps} />}
        {section === 'notifications' && <NotificationsSection {...prefsProps} />}
        {section === 'voice' && <VoiceVideoSection />}
        {section === 'keybinds' && <KeybindsSection {...prefsProps} />}
        {section === 'language' && <LanguageSection {...prefsProps} />}
        {section === 'streamer' && <StreamerSection {...prefsProps} />}
        {section === 'advanced' && <AdvancedSection {...prefsProps} />}
      </SettingsLayout>
      <ConfirmDialog
        open={confirmOut}
        danger
        loading={outBusy}
        title={t('settings.userSettings.logOutTitle')}
        description={outError ? undefined : t('settings.userSettings.logOutDescription')}
        confirmLabel={t('settings.userSettings.logOut')}
        onConfirm={() => void doLogout()}
        onCancel={() => {
          setConfirmOut(false);
          setOutError(null);
        }}
      />
      {confirmOut && outError && (
        <Notice variant="danger" title={t('settings.userSettings.logOutError')} role="alert">
          {outError}
        </Notice>
      )}
    </>
  );
}

/**
 * The unsaved draft is the keys this person changed, laid over the saved preferences. A key that matches what
 * is saved is not a change, so it follows the account again.
 */
function changedOnly(edits: Partial<UserPrefs>, saved: UserPrefs): Partial<UserPrefs> {
  const out: Record<string, unknown> = { ...edits };
  let dropped = false;
  for (const [key, value] of Object.entries(edits)) {
    if (JSON.stringify(value) !== JSON.stringify(saved[key as keyof UserPrefs])) continue;
    delete out[key];
    dropped = true;
  }
  return dropped ? (out as Partial<UserPrefs>) : edits;
}

/** Full-screen User Settings (LNG-USET-001). The theme preview follows the unsaved draft. */
export function UserSettings(props: UserSettingsProps) {
  usePrefsSync();
  const saved = useSavedPrefs();
  // Only what was changed here is kept. A copy of everything would write older choices back over newer ones:
  // the account copy arriving late, another device, or a switch that saves at once (Voice & Video).
  const [edits, setEdits] = useState<Partial<UserPrefs>>({});
  const draft = useMemo<UserPrefs>(() => ({ ...saved, ...edits }), [saved, edits]);
  const setPrefs = (patch: Partial<UserPrefs>) =>
    setEdits((e) => changedOnly({ ...e, ...patch }, usePrefsStore.getState().prefs));
  const resetDraft = () => setEdits({});
  useEffect(() => {
    setEdits((e) => changedOnly(e, saved));
  }, [saved]);
  const dark = useMediaQuery('(prefers-color-scheme: dark)');
  const platformThemes = usePlatformThemeDefaults();
  const applied = applyPrefs(draft, dark, platformThemes);
  // A theme from the Theme Store (EXT-PKG-005) lies over the built-in one, and a preview shows at once.
  const loadThemes = useStoreThemes((s) => s.load);
  useEffect(() => {
    void loadThemes();
  }, [loadThemes]);
  const storeStyle = useStoreThemeStyle('lounge');
  return (
    <ThemeProvider
      section="lounge"
      userGlobal={applied.userGlobal}
      perSection={applied.perSection}
      allowServerTheming={applied.allowServerTheming}
      appearance={applied.appearance}
      style={{ ...applied.style, ...storeStyle }}
      {...applied.data}
    >
      <ToastProvider>
        <Body {...props} draft={draft} setPrefs={setPrefs} resetDraft={resetDraft} />
      </ToastProvider>
    </ThemeProvider>
  );
}
