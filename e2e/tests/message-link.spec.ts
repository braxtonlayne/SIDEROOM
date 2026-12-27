import { apiPost, expect, test } from '../support/fixtures';

/**
 * A message link opens with the linked message on screen (not at the top of the channel). The target sits
 * in the middle of more than a screenful, so neither the top nor the bottom of the channel shows it.
 */
test('a message link shows the linked message', async ({ scenario, browserName }) => {
  test.skip(browserName !== 'chromium', 'Scrolling is the same in every engine.');
  // Posting is paced for the channel's rate limit.
  test.slow();
  const { a, guildId, channelId } = await scenario.ownerAndMember();
  const { page, context } = a;

  const ids: string[] = [];
  for (let n = 0; n < 13; n++) {
    const content = Array.from({ length: 10 }, (_, line) => `post ${n} line ${line}`).join('\n');
    const sent = await apiPost<{ id: string }>(
      context.request,
      `/channels/${channelId}/messages`,
      { content },
    );
    ids.push(sent.id);
    await page.waitForTimeout(1100);
  }

  const target = ids[6]!;
  const other = await apiPost<{ id: string }>(context.request, `/guilds/${guildId}/channels`, {
    name: 'elsewhere',
    type: 0,
  });
  /** Navigates inside the running app: a reload would lose the cached history. */
  const follow = (path: string) =>
    page.evaluate((to) => {
      history.pushState({}, '', to);
      dispatchEvent(new PopStateEvent('popstate'));
    }, path);

  // The fault needed a list that mounts with its history already loaded: see the channel, leave it, then
  // follow the link.
  await page.goto(`/channels/${guildId}/${channelId}`);
  await expect(page.locator(`[data-message-id="${ids[12]!}"]`)).toBeInViewport();
  await follow(`/channels/${guildId}/${other.id}`);
  await expect(page.getByRole('log', { name: 'Messages in elsewhere' })).toBeVisible();
  await follow(`/channels/${guildId}/${channelId}/${target}`);

  const linked = page.locator(`[data-message-id="${target}"]`);
  // The flash lasts two seconds, so it is looked for first.
  await expect(linked).toHaveAttribute('data-flash', '');
  await expect(linked).toBeInViewport();
});
