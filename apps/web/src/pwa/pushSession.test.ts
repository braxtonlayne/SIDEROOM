// D-1060: the server's push row ends with the session; this browser drops and restores its side.
import { signedIn } from '../settings/user/__tests__/helpers';
import { http, HttpResponse, server } from '../test/server';
import { pushStatus, resetPushState, restorePush } from './push';
import { pushOwner, resetPushSession, setPushOwner } from './pushLocal';
import { purgeOnSignOut } from './signOutPurge';

vi.mock('./shareFiles', () => ({ clearSharedFiles: () => Promise.resolve() }));

const g = globalThis as unknown as Record<string, unknown>;

describe('push and the session', () => {
  let unsubscribe: ReturnType<typeof vi.fn>;
  let requestPermission: ReturnType<typeof vi.fn>;
  let posted: number;

  function browser(permission: NotificationPermission) {
    let current: unknown = null;
    const sub = {
      endpoint: 'https://push.example/one',
      getKey: () => null,
      unsubscribe: () => {
        current = null;
        return unsubscribe();
      },
    };
    const reg = {
      pushManager: {
        getSubscription: () => Promise.resolve(current),
        subscribe: () => {
          current = sub;
          return Promise.resolve(sub);
        },
      },
    };
    Object.assign(navigator, {
      serviceWorker: { getRegistration: () => Promise.resolve(reg), ready: Promise.resolve(reg) },
    });
    Object.assign(window, { PushManager: class {} });
    g.Notification = Object.assign(class {}, { permission, requestPermission });
  }

  function serverAnswers(status: number) {
    server.use(
      http.get('*/api/v1/users/@me', () => HttpResponse.json({ id: '1' })),
      http.get('*/api/v1/push/vapid-key', () => HttpResponse.json({ public_key: 'AQID' })),
      http.post('*/api/v1/users/@me/push-subscriptions', () => {
        posted += 1;
        return new HttpResponse(null, { status });
      }),
    );
  }

  beforeEach(() => {
    localStorage.clear();
    signedIn();
    resetPushState();
    resetPushSession();
    unsubscribe = vi.fn(() => Promise.resolve(true));
    requestPermission = vi.fn(() => Promise.resolve('granted'));
    posted = 0;
  });
  afterEach(() => {
    delete (navigator as unknown as Record<string, unknown>).serviceWorker;
    delete (window as unknown as Record<string, unknown>).PushManager;
    delete g.Notification;
  });

  it('registers again at start without a prompt, once', async () => {
    browser('granted');
    serverAnswers(204);
    setPushOwner('1');
    await restorePush();
    await restorePush();
    expect(posted).toBe(1);
    expect(requestPermission).not.toHaveBeenCalled();
    expect(await pushStatus()).toEqual({ kind: 'on' });
    expect(pushOwner()).toBe('1');
  });

  it('shows off when the server does not accept the registration', async () => {
    browser('granted');
    serverAnswers(403);
    setPushOwner('1');
    expect(await pushStatus()).toEqual({ kind: 'off', permission: 'granted' });
  });

  it('registers nothing for another account, or without permission', async () => {
    browser('granted');
    serverAnswers(204);
    setPushOwner('2');
    await restorePush();
    resetPushState();
    browser('default');
    setPushOwner('1');
    await restorePush();
    expect(posted).toBe(0);
    expect(requestPermission).not.toHaveBeenCalled();
  });

  it('sign-out does not ask a browser where nobody turned notifications on', async () => {
    browser('default');
    const getRegistration = vi.spyOn(navigator.serviceWorker, 'getRegistration');
    await purgeOnSignOut();
    expect(getRegistration).not.toHaveBeenCalled();
    expect(unsubscribe).not.toHaveBeenCalled();
  });

  it('sign-out unsubscribes and keeps whose device it was', async () => {
    browser('granted');
    serverAnswers(204);
    setPushOwner('1');
    await restorePush();
    await purgeOnSignOut();
    expect(unsubscribe).toHaveBeenCalledTimes(1);
    expect(await pushStatus()).toEqual({ kind: 'off', permission: 'granted' });
  });
});
