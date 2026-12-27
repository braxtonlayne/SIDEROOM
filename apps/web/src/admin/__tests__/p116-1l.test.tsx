import { beforeEach, describe, expect, it } from 'vitest';
import { screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { asStaff, http, HttpResponse, openAdmin, server } from './helpers';

const akira = {
  id: '10',
  kind: 'movie',
  title: 'Akira',
  alt_titles: [],
  year: 1988,
  genres: [],
  tags: [],
  languages: ['ja'],
  subtitle_languages: [],
  cast: [],
  directors: [],
  writers: [],
  studios: [],
  crew: [],
  age_restricted: false,
  external_ids: {},
  season_count: 0,
  episode_count: 0,
  has_trailer: false,
  playable: true,
  published: false,
  asset_id: '777',
  created_at_ms: 1_700_000_000_000,
  updated_at_ms: 1_700_000_000_000,
};

const probeAsset = (connected: boolean) =>
  server.use(
    http.get('*/api/v1/admin/cinema/titles', () =>
      HttpResponse.json({ items: [akira], total: 1, next_cursor: null }),
    ),
    http.get('*/api/v1/admin/cinema/titles/10', () =>
      HttpResponse.json({
        title: akira,
        seasons: [],
        episodes: [],
        variants: [],
        trailers: [],
        markers: [],
      }),
    ),
    http.get('*/api/v1/admin/cinema/assets/777', () =>
      HttpResponse.json({
        asset: { id: '777', state: 'uploaded' },
        probe_worker_connected: connected,
        jobs: [
          {
            job_id: '5',
            asset_id: '777',
            kind: 'probe',
            state: 'queued',
            priority: 10,
            attempt: 0,
            cancel_requested: false,
            created_at_ms: 1_700_000_000_000,
          },
        ],
      }),
    ),
  );

async function showStatus() {
  const user = userEvent.setup();
  openAdmin('cinema-catalog');
  await user.click(await screen.findByRole('button', { name: 'Edit Akira' }));
  await user.click(await screen.findByRole('tab', { name: 'Video and transcoding' }));
  await user.click(await screen.findByRole('button', { name: /Show transcode status/ }));
  expect(await screen.findByText('Waiting for a transcode worker.')).toBeInTheDocument();
}

const NONE = 'Uploads cannot be processed until a transcode worker is connected.';

describe('asset waiting for its probe (D-1074)', () => {
  beforeEach(() => asStaff({ perms: ['STAFF_BASIC', 'REVIEW_MEDIA', 'PUBLISH_MEDIA'] }));

  it('says uploads are off while Submissions is switched off (D-1107)', async () => {
    probeAsset(true);
    await showStatus();
    expect(
      screen.getByText(
        'Uploads are off. Turn on "Upload and ingest review queues" in Admin > Features.',
      ),
    ).toBeInTheDocument();
  });

  it('says so when no worker is connected', async () => {
    probeAsset(false);
    await showStatus();
    expect(screen.getByText(NONE)).toBeInTheDocument();
  });

  it('only says it is waiting when a worker is connected', async () => {
    probeAsset(true);
    await showStatus();
    expect(screen.queryByText(NONE)).toBeNull();
  });
});
