// Screenshots of the UI changed in wave 116 round 2 (and the screens the round 1 sweep missed). Opt-in
// (SR_P116_SHOTS=1); pictures and `p116-report.json` go to SR_P116_OUT. One test per state, so one failure does not
// stop the others. `[mock: ...]` in a test name says which answers are made up at the route level. `@g1`/`@g2`/`@g3`
// split the file into three CI jobs; `@retry` marks the steps a re-run takes (grep `@g1 @retry`).
import { randomBytes } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type {
  APIRequestContext,
  Browser,
  BrowserContext,
  BrowserContextOptions,
  Locator,
  Page,
  Route,
} from '@playwright/test';
import { PUBLIC_URL } from '../support/cli';
import {
  apiPatch,
  apiPost,
  apiPut,
  bootstrapState,
  expect,
  registerUser,
  test,
  type SeededUser,
} from '../support/fixtures';
import { installFakeLibrary, newFake, READER_PATH } from '../support/p67-reader-fake';
import { goInApp, serveTone, setSkin, startPlaying } from '../support/playerAudio';
import { joinVoice, voiceServer, type VoiceServer } from '../support/voice';
import { buildWorld, ownerSession, soloServer, type World } from '../support/world';

test.skip(process.env.SR_P116_SHOTS !== '1', 'opt-in: SR_P116_SHOTS=1');
test.use({ bypassCSP: true });
test.setTimeout(8 * 60_000);

const OUT = process.env.SR_P116_OUT ?? 'p116-shots';
const REPORT = join(OUT, 'p116-report.json');
const SEED = join(OUT, 'p116-r2-seed.json');
const SLOW = 20_000;
const HOUR = 3_600_000;
const IPHONE =
  'Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1';
const PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==',
  'base64',
);
const DATA_PNG = `data:image/png;base64,${PNG.toString('base64')}`;

const VIEWPORTS = [
  { id: '1280x800', width: 1280, height: 800 },
  { id: '375x812', width: 375, height: 812 },
] as const;
const THEMES = [
  { id: 'light', pref: 'lounge-light', scheme: 'light' },
  { id: 'dark', pref: 'lounge-editorial', scheme: 'dark' },
] as const;
type Viewport = (typeof VIEWPORTS)[number];
type Theme = (typeof THEMES)[number];
type Storage = Awaited<ReturnType<BrowserContext['storageState']>>;

// ---------------------------------------------------------------------------------------------------------------
// Variants: every viewport and theme in its own context

interface Run {
  page: Page;
  context: BrowserContext;
  vp: Viewport;
  theme: Theme;
  /** Waits for `proof`, scrolls to it and takes `name-<size>-<theme>.png`. */
  shot: (name: string, proof: Locator) => Promise<void>;
  goto: (path: string) => Promise<void>;
  /** Sets the viewport of this variant (after a flow that is easier to drive on a wide screen). */
  resize: () => Promise<void>;
  wide: () => Promise<void>;
}

interface Options {
  context?: BrowserContextOptions;
  setup?: (context: BrowserContext) => Promise<void>;
  themes?: readonly Theme[];
  viewports?: readonly Viewport[];
}

function report(entry: Record<string, unknown>): void {
  mkdirSync(OUT, { recursive: true });
  const all = existsSync(REPORT) ? (JSON.parse(readFileSync(REPORT, 'utf8')) as unknown[]) : [];
  all.push(entry);
  writeFileSync(REPORT, JSON.stringify(all, null, 2));
}

async function settle(page: Page): Promise<void> {
  await page.waitForLoadState('networkidle', { timeout: 6000 }).catch(() => undefined);
  await page.evaluate(() => document.fonts?.ready.then(() => undefined));
  await page.waitForTimeout(600);
}

async function variants(
  browser: Browser,
  item: string,
  storage: Storage | null,
  body: (run: Run) => Promise<void>,
  opts: Options = {},
): Promise<void> {
  mkdirSync(OUT, { recursive: true });
  const failures: string[] = [];
  for (const vp of opts.viewports ?? VIEWPORTS) {
    for (const theme of opts.themes ?? THEMES) {
      const context = await browser.newContext({
        baseURL: PUBLIC_URL,
        viewport: { width: vp.width, height: vp.height },
        colorScheme: theme.scheme,
        bypassCSP: true,
        ...(storage ? { storageState: storage } : {}),
        ...opts.context,
      });
      const pageErrors: string[] = [];
      const consoleErrors: string[] = [];
      const suffix = `${vp.id}-${theme.id}`;
      let page: Page | null = null;
      try {
        if (storage) {
          await apiPatch(context.request, '/users/@me/settings', {
            settings: { user_prefs: { theme: theme.pref } },
          });
        }
        await context.addInitScript((pref) => {
          localStorage.setItem(
            'sr.user.prefs',
            JSON.stringify({ state: { prefs: { theme: pref } }, version: 2 }),
          );
        }, theme.pref);
        await opts.setup?.(context);
        const p = await context.newPage();
        page = p;
        p.setDefaultTimeout(SLOW);
        p.on('pageerror', (e) => pageErrors.push(e.message.slice(0, 300)));
        p.on('console', (m) => {
          if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 300));
        });
        await body({
          page: p,
          context,
          vp,
          theme,
          resize: async () => {
            await p.setViewportSize({ width: vp.width, height: vp.height });
            await p.waitForTimeout(500);
          },
          wide: () => p.setViewportSize({ width: 1280, height: 800 }),
          goto: async (path) => {
            await p.goto(path, { waitUntil: 'domcontentloaded' });
            await settle(p);
          },
          shot: async (name, proof) => {
            await expect(proof).toBeVisible({ timeout: SLOW });
            await proof.scrollIntoViewIfNeeded().catch(() => undefined);
            await p.waitForTimeout(350);
            const full = `${name}-${suffix}`;
            const horizontalOverflow = await p.evaluate(
              () => document.documentElement.scrollWidth > document.documentElement.clientWidth + 1,
            );
            await p.screenshot({ path: join(OUT, `${full}.png`), animations: 'disabled' });
            report({
              name: full,
              horizontalOverflow,
              consoleErrors: consoleErrors.splice(0),
              pageErrors: [...pageErrors],
            });
          },
        });
        expect(pageErrors, 'page errors').toEqual([]);
      } catch (e) {
        const message = e instanceof Error ? e.message.slice(0, 1500) : String(e);
        const full = `FAILED-${item}-${suffix}`;
        failures.push(`${full}: ${message}`);
        await page?.screenshot({ path: join(OUT, `${full}.png`) }).catch(() => undefined);
        report({ name: full, failure: message, pageErrors, consoleErrors });
      } finally {
        await context.close();
      }
    }
  }
  expect(failures, failures.join('\n\n')).toEqual([]);
}

// ---------------------------------------------------------------------------------------------------------------
// Sessions and seed data (lazy; kept in the output folder so a restarted worker reuses them)

interface Account {
  user: SeededUser;
  storage: Storage;
}
interface Seed {
  guildId?: string;
  channelId?: string;
  member?: Account;
  world?: World;
}

const readSeed = (): Seed =>
  existsSync(SEED) ? (JSON.parse(readFileSync(SEED, 'utf8')) as Seed) : {};
function writeSeed(patch: Seed): void {
  mkdirSync(OUT, { recursive: true });
  writeFileSync(SEED, JSON.stringify({ ...readSeed(), ...patch }));
}

let ownerState: Storage | null = null;
async function ownerStorage(browser: Browser): Promise<Storage> {
  if (!ownerState) {
    const s = await ownerSession(browser, { id: '', ...bootstrapState().owner });
    ownerState = await s.context.storageState();
    await s.context.close();
  }
  return ownerState;
}

async function withApi<T>(
  browser: Browser,
  storage: Storage | null,
  fn: (api: APIRequestContext) => Promise<T>,
): Promise<T> {
  const context = await browser.newContext({
    baseURL: PUBLIC_URL,
    ...(storage ? { storageState: storage } : {}),
  });
  try {
    return await fn(context.request);
  } finally {
    await context.close();
  }
}
const asOwner = async <T>(browser: Browser, fn: (api: APIRequestContext) => Promise<T>) =>
  withApi(browser, await ownerStorage(browser), fn);

async function get<T>(api: APIRequestContext, path: string): Promise<T> {
  const res = await api.get(`/api/v1${path}`);
  if (!res.ok()) throw new Error(`GET ${path} -> ${res.status()}: ${await res.text()}`);
  return (await res.json()) as T;
}
const myId = async (api: APIRequestContext) => (await get<{ id: string }>(api, '/users/@me')).id;

/** A new account, logged in without `loginApi` (which answers the activity notice and would hide it). */
async function newAccount(browser: Browser, label: string): Promise<Account> {
  return withApi(browser, null, async (api) => {
    const user = await registerUser(api, label);
    await apiPost(api, '/sr/auth/login', { login: user.username, password: user.password });
    return { user, storage: await api.storageState() };
  });
}

async function server(browser: Browser): Promise<{ guildId: string; channelId: string }> {
  const seed = readSeed();
  if (seed.guildId && seed.channelId) return { guildId: seed.guildId, channelId: seed.channelId };
  const owner = { id: '', ...bootstrapState().owner };
  const w = await soloServer((u) => ownerSession(browser, u), owner, 'Shots');
  await w.a.context.close();
  writeSeed({ guildId: w.guildId, channelId: w.channelId });
  return { guildId: w.guildId, channelId: w.channelId };
}

async function newChannel(
  browser: Browser,
  name: string,
  type = 0,
  extra: Record<string, unknown> = {},
): Promise<string> {
  const { guildId } = await server(browser);
  return asOwner(browser, async (api) => {
    const c = await patient(() =>
      apiPost<{ id: string }>(api, `/guilds/${guildId}/channels`, {
        name: `${name}-${randomBytes(2).toString('hex')}`,
        type,
        ...extra,
      }),
    );
    return c.id;
  });
}

async function invite(browser: Browser, account: Account): Promise<void> {
  const { channelId } = await server(browser);
  const inv = await asOwner(browser, (api) =>
    apiPost<{ code: string }>(api, `/channels/${channelId}/invites`, {}),
  );
  await withApi(browser, account.storage, (api) => apiPost(api, `/invites/${inv.code}`));
}

/** The one ordinary member of the shots server. */
async function member(browser: Browser): Promise<Account> {
  const seed = readSeed();
  if (seed.member) return seed.member;
  const account = await newAccount(browser, 'mem');
  await withApi(browser, account.storage, (api) =>
    apiPatch(api, '/users/@me/settings', { settings: { activity: { notice_seen: true } } }),
  );
  await invite(browser, account);
  writeSeed({ member: account });
  return account;
}

async function world(browser: Browser): Promise<World> {
  const seed = readSeed();
  if (seed.world) return seed.world;
  const s = await server(browser);
  const owner = { id: '', ...bootstrapState().owner };
  const a = await ownerSession(browser, owner);
  const w = await buildWorld({ a, ...s, guildName: 'Shots' });
  await a.context.close();
  writeSeed({ world: w });
  return w;
}

/** Waits out a 429 (`retry_after`, seconds) a few times. */
async function patient<T>(fn: () => Promise<T>): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await fn();
    } catch (e) {
      const text = e instanceof Error ? e.message : '';
      const after = /"retry_after":\s*([\d.]+)/.exec(text);
      if (attempt >= 5 || !text.includes('-> 429')) throw e;
      await new Promise((r) => setTimeout(r, (Number(after?.[1] ?? 5) + 0.5) * 1000));
    }
  }
}

const post = (api: APIRequestContext, channelId: string, content: string) =>
  patient(() => apiPost<{ id: string }>(api, `/channels/${channelId}/messages`, { content }));

const reply = (body: unknown, status = 200) => ({
  status,
  contentType: 'application/json',
  body: JSON.stringify(body),
});
type Target = Page | BrowserContext;
const mock = (page: Target, url: string | RegExp, body: unknown, status = 200) =>
  page.route(url, (route: Route) => route.fulfill(reply(body, status)));

const dialog = (page: Page, name?: string | RegExp) =>
  page.getByRole('dialog', { name }).or(page.getByRole('alertdialog', { name }));
const message = (page: Page, id: string) => page.locator(`[data-message-id="${id}"]`).first();

/** On a phone the channel view hides the sidebar: go back to it. */
async function showSidebar(page: Page): Promise<Locator> {
  const sidebar = page.getByTestId('channel-sidebar');
  if (!(await sidebar.isVisible().catch(() => false))) {
    await page.getByRole('button', { name: 'Back to channels' }).first().click();
  }
  await expect(sidebar).toBeVisible();
  return sidebar;
}

async function ownerTest(
  browser: Browser,
  item: string,
  body: (run: Run) => Promise<void>,
  opts?: Options,
): Promise<void> {
  await variants(browser, item, await ownerStorage(browser), body, opts);
}

// ===============================================================================================================
// 2A call panel

const MEDIA: Options = { context: { permissions: ['microphone', 'camera'] } };

async function callServer(browser: Browser): Promise<{ s: VoiceServer; m: Account }> {
  const m = await member(browser);
  const owner = await browser.newContext({ baseURL: PUBLIC_URL, storageState: await ownerStorage(browser) });
  const guest = await browser.newContext({ baseURL: PUBLIC_URL, storageState: m.storage });
  const s = await patient(() => voiceServer(owner, [guest], 'Call Room'));
  await owner.close();
  await guest.close();
  return { s, m };
}

test('@g1 2A muted by a moderator', async ({ browser }) => {
  const { s, m } = await callServer(browser);
  const uid = await withApi(browser, m.storage, myId);
  const mute = (on: boolean) =>
    asOwner(browser, (api) => apiPatch(api, `/guilds/${s.guildId}/voice-states/${uid}`, { mute: on }));
  await variants(
    browser,
    '2A-muted',
    m.storage,
    async ({ page, wide, resize, shot }) => {
      await wide();
      await joinVoice(page, s);
      await mute(true);
      await resize();
      await shot('2A-muted-by-moderator', page.getByText('You are muted by a moderator').first());
      await mute(false);
    },
    MEDIA,
  );
});

test('@g1 2A joined on another device', async ({ browser }) => {
  const { s, m } = await callServer(browser);
  await variants(
    browser,
    '2A-replaced',
    m.storage,
    async ({ page, wide, resize, shot }) => {
      await wide();
      await joinVoice(page, s);
      const second = await browser.newContext({
        baseURL: PUBLIC_URL,
        storageState: m.storage,
        permissions: ['microphone', 'camera'],
        bypassCSP: true,
      });
      try {
        await joinVoice(await second.newPage(), s);
        await resize();
        await shot('2A-another-device', page.getByText('You joined this call on another device').first());
      } finally {
        await second.close();
      }
    },
    MEDIA,
  );
});

// ===============================================================================================================
// 2B watch party

const TONE_URL = 'https://media.sideroom-e2e.test/e2e-tone-watch.wav';

async function mockPlayback(page: Page, titleId: string): Promise<void> {
  await mock(page, /\/api\/v1\/cinema\/titles\/\d+\/play/, {
    title_id: titleId,
    asset_id: '4242',
    title: 'A film with subtitles',
    age_restricted: false,
    markers: [],
  });
  await mock(page, /\/api\/v1\/cinema\/assets\/4242\/playback/, {
    master_url: TONE_URL,
    expires_at: Math.floor(Date.now() / 1000) + 3600,
    refresh_at: Math.floor(Date.now() / 1000) + 3000,
    duration_secs: 40,
    subtitles: ['en', 'fr'].map((l, i) => ({
      id: String(i + 1),
      language: l,
      label: l === 'en' ? 'English' : 'French',
      forced: false,
      is_default: i === 0,
      vtt_url: '/e2e-none.vtt',
    })),
  });
}

async function linkParty(browser: Browser): Promise<string> {
  const channel = await newChannel(browser, 'party');
  return asOwner(browser, async (api) => {
    const p = await apiPost<{ id: string }>(api, '/watch-parties', {
      channel_id: channel,
      external: { url: TONE_URL, title: 'A shared link' },
    });
    return p.id;
  });
}

/** Starts other playback in the same tab, which is what leaves a party. */
async function startSomethingElse(page: Page): Promise<void> {
  await page.evaluate(async () => {
    const url = '/src/cinema/player/session.ts';
    const m = await import(/* @vite-ignore */ url);
    m.playerSession().start({
      title_id: '1',
      episode_id: null,
      media_id: 'p116',
      title: 'Another film',
      kind: 'movie',
      age_restricted: false,
      duration_s: 40,
      master_url: 'https://media.sideroom-e2e.test/e2e-tone-other.wav',
      expires_at_ms: Date.now() + 3_600_000,
      subtitle_tracks: [],
      markers: [],
      sprites_url: null,
      next: null,
      progress: null,
    });
  });
}

test('@g1 2B party control bar for a link, left page, notices [mock: playback]', async ({ browser }) => {
  const partyId = await linkParty(browser);
  const w = await world(browser);
  const tv = await asOwner(browser, async (api) => {
    const c = await apiPost<{ id?: string; channel?: { id: string } }>(api, '/admin/tv/channels', {
      number: 100 + Math.floor(Math.random() * 800),
      name: 'Shots TV',
      kind: 'manual',
      timezone: 'UTC',
      enabled: true,
    });
    return c.id ?? c.channel!.id;
  });
  await ownerTest(browser, '2B-link', async ({ page, goto, shot }) => {
    await serveTone(page);
    await mockPlayback(page, w.titleId);
    await goto(`/cinema/party/${partyId}`);
    const load = page.getByRole('button', { name: 'Load', exact: true });
    if (await load.isVisible().catch(() => false)) await load.click();
    await shot('2B-party-bar-link', page.locator('button.wp-btn-text, .wp-controls').first());
    await startSomethingElse(page);
    await shot('2B-left-page', page.getByText('You left the watch party.').first());
    await goInApp(page, `/cinema/watch/${w.titleId}`);
    await shot('2B-left-notice-player', page.locator('.wp-left'));
    await goInApp(page, `/cinema/tv/watch/${tv}`);
    await shot('2B-left-notice-live-tv', page.locator('.wp-left'));
  });
});

test('@g1 2B title party control bar and subtitles menu [mock: playback]', async ({ browser }) => {
  const w = await world(browser);
  await ownerTest(browser, '2B-title', async ({ page, goto, shot }) => {
    await serveTone(page);
    await mockPlayback(page, w.titleId);
    expect(w.partyId, 'seeded party').not.toBeNull();
    await goto(`/cinema/party/${w.partyId}`);
    const cc = page.getByRole('button', { name: /^CC/ }).first();
    await shot('2B-party-bar-title', cc);
    await cc.click();
    await shot('2B-subtitles-menu', page.getByRole('menu').first());
  });
});

// ===============================================================================================================
// 2D messages

interface History {
  guildId: string;
  target: string;
  elsewhere: string;
  ids: string[];
}
let history: History | null = null;

async function longHistory(browser: Browser): Promise<History> {
  if (history) return history;
  const { guildId } = await server(browser);
  const target = await newChannel(browser, 'history');
  const elsewhere = await newChannel(browser, 'elsewhere');
  const ids: string[] = [];
  await asOwner(browser, async (api) => {
    for (let i = 1; i <= 13; i++) {
      const lines = Array.from({ length: 10 }, (_, n) => `Post ${i}, line ${n + 1}`);
      ids.push((await post(api, target, lines.join('\n'))).id);
      await new Promise((r) => setTimeout(r, 1100));
    }
  });
  history = { guildId, target, elsewhere, ids };
  return history;
}

async function followLink(page: Page, h: History, id: string): Promise<void> {
  await page.goto(`/channels/${h.guildId}/${h.elsewhere}`);
  await settle(page);
  await goInApp(page, `/channels/${h.guildId}/${h.target}/${id}`);
  await expect(message(page, id)).toBeInViewport({ timeout: SLOW });
}

test('@g1 2D followed message link, jump button, and jump within 2.5 s', async ({ browser }) => {
  const h = await longHistory(browser);
  await ownerTest(browser, '2D-link', async ({ page, shot }) => {
    await followLink(page, h, h.ids[2]!);
    await shot('2D-link-followed', message(page, h.ids[2]!));
    const jump = page.getByRole('button', { name: 'Jump To Present' });
    await shot('2D-jump-to-present', jump);
    await followLink(page, h, h.ids[4]!);
    await jump.click({ timeout: 2000 });
    const last = message(page, h.ids[h.ids.length - 1]!);
    await expect(last).toBeInViewport();
    // Past the link's highlight and settle window: still at the bottom.
    await page.waitForTimeout(4000);
    await expect(last).toBeInViewport();
    await expect(jump).toHaveCount(0);
    await shot('2D-after-jump', last);
  });
});

/** Where the reader is: the list's scroll offset and the first message showing, with its y inside the list. */
function readingAt(page: Page) {
  return page.locator('.lng-messages').evaluate((list) => {
    const top = list.getBoundingClientRect().top;
    const first = Array.from(list.querySelectorAll<HTMLElement>('[data-message-id]')).find(
      (el) => el.getBoundingClientRect().bottom > top + 1,
    );
    return {
      scrollTop: Math.round(list.scrollTop),
      topId: first?.dataset.messageId ?? '',
      topY: first ? Math.round(first.getBoundingClientRect().top - top) : 0,
    };
  });
}

/** The y, inside the list, of one message; null when it is not rendered. */
function yOf(page: Page, id: string) {
  return page.locator('.lng-messages').evaluate((list, wanted) => {
    const el = list.querySelector(`[data-message-id="${wanted}"]`);
    return el
      ? Math.round(el.getBoundingClientRect().top - list.getBoundingClientRect().top)
      : null;
  }, id);
}

test('@g1 @retry 2D reading position survives a gateway reconnect', async ({ browser }) => {
  const { guildId } = await server(browser);
  const channel = await newChannel(browser, 'reconnect');
  const ids: string[] = [];
  // More than one page of 50, so the reader is above what a fresh open loads.
  await asOwner(browser, async (api) => {
    for (let i = 1; i <= 90; i++)
      ids.push((await post(api, channel, `Entry ${i}\nsecond line of entry ${i}`)).id);
  });
  await ownerTest(
    browser,
    '2D-reconnect',
    async ({ page, goto, shot }) => {
      await goto(`/channels/${guildId}/${channel}`);
      const list = page.locator('.lng-messages');
      await expect(message(page, ids[89]!)).toBeInViewport();
      // The wheel goes to whatever is under the mouse: it has to be over the list.
      await list.hover();
      const reading = message(page, ids[24]!);
      for (let n = 0; n < 120; n++) {
        const y = await yOf(page, ids[24]!);
        if (y !== null && y >= 0 && y < 200) break;
        await page.mouse.wheel(0, y !== null && y >= 200 ? 100 : -250);
        await page.waitForTimeout(200);
      }
      await page.waitForTimeout(4000);
      await expect(reading, 'the reader could not be scrolled into the history').toBeInViewport();
      const first = await readingAt(page);
      await page.waitForTimeout(2000);
      const before = await readingAt(page);
      const trail = (after?: unknown) =>
        JSON.stringify({ settled: first, before, after: after ?? 'not reached' });
      expect(
        before.topId === first.topId && Math.abs(before.topY - first.topY) < 5,
        `position lost BEFORE the reconnect: ${trail()}`,
      ).toBe(true);
      const refetch = page.waitForResponse(
        (r) => r.url().includes(`/channels/${channel}/messages`) && r.request().method() === 'GET',
        { timeout: 45_000 },
      );
      // Invalid Session (not resumable): the client identifies again and reloads stale windows.
      const sent = await page.evaluate(() => {
        const socks = (window as unknown as { __gw: WebSocket[] }).__gw;
        const open = socks.filter((s) => s.readyState === WebSocket.OPEN);
        for (const s of open)
          s.dispatchEvent(new MessageEvent('message', { data: JSON.stringify({ op: 9, d: false }) }));
        return open.length;
      });
      expect(sent, 'open gateway sockets').toBeGreaterThan(0);
      const url = (await refetch).url().split('/api/v1')[1];
      await page.waitForTimeout(4000);
      const after = await readingAt(page);
      const y = await yOf(page, before.topId);
      const lost = `position lost AFTER the reconnect (refetch ${url}; top message now at y=${y}): ${trail(after)}`;
      expect(y, lost).not.toBeNull();
      expect(Math.abs(y! - before.topY), lost).toBeLessThan(80);
      await shot('2D-after-reconnect', message(page, before.topId));
    },
    {
      themes: [THEMES[0]],
      setup: (ctx) =>
        ctx.addInitScript(() => {
          const w = window as unknown as { __gw: WebSocket[] };
          w.__gw = [];
          const Native = window.WebSocket;
          window.WebSocket = class extends Native {
            constructor(url: string | URL, protocols?: string | string[]) {
              super(url, protocols);
              if (/gateway/.test(String(url))) w.__gw.push(this);
            }
          } as typeof WebSocket;
        }),
    },
  );
});

test('@g1 @retry 2D unreads tab with a muted channel absent, NEW divider', async ({ browser }) => {
  const { guildId } = await server(browser);
  const m = await member(browser);
  const loud = await newChannel(browser, 'unread');
  const quiet = await newChannel(browser, 'muted');
  const { quietName, loudName } = await asOwner(browser, async (api) => {
    await apiPatch(api, `/users/@me/guilds/${guildId}/settings`, {
      channel_overrides: { [quiet]: { muted: true } },
    });
    await post(api, loud, 'Read already');
    await post(api, quiet, 'Read already');
    return {
      quietName: (await get<{ name: string }>(api, `/channels/${quiet}`)).name,
      loudName: (await get<{ name: string }>(api, `/channels/${loud}`)).name,
    };
  });
  const away = (await server(browser)).channelId;
  await ownerTest(browser, '2D-unreads', async ({ page, goto, shot }) => {
    // Read both, step away, then let the member post.
    await goto(`/channels/${guildId}/${quiet}`);
    await goto(`/channels/${guildId}/${loud}`);
    // A phone has no inbox on the home screen: it is behind "More actions" in a channel header.
    await goto(`/channels/${guildId}/${away}`);
    const fresh = await withApi(browser, m.storage, async (api) => {
      await post(api, quiet, 'Muted news');
      return post(api, loud, 'Unread news for the inbox');
    });
    const header = page.locator('.lng-header');
    const more = header.getByRole('button', { name: 'More actions' });
    if (await more.isVisible()) await more.click();
    await header.getByRole('button', { name: 'Inbox' }).click();
    await page.getByRole('tab', { name: /Unreads/ }).click();
    const inbox = page.locator('.lng-inbox');
    const row = inbox.getByText(`#${loudName}`, { exact: true });
    await expect(row).toBeVisible();
    await expect(inbox.getByText(`#${quietName}`, { exact: true })).toHaveCount(0);
    await shot('2D-inbox-unreads', row);
    await goto(`/channels/${guildId}/${loud}`);
    await expect(message(page, fresh.id)).toBeVisible();
    await shot('2D-new-divider', page.locator('.lng-divider-new').first());
  });
});

// ===============================================================================================================
// 2E publish, auto-publish, DM pin

async function announcement(browser: Browser): Promise<string> {
  try {
    return await newChannel(browser, 'news', 5);
  } catch {
    const { guildId, channelId } = await server(browser);
    await asOwner(browser, (api) =>
      apiPatch(api, `/guilds/${guildId}`, {
        features: ['COMMUNITY'],
        rules_channel_id: channelId,
        public_updates_channel_id: channelId,
        verification_level: 1,
        explicit_content_filter: 2,
      }),
    );
    return newChannel(browser, 'news', 5);
  }
}

test('@g1 @retry 2E publish menu item and auto-publish switch', async ({ browser }) => {
  const { guildId } = await server(browser);
  const news = await announcement(browser);
  const { msg, name } = await asOwner(browser, async (api) => ({
    msg: (await post(api, news, 'An announcement to publish')).id,
    name: (await get<{ name: string }>(api, `/channels/${news}`)).name,
  }));
  await ownerTest(browser, '2E-publish', async ({ page, goto, shot, wide, resize }) => {
    await goto(`/channels/${guildId}/${news}`);
    await message(page, msg).click({ button: 'right' });
    await shot('2E-publish-menu', page.getByRole('menuitem', { name: 'Publish' }));
    await page.keyboard.press('Escape');
    await wide();
    await page
      .getByTestId('channel-sidebar')
      .getByRole('link', { name: new RegExp(name) })
      .first()
      .click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Edit Channel' }).click();
    await resize();
    await shot('2E-auto-publish', page.getByText('Publish every message automatically'));
  });
});

test('@g1 2E pin in a DM', async ({ browser }) => {
  const m = await member(browser);
  const uid = await withApi(browser, m.storage, myId);
  const dm = await asOwner(browser, async (api) => {
    const c = await apiPost<{ id: string }>(api, '/users/@me/channels', { recipient_id: uid });
    return c.id;
  });
  await ownerTest(browser, '2E-dm-pin', async ({ page, goto, shot }) => {
    const id = await asOwner(browser, async (api) => (await post(api, dm, `Pin me ${Date.now()}`)).id);
    await goto(`/channels/@me/${dm}`);
    await message(page, id).click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Pin Message' }).click();
    await shot('2E-dm-pin-confirm', dialog(page, /Pin It/));
    await dialog(page, /Pin It/).getByRole('button', { name: 'Pin', exact: true }).click();
    // On a phone the pins button is behind "More actions".
    const more = page.locator('.lng-header').getByRole('button', { name: 'More actions' });
    if (await more.isVisible()) await more.click();
    await page.locator('.lng-header').getByRole('button', { name: 'Pinned Messages' }).click();
    await shot('2E-dm-pins', page.getByText('Pin me').last());
  });
});

// ===============================================================================================================
// 2F activity sharing

test('@g1 @retry 2F activity notice (new account) [mock: playback, library]', async ({ browser }) => {
  const w = await world(browser);
  const fresh = await newAccount(browser, 'fresh');
  await variants(
    browser,
    '2F-notice',
    fresh.storage,
    async ({ page, goto, shot }) => {
      await serveTone(page);
      await mockPlayback(page, w.titleId);
      const notice = page.getByRole('region', { name: 'About activity sharing' }).first();
      for (const [name, path] of [
        ['cinema', '/cinema'],
        ['library', '/library'],
        ['player', `/cinema/watch/${w.titleId}`],
        ['reader', READER_PATH],
      ] as const) {
        await goto(path);
        await shot(`2F-notice-${name}`, notice);
      }
    },
    { setup: (ctx) => installFakeLibrary(ctx, newFake()) },
  );
});

test('@g1 2F activity privacy and notifications settings', async ({ browser }) => {
  await ownerTest(browser, '2F-settings', async ({ page, goto, shot }) => {
    await goto('/settings/user/activity');
    await shot('2F-activity-privacy', page.getByRole('heading').first());
    await goto('/settings/user/notifications');
    await shot('2F-notifications', page.getByRole('heading').first());
  });
});

// ===============================================================================================================
// 2G server settings, composer, channel lock

test('@g2 2G server settings pages', async ({ browser }) => {
  const { guildId } = await server(browser);
  await asOwner(browser, async (api) => {
    await apiPost(api, `/guilds/${guildId}/emojis`, { name: 'shot_emoji', image: DATA_PNG }).catch(
      () => undefined,
    );
    await apiPost(api, `/guilds/${guildId}/stickers`, {
      name: 'Shot sticker',
      description: 'For the pictures',
      tags: 'star',
      file: DATA_PNG,
    }).catch(() => undefined);
  });
  await ownerTest(browser, '2G-settings', async ({ page, goto, shot }) => {
    for (const tab of [
      'overview',
      'community',
      'moderation',
      'emoji',
      'members',
      'audit-log',
      'support',
    ]) {
      await goto(`/settings/server/${guildId}/${tab}`);
      await shot(`2G-${tab}`, page.getByRole('heading').first());
      if (tab === 'emoji') {
        await page.getByRole('tab', { name: /Stickers/ }).click();
        await shot('2G-stickers', page.getByRole('tab', { name: /Stickers/, selected: true }));
      }
    }
  });
});

test('@g2 2G community wizard', async ({ browser }) => {
  const { guildId } = await server(browser);
  await ownerTest(browser, '2G-wizard', async ({ page, goto, shot }) => {
    await goto(`/settings/server/${guildId}/community`);
    await page.getByRole('switch', { name: 'Enable Community' }).click();
    await shot('2G-community-wizard', dialog(page, /Enable Community/));
  });
});

test('@g2 2G composer menu without a GIF button, channel lock', async ({ browser }) => {
  const { guildId, channelId } = await server(browser);
  const locked = await newChannel(browser, 'locked-text');
  const lockedVoice = await newChannel(browser, 'locked-voice', 2);
  await asOwner(browser, async (api) => {
    for (const c of [locked, lockedVoice])
      await apiPut(api, `/channels/${c}/permissions/${guildId}`, {
        type: 0,
        allow: '0',
        deny: String(1n << 10n),
      });
  });
  await ownerTest(browser, '2G-composer', async ({ page, goto, shot }) => {
    await goto(`/channels/${guildId}/${channelId}`);
    await expect(page.getByRole('button', { name: 'Open GIF picker' })).toHaveCount(0);
    await page.getByRole('button', { name: 'Add to message' }).click();
    await shot('2G-composer-menu', page.getByRole('menu').first());
    await page.keyboard.press('Escape');
    const sidebar = await showSidebar(page);
    await shot('2G-channel-lock', sidebar.getByRole('link', { name: /locked-text/ }).first());
  });
});

// ===============================================================================================================
// 2H profiles

async function publicProfile(browser: Browser): Promise<void> {
  await asOwner(browser, async (api) => {
    await apiPatch(api, '/admin/features/platform.public_profiles', { enabled: true, reason: 'shots' });
    await apiPatch(api, '/admin/settings', {
      values: { 'profiles.access': 'opt_in_public' },
      reason: 'shots',
    });
    await apiPut(api, '/users/@me/profile-privacy', {
      page_tier: 'public',
      links_tier: 'public',
      bio_tier: 'public',
      guestbook_tier: 'public',
      guestbook_accepts_public: true,
      media_tier: 'members',
      ring_tier: 'members',
    });
    await apiPut(api, '/users/@me/profile-doc', {
      version: 1,
      style: {
        palette: { background: '#f4efe6', panel: '#ffffff', text: '#1c1a17', accent: '#8a3b12' },
        pattern: 'none',
        banner_background: false,
        font: 'inter',
        cursor: 'default',
        overlay: 'none',
        border: 'none',
      },
      blocks: [{ id: 'h', type: 'header', x: 0, y: 0, w: 12, h: 2, config: { tagline: 'Hello.' } }],
    });
  });
}

test('@g2 2H public profile, little content', async ({ browser }) => {
  await publicProfile(browser);
  const name = bootstrapState().owner.username;
  await variants(browser, '2H-public', null, async ({ page, goto, shot }) => {
    await goto(`/~${name}`);
    await shot('2H-public-profile', page.locator('.pp-root'));
  });
});

test('@g2 2H public profile with a picture background [mock: background image]', async ({ browser }) => {
  await publicProfile(browser);
  const name = bootstrapState().owner.username;
  await variants(browser, '2H-picture', null, async ({ page, goto, shot }) => {
    await page.route('**/cdn/attachments/p116/bg.png', (r) =>
      r.fulfill({ status: 200, contentType: 'image/png', body: PNG }),
    );
    await page.route(`**/api/v1/public/profiles/${name}`, async (route) => {
      const response = await route.fetch();
      const body = (await response.json()) as {
        page: { doc: { style: Record<string, unknown> }; media?: unknown[] };
      };
      body.page.doc.style.background = { kind: 'image', image_id: '9' };
      body.page.media = [{ id: '9', url: '/cdn/attachments/p116/bg.png' }];
      await route.fulfill({ response, json: body });
    });
    await goto(`/~${name}`);
    await shot('2H-public-profile-picture', page.locator('.pp-root[data-bg-image]'));
  });
});

test('@g2 2H colour picker and profile editor', async ({ browser }) => {
  await publicProfile(browser);
  await ownerTest(browser, '2H-editor', async ({ page, goto, shot }) => {
    await goto('/settings/user/profile');
    const colour = page.getByText(/colou?r/i).first();
    await shot('2H-colour-picker', colour);
    await goto('/profile-page/edit');
    await shot('2H-profile-editor', page.getByRole('heading').first());
  });
});

// ===============================================================================================================
// 2I donations (no real payments: every donations answer is made up)

const PERKS = {
  upload_mib: 100,
  video_profiles: [{ height: 1080, fps: 60 }],
  video_senders: 8,
  stream_viewers: 25,
  audio_kbps: 256,
  watch_parties: 3,
  downloads_per_day: 20,
  exempt_from_sender_limit: false,
};
const ADDRESS = 'bcrt1qexampleexampleexampleexampleexample0';

function invoice(state: string, extra: Record<string, unknown> = {}) {
  const now = Date.now();
  const open = state === 'open' || state === 'underpaid';
  return {
    id: '7001',
    purpose: 'donate',
    state,
    usd_cents: 1000,
    sats: 15000,
    btc: '0.00015000',
    address: ADDRESS,
    bip21: `bitcoin:${ADDRESS}?amount=0.00015`,
    payable: open,
    due_sats: open ? 15000 : 0,
    due_btc: open ? '0.00015000' : '0',
    network: 'regtest',
    guild_id: null,
    months: null,
    credits: null,
    anonymous: false,
    rate: { cents_per_btc: 6_600_000, source: 'fixture', age_secs: 30, stale: false },
    confirmations_required: 2,
    confirmations: state === 'confirmed' ? 3 : 0,
    received_sats: 0,
    confirmed_sats: 0,
    shortfall_sats: 0,
    excess_sats: 0,
    late: false,
    created_at_ms: now - 600_000,
    expires_at_ms: state === 'expired' ? now - 60_000 : now + HOUR,
    quote_expires_at_ms: state === 'expired' ? now - 60_000 : now + HOUR,
    credited_at_ms: state === 'confirmed' ? now : null,
    explorer_url: null,
    txs: [] as unknown[],
    resolution: null,
    ...extra,
  };
}

const DONATION_CONFIG = {
  enabled: true,
  network: 'regtest',
  confirmations: 2,
  invoice_expiry_minutes: 60,
  patron: { price_cents: 500, max_months: 12, days_per_month: 30, grace_days: 7, perks: PERKS },
  levels: [1, 2, 3].map((level) => ({ level, threshold_cents: level * 2000, perks: PERKS })),
  free_perks: PERKS,
  invite_credit_price_cents: 100,
  max_invite_credits: 10,
  min_donation_cents: 100,
  max_donation_cents: 100_000,
  rate: { cents_per_btc: 6_600_000, source: 'fixture', age_secs: 30, stale: false },
  hosting: { cost_cents: 3000, donated_this_month_cents: 1200, month_start_ms: 0 },
};

const UNDERPAID = {
  received_sats: 5000,
  confirmed_sats: 5000,
  due_sats: 10000,
  due_btc: '0.00010000',
  shortfall_sats: 10000,
};

for (const [label, inv] of [
  ['open', invoice('open')],
  ['underpaid', invoice('underpaid', UNDERPAID)],
  ['expired', invoice('expired')],
  ['closed', invoice('cancelled')],
  ['paid', invoice('confirmed', { received_sats: 15000, confirmed_sats: 15000 })],
] as const) {
  test(`@g2 2I invoice ${label} [mock: donations]`, async ({ browser }) => {
    await ownerTest(browser, `2I-${label}`, async ({ page, goto, shot }) => {
      await mock(page, '**/api/v1/donations/config', DONATION_CONFIG);
      await mock(page, /\/api\/v1\/donations\/me$/, {
        patron: { active: false, in_grace: false, permanent: false, until_ms: null, started_ms: null },
        limits: PERKS,
        preferences: {},
      });
      await mock(page, /\/api\/v1\/donations\/invoices(\?.*)?$/, { items: [inv], next_before: null });
      await mock(page, /\/api\/v1\/donations\/invoices\/7001(\/check)?$/, inv);
      await goto('/settings/user/support');
      await page.locator('#sup-history li').first().getByRole('button').click();
      const modal = dialog(page, /Pay with Bitcoin|Payment received/);
      await shot(`2I-invoice-${label}`, modal);
      if (label === 'open') {
        await modal.getByRole('button', { name: 'Cancel invoice' }).click();
        await shot('2I-invoice-cancel-confirm', page.getByRole('button', { name: 'Yes, cancel it' }));
      }
    });
  });
}

async function mockAdminDonations(page: Page, uid: string, name: string): Promise<void> {
  const now = Date.now();
  const inv = {
    ...invoice('underpaid', UNDERPAID),
    user_id: uid,
    user_name: name,
    derivation_index: 4,
    resolution_note: null,
    resolved_by: null,
    audit: [],
  };
  await mock(page, /\/api\/v1\/admin\/donations\/status/, {
    enabled: true,
    wallet: {
      network: 'regtest',
      fingerprint: 'abcd1234',
      next_index: 12,
      gap_limit: 20,
      gap_used: 11,
      gap_holders: [{ user_id: uid, user_name: name, count: 11 }],
    },
    watcher: { last_run_ms: now, last_ok_ms: now, last_error: null, tip_height: 101, polled: 3 },
    counts: {},
    needs_attention: 1,
    rate: DONATION_CONFIG.rate,
    rate_sources: [{ name: 'fixture', last_cents: 6_600_000, last_ok_ms: now, last_error: null }],
  });
  await mock(page, /\/api\/v1\/admin\/donations\/config/, {
    enabled: true,
    confirmations: 2,
    finality_confirmations: 6,
    invoice_expiry_minutes: 60,
    tolerance_bps: 50,
    late_watch_days: 30,
    min_invoice_sats: 1000,
    min_donation_cents: 100,
    max_donation_cents: 100_000,
    max_open_invoices: 3,
    max_unpaid_invoices_per_30_days: 20,
    poll_secs: 30,
    patron_price_cents: 500,
    patron_max_months: 12,
    patron_days_per_month: 30,
    grace_days: 7,
    level_thresholds_cents: [2000, 4000, 8000],
    pool_window_days: 30,
    invite_credit_price_cents: 100,
    max_invite_credits: 10,
    hosting_cost_cents: 3000,
    free: PERKS,
    patron: PERKS,
    levels: [PERKS, PERKS, PERKS],
    explorer_tx_url: '',
  });
  await mock(page, /\/api\/v1\/admin\/donations\/invoices(\?.*)?$/, { items: [inv], next_before: null });
  await mock(page, /\/api\/v1\/admin\/donations\/invoices\/7001$/, inv);
  await mock(page, /\/api\/v1\/admin\/donations\/entitlements(\?.*)?$/, {
    items: [1, -1].map((sign, i) => ({
      id: String(i + 1),
      kind: 'patron',
      user_id: uid,
      guild_id: null,
      source: 'donation',
      source_id: '7001',
      days: 30,
      starts_at_ms: now - 40 * 86_400_000,
      ends_at_ms: now + sign * 10 * 86_400_000,
      permanent: false,
      usd_cents: 500,
      revoked_at_ms: null,
      reason: null,
    })),
    next_before: null,
  });
}

test('@g2 2I admin donations [mock: donations]', async ({ browser }) => {
  const uid = await asOwner(browser, myId);
  await ownerTest(browser, '2I-admin', async ({ page, goto, shot }) => {
    await mockAdminDonations(page, uid, bootstrapState().owner.username);
    await goto('/admin/donations');
    await page.getByRole('button', { name: /gap limit/i }).click();
    await shot('2I-admin-overview-gap', dialog(page, /gap limit/i));
    await goto('/admin/donation-pricing');
    await shot('2I-admin-pricing', page.getByRole('heading').first());
    await goto('/admin/donation-entitlements');
    await shot('2I-admin-entitlements', page.locator('.ent-list'));
    await goto('/admin/donation-invoices');
    await page.getByRole('button', { name: '7001', exact: true }).click();
    await dialog(page).getByRole('button', { name: /by hand/i }).click();
    await shot('2I-admin-resolve', dialog(page).last());
  });
});

// ===============================================================================================================
// 2J threads and forums (the settings dialog's Select also covers 2M "a Select open inside a dialog")

test('@g2 2J thread menus, settings dialog, open select, drop overlay', async ({ browser }) => {
  const { guildId } = await server(browser);
  const m = await member(browser);
  const channel = await newChannel(browser, 'threads');
  const thread = await withApi(browser, m.storage, async (api) => {
    const first = await post(api, channel, 'Start of a thread');
    const t = await apiPost<{ id: string }>(api, `/channels/${channel}/messages/${first.id}/threads`, {
      name: 'A thread by a member',
    });
    await post(api, t.id, 'First reply');
    return t.id;
  });
  for (const [who, storage] of [
    ['author', m.storage],
    ['moderator', await ownerStorage(browser)],
  ] as const) {
    await variants(browser, `2J-${who}`, storage, async ({ page, goto, shot }) => {
      await goto(`/channels/${guildId}/${channel}/threads/${thread}`);
      await page.getByRole('button', { name: 'Thread options' }).click();
      await shot(`2J-thread-menu-${who}`, page.getByRole('menu').first());
      await page.getByRole('menuitem', { name: 'Thread settings' }).click();
      await shot(`2J-thread-settings-${who}`, dialog(page));
      await page.locator('#thread-set-archive').click();
      await shot(`2M-select-in-dialog-${who}`, page.getByRole('listbox'));
      await page.keyboard.press('Escape');
      await page.keyboard.press('Escape');
      await expect(dialog(page)).toHaveCount(0);
      const data = await page.evaluateHandle(() => {
        const d = new DataTransfer();
        d.items.add(new File(['x'], 'photo.png', { type: 'image/png' }));
        return d;
      });
      for (const type of ['dragenter', 'dragover'])
        await page.locator('.lng-thread-pane').dispatchEvent(type, { dataTransfer: data });
      await shot(`2J-drop-overlay-${who}`, page.locator('.lng-drop'));
    });
  }
});

test('@g2 2J forum cards, post menus, edit tags', async ({ browser }) => {
  const { guildId } = await server(browser);
  const m = await member(browser);
  const forum = await newChannel(browser, 'forum', 15);
  await asOwner(browser, (api) =>
    apiPatch(api, `/channels/${forum}`, {
      available_tags: [{ name: 'Help' }, { name: 'Show and tell' }],
    }),
  );
  const postId = await withApi(browser, m.storage, async (api) => {
    const t = await apiPost<{ id: string }>(api, `/channels/${forum}/threads`, {
      name: 'A forum post by a member',
      message: { content: 'What the post says.' },
    });
    return t.id;
  });
  for (const [who, storage] of [
    ['author', m.storage],
    ['moderator', await ownerStorage(browser)],
  ] as const) {
    await variants(browser, `2J-forum-${who}`, storage, async ({ page, goto, shot }) => {
      await goto(`/channels/${guildId}/${forum}`);
      await shot(`2J-forum-cards-${who}`, page.getByText('A forum post by a member').first());
      await goto(`/channels/${guildId}/${forum}/threads/${postId}`);
      await page.getByRole('button', { name: 'Thread options' }).click();
      await shot(`2J-post-menu-${who}`, page.getByRole('menu').first());
      await page.getByRole('menuitem', { name: 'Edit tags' }).click();
      await shot(`2J-edit-tags-${who}`, dialog(page));
    });
  }
});

// ===============================================================================================================
// 2K spoilers

test('@g3 2K spoiler video, sound and file [mock: attachments]', async ({ browser }) => {
  const { guildId } = await server(browser);
  const channel = await newChannel(browser, 'spoilers');
  const ids = await asOwner(browser, async (api) => {
    const out: string[] = [];
    for (const text of ['A video', 'A sound', 'A file']) {
      out.push((await post(api, channel, text)).id);
      await new Promise((r) => setTimeout(r, 400));
    }
    return out;
  });
  const files = [
    ['SPOILER_clip.mp4', 'video/mp4'],
    ['SPOILER_e2e-tone-song.wav', 'audio/wav'],
    ['SPOILER_notes.zip', 'application/zip'],
  ] as const;
  await ownerTest(browser, '2K', async ({ page, goto, shot }) => {
    await serveTone(page);
    await page.route(new RegExp(`/api/v1/channels/${channel}/messages(\\?.*)?$`), async (route) => {
      if (route.request().method() !== 'GET') return route.fallback();
      const response = await route.fetch();
      const body = (await response.json()) as { id: string; attachments?: unknown[] }[];
      for (const msg of body) {
        const i = ids.indexOf(msg.id);
        if (i < 0) continue;
        const [filename, content_type] = files[i]!;
        const url = i === 1 ? '/e2e-tone-song.wav' : `/cdn/attachments/p116/${filename}`;
        msg.attachments = [
          {
            id: String(900 + i),
            filename,
            content_type,
            size: 123_456,
            url,
            proxy_url: url,
            ...(i === 0 ? { width: 640, height: 360 } : {}),
          },
        ];
      }
      await route.fulfill({ response, json: body });
    });
    await goto(`/channels/${guildId}/${channel}`);
    const covers = page.getByRole('button', { name: /spoiler/i });
    await expect(covers.first()).toBeVisible();
    await shot('2K-spoilers-covered', message(page, ids[2]!));
    for (let n = 0; n < 3 && (await covers.count()) > 0; n++) await covers.first().click();
    await expect(covers).toHaveCount(0);
    await shot('2K-spoilers-open', message(page, ids[2]!));
  });
});

// ===============================================================================================================
// 2L sign-in, email, consent

test('@g3 2L login and register without Discord', async ({ browser }) => {
  await variants(browser, '2L-entrance', null, async ({ page, goto, shot }) => {
    for (const path of ['/login', '/register']) {
      await goto(path);
      await expect(page.locator('input').first()).toBeVisible();
      await expect(page.getByRole('button', { name: /Discord/ })).toHaveCount(0);
      await expect(page.getByRole('link', { name: /Discord/ })).toHaveCount(0);
      await shot(`2L${path.replace('/', '-')}`, page.locator('input').first());
    }
  });
});

test('@g3 @retry 2L change email with the re-auth dialog [mock: re-auth refusal]', async ({ browser }) => {
  await ownerTest(browser, '2L-email', async ({ page, goto, shot }) => {
    await mock(page, '**/api/v1/sr/auth/email/change', { code: 900004, message: 'Confirm it is you' }, 403);
    await goto('/settings/user/account');
    await page.getByRole('button', { name: /(change|edit).*e-?mail/i }).first().click();
    const change = dialog(page, 'Change your email');
    await change.locator('input[type="email"]').fill('new@example.test');
    await change.locator('input[type="password"]').fill('Not-A-Real-Passw0rd-1!');
    await shot('2L-change-email', change);
    await change.locator('button[type="submit"]').click();
    // A refused password is shown under the field.
    await shot('2L-refused', change.getByText('Confirm it is you'));
  });
});

test('@g3 2L consent page for a commands-only app', async ({ browser }) => {
  await server(browser);
  const appId = await asOwner(browser, async (api) => {
    const r = await apiPost<{ application: { id: string } }>(api, '/applications', {
      name: 'Commands Only',
      description: 'Adds a few commands.',
    });
    return r.application.id;
  });
  await ownerTest(browser, '2L-consent', async ({ page, goto, shot }) => {
    await goto(`/oauth2/authorize?client_id=${appId}&scope=applications.commands`);
    await shot('2L-consent', page.getByText('Commands Only').first());
  });
});

// ===============================================================================================================
// 2M convert step (needs the host's ffmpeg to make the source)

function mkv(): Buffer {
  const out = join(mkdtempSync(join(tmpdir(), 'p116-')), 'in.mkv');
  execFileSync(
    'ffmpeg',
    ['-y', '-f', 'lavfi', '-i', 'testsrc=duration=4:size=320x240:rate=25', '-f', 'lavfi', '-i',
      'sine=duration=4', '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-c:a', 'aac', out],
    { stdio: 'ignore' },
  );
  return readFileSync(out);
}

test('@g3 @retry 2M convert step rows and partial result', async ({ browser }) => {
  const good = mkv();
  // Uploads are off until this module is on.
  await asOwner(browser, (api) =>
    apiPatch(api, '/admin/features/platform.ingest_queues', { enabled: true, reason: 'shots' }),
  );
  await ownerTest(browser, '2M-convert', async ({ page, goto, shot }) => {
    await goto('/cinema/submit');
    await page.getByRole('button', { name: 'New submission' }).click();
    const form = page.getByRole('form', { name: 'New submission' });
    await form.getByRole('textbox', { name: 'Title' }).fill(`Shots ${randomBytes(3).toString('hex')}`);
    await form.getByRole('button', { name: 'Start the draft' }).click();
    await page.getByLabel('Video files').setInputFiles([
      { name: 'Show S01E01.mkv', mimeType: 'video/x-matroska', buffer: good },
      { name: 'Show S01E02.mkv', mimeType: 'video/x-matroska', buffer: randomBytes(20_000) },
    ]);
    await page.getByRole('button', { name: /^Upload \d+ videos?$/ }).click();
    await shot('2M-convert-rows', page.getByRole('button', { name: 'Convert in this browser' }));
    await page.getByRole('button', { name: 'Convert in this browser' }).click();
    const cont = page.getByRole('button', { name: /^Continue with/ });
    await expect(cont).toBeVisible({ timeout: 120_000 });
    await expect(page.getByText('Failed').first()).toBeVisible();
    await shot('2M-convert-partial', cont);
  });
});

// ===============================================================================================================
// 2N player skins, music panel, jukebox

test('@g3 2N Valve and Circuit skins on an iPhone', async ({ browser }) => {
  await ownerTest(
    browser,
    '2N-skins',
    async ({ page, goto, shot }) => {
      await serveTone(page);
      await goto('/channels/@me');
      await startPlaying(page);
      for (const skin of ['valve', 'circuit'] as const) {
        await setSkin(page, skin);
        await shot(`2N-skin-${skin}`, page.locator(`.sr-ply[data-skin="${skin}"]`));
      }
    },
    { context: { userAgent: IPHONE, hasTouch: true } },
  );
});

test('@g3 2N music panel [mock: music library]', async ({ browser }) => {
  const playlist = `Shots ${randomBytes(3).toString('hex')}`;
  await asOwner(browser, (api) => apiPost(api, '/users/@me/music/playlists', { name: playlist }));
  await ownerTest(browser, '2N-music', async ({ page, goto, shot }) => {
    const items = [1, 2, 3].map((n) => ({
      id: String(n),
      mount_id: '1',
      title: `Track ${n}`,
      artist: 'Fixture',
      album: 'Fixtures',
      duration_ms: 90_000,
      genres: [],
      tags: [],
    }));
    await mock(page, /\/api\/v1\/music\/library(\?.*)?$/, { items, total: 90 });
    await goto('/channels/@me');
    await page.getByRole('button', { name: 'Music library', exact: true }).first().click();
    await shot('2N-music-search', page.getByRole('button', { name: 'Load more' }));
    await page.locator('#sr-mlib-tab-playlists').click();
    await page.getByRole('button', { name: new RegExp(playlist) }).first().click();
    await page.getByRole('button', { name: 'Delete playlist' }).click();
    await shot('2N-music-delete-playlist', dialog(page, 'Delete playlist?'));
  });
});

test('@g3 2N jukebox strip [mock: jukebox state]', async ({ browser }) => {
  const { s, m } = await callServer(browser);
  await asOwner(browser, (api) =>
    apiPatch(api, '/admin/features/lounge.jukebox', { enabled: true, reason: 'shots' }),
  ).catch(() => undefined);
  const item = (id: string, state: string, title: string) => ({
    id,
    state,
    playable: true,
    title,
    artist: 'Fixture',
    duration_ms: 90_000,
  });
  await variants(
    browser,
    '2N-jukebox',
    m.storage,
    async ({ page, wide, resize, shot }) => {
      await serveTone(page);
      await mock(page, /\/api\/v1\/channels\/\d+\/jukebox(\/listening)?$/, {
        channel_id: s.voiceChannelId,
        active: true,
        mode: 'synced',
        version: 1,
        server_now_ms: Date.now(),
        position_ms: 5000,
        paused: true,
        current: item('1', 'playing', 'The playing track'),
        queue: [item('2', 'queued', 'The next track')],
        votes: 0,
        votes_needed: 2,
        my_vote: false,
        listeners: 2,
        i_am_dj: false,
        can_queue: true,
        can_control: true,
      });
      await wide();
      await joinVoice(page, s);
      await resize();
      await shot('2N-jukebox-strip', page.getByTestId('jukebox-status'));
    },
    MEDIA,
  );
});

// ===============================================================================================================
// 2O welcome, leaderboards, help, Library footer

test('@g3 2O welcome screen (new account) and 295 first-run welcome', async ({ browser }) => {
  const fresh = await newAccount(browser, 'welcome');
  await variants(
    browser,
    '2O-welcome',
    fresh.storage,
    async ({ page, goto, shot }) => {
      await goto('/channels/@me');
      await shot('2O-welcome', dialog(page, 'Welcome to SIDE ROOM'));
    },
    // VITE_SR_E2E mutes the welcome unless the tab asks for it.
    { setup: (ctx) => ctx.addInitScript(() => sessionStorage.setItem('sr-e2e-first-run', '1')) },
  );
});

test('@g3 2O leaderboards, help, library footer', async ({ browser }) => {
  await ownerTest(browser, '2O-pages', async ({ page, goto, shot }) => {
    await goto('/support/leaderboards');
    await shot('2O-leaderboards', page.getByRole('heading').first());
    await goto('/help');
    await shot('2O-help', page.getByRole('heading').first());
    await goto('/library');
    await page.keyboard.press('End');
    await shot('2O-library-footer', page.getByRole('contentinfo').or(page.getByRole('main')).last());
  });
});

// ===============================================================================================================
// Row 295: screens the round 1 sweep missed

test('@g3 295 unsuspend dialog', async ({ browser }) => {
  await asOwner(browser, async (api) => {
    const r = await apiPost<{ application: { id: string } }>(api, '/applications', {
      name: `Suspended ${randomBytes(3).toString('hex')}`,
      description: 'For the pictures.',
    });
    await apiPost(api, `/admin/developers/apps/${r.application.id}/suspend`, { reason: 'shots' });
  });
  await ownerTest(browser, '295-unsuspend', async ({ page, goto, shot }) => {
    await goto('/admin/review');
    await page.getByRole('tab', { name: 'All applications' }).click();
    await page.getByRole('button', { name: /^Unsuspend / }).first().click();
    await shot('295-unsuspend', dialog(page, /^Unsuspend /));
  });
});

test('@g3 295 denied permissions in dark', async ({ browser }) => {
  const { guildId } = await server(browser);
  const m = await member(browser);
  const uid = await withApi(browser, m.storage, myId);
  const channel = await newChannel(browser, 'denied');
  await asOwner(browser, async (api) => {
    const role = await apiPost<{ id: string }>(api, `/guilds/${guildId}/roles`, {
      name: 'Channel keeper',
      permissions: String((1n << 4n) | (1n << 28n)),
    });
    await apiPut(api, `/guilds/${guildId}/members/${uid}/roles/${role.id}`);
    await apiPut(api, `/channels/${channel}/permissions/${guildId}`, {
      type: 0,
      allow: '0',
      deny: String(1n << 28n),
    });
  });
  await variants(
    browser,
    '295-denied',
    m.storage,
    async ({ page, goto, shot }) => {
      await goto(`/settings/server/${guildId}/channels?channel=${channel}&tab=permissions`);
      await shot('295-denied-permissions', page.getByRole('heading').first());
    },
    { themes: [THEMES[1]] },
  );
});

test('@g3 295 bridge settings [mock: features, bridge]', async ({ browser }) => {
  const { guildId } = await server(browser);
  const creator = await asOwner(browser, myId);
  const module = {
    id: 'bridge.enabled',
    name: 'Discord bridge',
    description: 'Relay messages between this server and a Discord server.',
    section: 'Integrations, more',
    phase: 35,
    enabled: true,
    default_enabled: false,
    platform_disabled: false,
    owner_only: true,
    settings: {},
    schema: { fields: [] },
  };
  await ownerTest(browser, '295-bridge', async ({ page, goto, shot }) => {
    await page.route(`**/api/v1/guilds/${guildId}/sr/features`, async (route) => {
      const response = await route.fetch();
      const body = (await response.json()) as unknown;
      const list = (Array.isArray(body) ? body : (body as { features: unknown[] }).features).filter(
        (f) => (f as { id?: string }).id !== module.id,
      );
      list.push(module);
      await route.fulfill({
        response,
        json: Array.isArray(body) ? list : { ...(body as object), features: list },
      });
    });
    await mock(page, `**/api/v1/guilds/${guildId}/bridge/status`, {
      platform_on: true,
      module_on: true,
      connected: true,
      whole_server_available: false,
      bridge: {
        discord_guild_id: 'd1',
        discord_guild_name: 'Friends',
        bot_user_id: '1',
        bot_name: 'Relay',
        mode: 'selective',
        status: 'connected',
        intents_granted: (1 << 15) | 1,
        created_by: creator,
        created_at: 0,
        invite_url: 'https://discord.com/oauth2/authorize?client_id=1',
      },
      maps: [],
      queued: 0,
      dead_letters: 0,
      leftovers: [],
      is_owner: true,
    });
    await mock(page, `**/api/v1/guilds/${guildId}/bridge/discord-channels`, []);
    await goto(`/settings/server/${guildId}/bridge`);
    await shot('295-bridge-settings', page.getByText(/Connected to the Discord server/).first());
  });
});

test('@g3 295 watch party after the first picture [mock: playback]', async ({ browser }) => {
  const partyId = await linkParty(browser);
  await ownerTest(browser, '295-party', async ({ page, goto, shot }) => {
    await serveTone(page);
    await goto(`/cinema/party/${partyId}`);
    const load = page.getByRole('button', { name: 'Load', exact: true });
    if (await load.isVisible().catch(() => false)) await load.click();
    await page.waitForTimeout(6000);
    await shot('295-watch-party-later', page.getByRole('heading').first());
  });
});
