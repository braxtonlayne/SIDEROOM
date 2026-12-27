import { apiPost, expect, test } from '../support/fixtures';

/**
 * A message link opens with the linked message on screen (not at the top of the channel). The target sits
 * in the middle of more than a screenful, so neither the top nor the bottom of the channel shows it.
 */
test('a message link shows the linked message', async ({ seedUser, signedIn, browserName }) => {
  test.skip(browserName !== 'chromium', 'Scrolling is the same in every engine.');
  // Posting is paced for the channel's rate limit.
  test.slow();
  const { page, context } = await signedIn(await seedUser('link'));
  const guild = await apiPost<{ id: string; channels: { id: string; type: number }[] }>(
    context.request,
    '/guilds',
    { name: 'Message links' },
  );
  const channelId = guild.channels.find((c) => c.type === 0)!.id;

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
  await page.goto(`/channels/${guild.id}/${channelId}/${target}`);
  const linked = page.locator(`[data-message-id="${target}"]`);
  // The flash lasts two seconds, so it is looked for first.
  await expect(linked).toHaveAttribute('data-flash', '');
  await expect(linked).toBeInViewport();
});
