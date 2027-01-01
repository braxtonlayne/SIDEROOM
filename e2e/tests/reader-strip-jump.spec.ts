import { expect, test } from '../support/world';

/**
 * WEBMEDIA-8: in long-strip mode a jump (here End and Home) scrolls the strip, also after the observer has only
 * reported the page that is already current. The chapter is served by the spec itself (page.route), as in
 * keyboard-7-reader, so it runs without object storage.
 */
const PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==',
  'base64',
);

const chapter = {
  id: 'sj1',
  series_id: 'sj',
  edition_id: 'e1',
  number: 1,
  title: null,
  page_count: 3,
  format: 'images',
  published: true,
  published_at_ms: 1_700_000_000_000,
  release_group: 'Strip',
};

test('reader: a jump in long strip mode scrolls to the page', async ({ solo }) => {
  const page = solo.a.page;
  await page.route('**/cdn/sj-*.png', (route) =>
    route.fulfill({ contentType: 'image/png', body: PNG }),
  );
  await page.route(/\/api\/v1\/library\/chapters\/sj1\/pages$/, (route) =>
    route.fulfill({
      json: {
        chapter,
        // A vertical series opens as a long strip.
        reading_direction: 'vertical',
        pages: [0, 1, 2].map((i) => ({
          index: i,
          width: 800,
          height: 1200,
          is_double_spread: false,
          url: `/cdn/sj-${i}.png`,
          variants: [],
          blurhash: null,
        })),
        expires_at: 9_999_999_999,
        next_chapter_id: null,
        prev_chapter_id: null,
      },
    }),
  );
  await page.route('**/api/v1/library/series/sj', (route) =>
    route.fulfill({
      json: {
        series: {
          id: 'sj',
          kind: 'manhwa',
          title: 'Strip Tales',
          alt_titles: [],
          authors: [],
          artists: [],
          status: 'ongoing',
          synopsis: '',
          genres: [],
          tags: [],
          reading_direction: 'vertical',
          age_restricted: false,
          published: true,
          chapter_count: 1,
          follower_count: 0,
          cover_url: '/cdn/sj-cover.png',
          created_at_ms: 1,
          updated_at_ms: 2,
        },
        editions: [
          { id: 'e1', series_id: 'sj', language: 'en', label: 'Official', is_default: true },
        ],
        follow: null,
      },
    }),
  );
  await page.route('**/api/v1/library/series/sj/chapters?*', (route) =>
    route.fulfill({ json: { editions: [], volumes: [], chapters: [chapter] } }),
  );

  await page.goto('/library/r/sj1');
  const status = page.getByTestId('reader-status');
  await expect(status).toHaveText('Page 1 of 3');
  const item = (i: number) => page.locator(`.lib-strip-item[data-index="${i}"]`);
  await expect(item(0)).toBeInViewport();
  await expect(item(2)).not.toBeInViewport();
  await page.keyboard.press('End');
  await expect(item(2)).toBeInViewport();
  await expect(status).toHaveText('Page 3 of 3');
  await page.keyboard.press('Home');
  await expect(item(0)).toBeInViewport();
  await expect(status).toHaveText('Page 1 of 3');
});
