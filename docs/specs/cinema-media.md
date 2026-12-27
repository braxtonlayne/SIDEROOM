# Spec — The Cinema (movies, series, anime)

Phase 5 · Theme `sideroom` · Mockups `cinema-discover.jpg`, `cinema-movies.jpg` · Decisions: D-075, D-080–D-086, D-089, D-120.

## 1. Navigation
Top bar: `SIDE ROOM / The lounge · **The cinema** · The library`. Cinema header: door mark + `SIDE ROOM` / `C I N E M A` · **Discover · Movies · Series · Anime ✦ · Live TV • · My list · Shelves · My uploads** (the Movies, Series, Anime and Discover surfaces show only while `platform.storefront_categories` is on, and My uploads while `platform.ingest_queues` is on; both are off by default, D-400, so the Cinema opens on Shelves, `apps/web/src/cinema/Shell.tsx:63-78`, `routes.tsx:43`) · search · avatar (menu: Profile, My uploads, Upload, Requests, Settings, Back to Lounge; "My uploads" and "Upload" go to `/cinema/submit`, Upload with the new-submission form open, and "Requests" goes to the Library board for now, D-367). Footer: "Side Room *Cinema*" · "A little further from the ordinary." · About this library.

## 2. Pages

### 2.1 Discover (`/cinema`)
With `platform.storefront_categories` off (the default) `/cinema` redirects to `/cinema/shelves`, `GET /cinema/discover` and `GET /cinema/rows/{key}` answer 404, and `GET /cinema/trending` answers 404 while `platform.global_trending` is off (`crates/sr-api/src/module_gate.rs:143-148`).

| Block | Behavior |
|---|---|
| **Hero ("TONIGHT'S FEATURE")** | Full-bleed backdrop, title in display serif (italic second line), year · runtime · rating badge · genre, synopsis, `▷ Play` (or `Resume 42:10`), `ⓘ More info`, `Watch trailer` if one exists, carousel index "01 / THE EVENING SELECTION" with auto-advance (pauses on hover). Staff-curated (Collections & Spotlight), falling back to trending |
| **Recently explored** | Your recently viewed or started titles |
| **A good place to start** | Curated row |
| **Animation. *Without limits.*** | Banner card with a fanned poster collage → Anime room |
| **The anime room** | Anime row with `ANIME` corner tag |
| **One more episode** | Series row (continue-watching first) |
| **For the love of cinema** | Films row |
| Generated rows | Continue watching · Trending (scope: Friends / People you know / Global) · Because you watched X · New this week · Friends are watching · Requests fulfilled |

Poster card: 2:3 art, hover lift + quick actions (▷, `+` My list, ✓ watched, rating), title, "2024 · Film" / "2022 · Series" / "1998 · Anime," and a progress bar if started.

### 2.2 Movies / Series / Anime (`/cinema/movies|series|anime`)
Per the Movies mockup: eyebrow "— THE SIDE ROOM LIBRARY," H1 "The cinema." (the Series and Anime pages use their own heading copy), subline "Films for a night well spent.", genre filter chips (All, Science fiction, Adventure, Fantasy, Drama, Thriller, Comedy, Horror…, single select + "More"), **"Room selection ▾"** dropdown = curated collections, title count ("10 titles"), grid of poster cards with `+`. Extra filters drawer: year range, rating, runtime, audio language, subtitles, age-restricted (if confirmed), sort.

### 2.3 Title detail (`/cinema/t/:id`)
Backdrop + logo or title, metadata row (year, runtime or seasons count, content rating, genres), synopsis, `▷ Play`/`Resume`, `+ My list`, rate, **Watch together** (start a watch party → choose a Lounge channel or create a private party link), share to Lounge, **Download** (Patrons only: rendition picker), trailer. Series: season selector, episode list (still, number, title, runtime, synopsis, progress, watched mark, "mark season watched"). Tabs: Episodes · Details (cast/crew text fields, studios, original title, audio/subtitle languages, variants such as "Director's Cut") · Reviews · Comments · More like this · Contributors.

### 2.4 My list (`/cinema/my-list`)
Saved titles + Continue watching + Watch history (pause/clear) + custom lists (shareable, visibility private/friends/everyone).

### 2.5 Requests, Upload, My uploads
See the submissions spec. Upload and My uploads: `/cinema/submit` (RDY-MED-002, D-367); Upload is `/cinema/submit?new=1`. Both, the member submission routes of section 8.7 and the Requests board answer 404 while `platform.ingest_queues` / `platform.requests_board` are off (the default, D-400, D-404).

### 2.6 Live TV
See the cinema-live-tv spec.

## 3. Player
- hls.js (MSE) or native HLS (Safari/iOS). Adaptive 1080p/720p/480p ladder, manual quality override, data saver (cap 480p).
- Controls: play/pause, ±10s skip, scrubber with thumbnail sprites (generated during transcode: one frame every 10s, as a WebVTT sprite map), volume, playback speed 0.5–2×, audio track picker, subtitles (WebVTT + ASS via JASSUB, size/color/background styling), full screen, Picture-in-Picture, AirPlay/Remote Playback API, remote playback (the browser's Remote Playback API, or the AirPlay picker in Safari; the Chromecast Web Sender SDK is not used, `apps/web/src/cinema/player/Player.tsx:107`), keyboard shortcuts (space, ←/→, ↑/↓, F, M, C, <, >).
- **Skip intro / skip credits** buttons from `chapters/markers` (set by reviewers or auto-detected later).
- **Next episode** card at credits with a 10s countdown. Autoplay toggle.
- Resume from `watch_progress` (saved every 10s and on pause/unload). Marked watched at ≥ 90%.
- "Are you still watching?" after 3 auto-played episodes.
- Watching presence → Lounge activity (D-120 privacy).
- Signed segment URLs expire after 6 hours and are refreshed transparently.

## 4. Ingest & transcoding (D-086)
1. Upload original (any size) → `video_assets.state = uploaded`.
2. Probe (`ffprobe` JSON, see 4.1): duration, streams, codecs, HDR flags, interlace detection, audio languages, embedded subtitles. The transcode worker runs it on the downloaded original (D-1074); the server probes in-process only when `SR_FFPROBE` is set.
3. A low-res **review proxy** (480p, fast CPU encode or the first GPU job) lets reviewers watch before approval.
4. On approval: enqueue a **ladder job** → GPU worker produces:
   - H.264 High, CMAF/fMP4 HLS, 6s segments, 2s GOP, closed GOP aligned across rungs.
   - Renditions: 1080p ~6 Mbps, 720p ~3 Mbps, 480p ~1.5 Mbps (capped at the source resolution; **never above 1080p**). HDR → SDR tone-map (zscale/tonemap). Deinterlace when needed.
   - Audio: AAC-LC stereo 160 kbps per audio track (plus optional 5.1 AAC 384 kbps passthrough rung).
   - Subtitles → WebVTT. ASS also kept for styled rendering.
   - Thumbnail sprite sheet + VTT, poster frame candidates.
   - Segment index (durations) stored in `renditions.segment_index` for the Live TV stitcher.
5. Originals are kept (Storage Box or Garage cold bucket) for re-transcoding. The proxy is deleted after publishing.
6. Storage budget ≈ 4.7 GB per hour of content (doc 08).

### 4.1 Implementation map (CIN-ING-*)

The pipeline is pure logic behind ports, so it is unit-tested without FFmpeg. `ffmpeg-next` is **not linked** in the default build (ADR-0005 is honoured through the `native-ffmpeg` cargo feature, off by default and reserved for an in-process path); the default path spawns the `ffprobe`/`ffmpeg` command-line tools with argument vectors (never a shell) through `sr_media::runner::CommandRunner`.

| Item | Where |
|---|---|
| Probe (001) | `sr-media::probe`: `ffprobe -print_format json` parsed into `ProbeResult` (4 MiB JSON cap, 256-stream cap, sanitised strings, lenient numbers) |
| Review proxy plan (002), ladder planner (003) | `sr-media::plan`: `plan_proxy_job`, `plan_ladder_job` |
| Worker API (004) | `sr-media::worker_api` (types, `JobStore`/`OutputStorage` ports, `WorkerService`, in-memory stores) and `sr-media::http` (axum router) |
| Transcoder (005) | `sr-transcoder`: `encoders` (NVENC detection), `args` (ffmpeg argument vectors), `progress`, `worker` (state machine), `http_client` |
| Playlists (007) | `sr-media::playlist` |
| ASS/SRT to WebVTT, sprite map (008) | `sr-media::subtitles` |
| Retention (009), re-transcode (011) | `sr-media::retention`, `sr-media::retranscode` |
| Images and guide (006) | `deploy/docker/transcoder*.Dockerfile`, `deploy/TRANSCODER.md` |

### 4.2 Planning rules

- **Ladder**: the templates are 1080p (6000 kbps), 720p (3000), 480p (1500), each a bounding box (1920x1080, 1280x720, 854x480). A rung exists when its box is not larger than the source in both dimensions (so a 1920x800 scope film keeps a full-width 1080p-class rung of 1920x800), never above `max_height` (1080), never upscaled; sample aspect ratio is applied first (anamorphic DVD). A source smaller than every rung gets one native-size rung. Bitrate scales with the pixel area actually used (floor 20%).
- **Frame rate and GOP**: one constant output rate for all rungs (23.976/29.97/59.94 snap to their fractions, above 60 halves); GOP = 2 s of frames (`48` at 23.976), `scenecut` off, closed GOP, so keyframes land on identical frames in every rung and 6 s segments are 3 GOPs. The profile version (`PROFILE_VERSION`) is stored per rendition for "re-transcode everything older than profile N".
- **HDR to SDR**: HDR10, HDR10+, HLG and Dolby Vision profiles with an HDR10/HLG base layer go through `zscale` + `tonemap=hable` per rung (after scaling, to keep the float RGB work small). Dolby Vision profile 5 has no base layer and needs a `libplacebo` build; the planner warns and the worker refuses the job (non-retryable) when the filter is missing.
- **Audio**: one stereo AAC (160 kbps, 48 kHz) per language (the track with the most channels; commentary dropped unless `keep_commentary`), preferred languages first, at most 8; optional 5.1 AAC (384 kbps) when `keep_surround` and the source has 6+ channels. Each is its own audio-only fMP4 HLS rendition (EXT-X-MEDIA group `aud`).
- **Subtitles**: text tracks (SRT, ASS/SSA, WebVTT, mov_text) are extracted by ffmpeg (ASS to `.ass`, others to `.srt`) and converted to WebVTT by the Rust converter; ASS files are retained and embedded fonts are dumped to `fonts/`. Bitmap tracks (PGS, VobSub, DVB) are recorded in `skipped_subtitles` as `image_based_ocr_later`.
- **Sprites and posters**: one thumbnail every 10 s, 160 px wide, 10x10 tiles per JPEG sheet, plus a WebVTT map with `#xywh=` fragments; 5 poster candidates between 10% and 70% of the runtime.
- **Proxy**: one MP4, at most 854x480 and 30 fps, `libx264 -preset veryfast -crf 30` (or `h264_nvenc -preset p1`), AAC 96 kbps, `+faststart`.

### 4.3 Output layout (relative to the asset root, forward slashes)

```
v/<rung>/index.m3u8 init.mp4 seg_00000.m4s ...     video renditions (1080p, 720p, 480p)
a/<nn>-<lang>-<stereo|51>/index.m3u8 init.mp4 seg_*.m4s   audio renditions
subs/<nn>-<lang>.vtt (+ .ass when the source was ASS)
fonts/<name>.ttf|otf|...                             embedded fonts (ASS only)
sprites/sheet-001.jpg ... and sprites/sprites.vtt
posters/candidate-1.jpg ...
proxy/proxy.mp4                                      review proxy job only
```

### 4.4 Worker API

All routes are under `/api/v1/transcode/worker` and need `Authorization: Bearer <worker token>`. The token is created in Admin → Transcoding; only its SHA-256 is stored. Errors are `{ "code", "message" }` with the statuses below. The routes are built by `sr_media::http::router(Arc<WorkerService>)` and merged into sr-server (phase 7, section 11); they are plain axum, not part of `openapi.json`.

| Method and path | Purpose | Body → response |
|---|---|---|
| `POST /register` | Announce name, version, capabilities (NVENC, encoders, hwaccels, concurrency, libplacebo, and the optional `gpu` name). Same token + name keeps the worker id | `RegisterRequest` → `{ worker_id, heartbeat_secs, lease_secs, poll_secs }` |
| `POST /workers/{worker_id}/heartbeat` | Liveness; also recycles jobs whose lease expired | `{ active_jobs }` → `{ cancel_jobs[], drain }` |
| `POST /workers/{worker_id}/claim` | Atomically claim the best queued job (priority desc, then age; proxies are queued with high priority) | `{ kinds[] }` → `{ job: null \| ClaimedJob }` |
| `POST /jobs/{job_id}/progress` | Stage, percent, fps, speed; extends the lease | `ProgressRequest` → `{ cancel, lease_expires_at }` |
| `POST /jobs/{job_id}/uploads` | Start a presigned multipart upload of one output | `{ path, size }` → `{ upload_id, part_size, parts[{part_number,url}], content_type, expires_at }` |
| `POST /jobs/{job_id}/uploads/{upload_id}/complete` | Finish it with the part ETags | `{ parts[{part_number,etag}] }` → `{ ok }` |
| `POST /jobs/{job_id}/complete` | Finish the job: output list, segment index per rendition, encoder, wall time, log tail | `CompleteRequest` → `{ ok }` |
| `POST /jobs/{job_id}/fail` | Fail (retryable or not) or acknowledge a cancel, with stage, message and log tail | `FailRequest` → `{ ok }` |

**GPU name (D-705).** `capabilities.gpu` is optional (`#[serde(default)]`: a worker built before it sends none and still registers). The worker fills it from `nvidia-smi --query-gpu=name --format=csv,noheader` (3 second limit, one argument vector, no shell) and only when its NVENC test encode worked; a missing program or a failure is no name, never an error, and a worker held to the CPU (`--force-cpu`) sends none. ffmpeg prints no device name during the probe, so that program is the only source. The name is the worker's own text: the server keeps at most 80 printable characters (control and direction-changing characters dropped, trimmed; empty is none) where it stores a registration.

`ClaimedJob` carries the job id, attempt, `spec` (`proxy` plan or `ladder` plan, so the worker needs no server-side logic), a **signed GET URL of the original** (8 h, `/cdn/originals/<key>?ex=&sig=`), its size and extension, the lease expiry and a maximum output budget (max of 20 GiB and 2x the original).

Rules the service enforces:
- **Lease**: 120 s, extended by every progress call. After expiry the job is requeued (attempt counter kept; 3 attempts) and the old worker gets `410 lease_expired` and must stop silently. `403`/`404`/`409`/`410` all mean "this job is no longer yours".
- **Output sandbox**: relative paths of letters, digits and `._- `, at most five components, no dot-files, a known extension (`m3u8 mp4 m4s vtt ass jpg ttf otf ttc woff woff2`), and under a directory the job's plan allows. The content type comes from the extension, never from the client. Single files up to 4 GiB, parts 16 MiB (max 10,000), at most 200,000 files, total within the job budget.
- **Staging keys**: outputs land at `transcode/<job_id>/<attempt>/<path>`; the catalog promotes them to the asset's final prefix when it accepts `complete`.
- **Completion check**: every path in the plan's required outputs was uploaded and finished, declared sizes match, each rung has a non-empty segment index whose segments exist. Logs are clipped to 32 KiB with control characters removed.
- **Cancel**: an admin cancel of a queued job is immediate; for a running job the flag is returned by `progress` and `heartbeat`, and the worker answers `fail` with `cancelled: true`.
- Presigned multipart uses part-level SigV4 presigning (`sr_storage::s3multipart`, section 11). Storage that cannot presign parts uses `SinglePutStorage` with `ServiceConfig::single_part()` (every output is one presigned PUT).
- A third job kind, `remux` (Patron downloads, section 5), is claimed like the others; its claim carries `inputs` (a signed URL per stored file of the rendition) and the worker writes `remux/video.mp4`.

### 4.5 Proposed tables (the proposal; the tables as built are in section 11.1)

```sql
CREATE TABLE worker_tokens   (id bigint PRIMARY KEY, name text NOT NULL, token_sha256 text NOT NULL UNIQUE,
                              created_by bigint NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), revoked_at timestamptz);
CREATE TABLE transcode_workers(id text PRIMARY KEY, token_id bigint NOT NULL REFERENCES worker_tokens(id),
                              name text NOT NULL, version text NOT NULL, capabilities jsonb NOT NULL,
                              last_seen_at timestamptz NOT NULL, drain boolean NOT NULL DEFAULT false,
                              UNIQUE (token_id, name));
CREATE TABLE video_assets    (id bigint PRIMARY KEY, title_id bigint, episode_id bigint,
                              state text NOT NULL,            -- uploaded|probing|proxy_ready|in_review|approved|transcoding|published|rejected|removed|failed
                              original_key text, original_size bigint, original_tier text NOT NULL DEFAULT 'hot',
                              probe jsonb, duration_ms bigint, profile_version int,
                              published_at timestamptz, ended_at timestamptz, original_downloads boolean NOT NULL DEFAULT false);
CREATE TABLE renditions      (id bigint PRIMARY KEY, asset_id bigint NOT NULL REFERENCES video_assets(id) ON DELETE CASCADE,
                              kind text NOT NULL,             -- video|audio|subtitle|sprite|poster|proxy
                              name text NOT NULL, playlist_key text, width int, height int, bandwidth_bps bigint,
                              codecs text, language text, label text, is_default boolean, forced boolean,
                              segment_index jsonb, profile_version int NOT NULL);
CREATE TABLE transcode_jobs  (id bigint PRIMARY KEY, asset_id bigint NOT NULL REFERENCES video_assets(id) ON DELETE CASCADE,
                              kind text NOT NULL, spec jsonb NOT NULL, state text NOT NULL,   -- queued|running|succeeded|failed|cancelled
                              priority smallint NOT NULL, attempt int NOT NULL DEFAULT 0, worker_id text REFERENCES transcode_workers(id),
                              lease_expires_at timestamptz, cancel_requested boolean NOT NULL DEFAULT false,
                              progress jsonb, error text, log_tail text, encoder text,
                              created_at timestamptz NOT NULL DEFAULT now(), finished_at timestamptz);
CREATE INDEX transcode_jobs_claim ON transcode_jobs (priority DESC, id) WHERE state = 'queued';
CREATE TABLE transcode_uploads(job_id bigint NOT NULL REFERENCES transcode_jobs(id) ON DELETE CASCADE,
                              upload_id text NOT NULL, path text NOT NULL, key text NOT NULL, size bigint NOT NULL,
                              finished boolean NOT NULL DEFAULT false, PRIMARY KEY (job_id, path));
```

`claim_next` is one statement: `UPDATE transcode_jobs SET state='running', attempt=attempt+1, worker_id=$1, lease_expires_at=now()+$2 WHERE id = (SELECT id FROM transcode_jobs WHERE state='queued' AND kind = ANY($3) ORDER BY priority DESC, id FOR UPDATE SKIP LOCKED LIMIT 1) RETURNING *`.

### 4.6 Playlists and signed URLs

`sr-media::playlist` renders the master playlist (audio group `aud`, subtitle group `subs`, variants ascending by bandwidth so playback starts on the smallest rung), the fMP4 media playlists, the one-segment subtitle playlists and the sprite VTT. Every URL in a rendering is signed with the same expiry, `now + 6 h` (`UrlSigner`, implemented by `CdnSigner`). `grant()` returns `{ master_url, expires_at, refresh_at }` (refresh 10 minutes early); the playback endpoint calls it after the permission check and the refresh endpoint calls it again with the same check. Nothing is stored per viewer.

### 4.7 Not exercised with real ffmpeg (when written)

Since then `.github/workflows/media.yml` runs the whole path with a real ffmpeg on a GitHub runner (weekly, on dispatch and on pull requests that touch the pipeline): upload, probe, proxy, ladder with a real `sr-transcoder` worker, playback of every segment, re-transcode, Patron download and the slate (`deploy/scripts/media-smoke.mjs`, `docs/dev/media-pipeline-test.md`; the source there is a 20 s 720p clip, so 4K, HDR, NVENC and Dolby Vision paths are still unexercised). The rest of this paragraph is what was true when it was written. No ffmpeg or ffprobe was available then. The argument vectors, the filter graphs (including the zscale/tonemap and libplacebo chains, the `-dump_attachment` font extraction and the HLS muxer's init-segment placement), the NVENC options and the progress parser are checked against **canned output and fake runners only**. First run on a machine with FFmpeg 6 or newer should be a `sr-transcoder --check` and one proxy plus one ladder job on a short sample, comparing the produced tree with section 4.3.

## 5. Downloads (Patron, D-075)
Download = progressive MP4 remux of the chosen rendition (generated on demand by a job, cached for 7 days) or the original if staff enable "original downloads" per title. Links are signed and single-user, with a rate limit (e.g. 20 downloads/day).

## 6. Social
Ratings (1–10), reviews (spoiler toggle), episode comments, lists, trending scopes (Friends / Known / Global, same algorithm as the Library), "Friends are watching" row, contributor credits per movie and episode (D-074).

## 7. Acceptance criteria
- [ ] Discover and Movies match the mockups at desktop widths, with no "Board" link and no demo labels. _(a visual judgement; not re-checked here, and both pages are off by default, D-400)_
- [ ] A 4K HDR source becomes a 1080p SDR ladder. No rendition exceeds 1080p. _(built: the planner caps at `max_height` 1080 and tone-maps HDR, `crates/sr-media/src/plan.rs`, section 4.2, unit-tested; left: the CI run uses a 720p SDR source, no real 4K HDR file has been transcoded)_
- [ ] Playback starts in < 2s on broadband, and switches quality without stalls on throttled networks (Playwright + network shaping). _(not built: searched `e2e/` for network shaping and a playback-start timing; none)_
- [ ] Resume position syncs across devices within 10s. _(built: 10 s heartbeat and `SR_CINEMA_UPDATE`, section 9.3; left: no test or run measures it)_
- [x] Non-Patrons get 403 on download endpoints. _(`crates/sr-api/src/routes/cinema_media/tests.rs:668`; the CI stage `download` of `deploy/scripts/media-smoke.mjs` asserts 403 before the grant)_
- [ ] Safari iOS (PWA) plays HLS with subtitles and resumes correctly. _(left: needs a real device run, none recorded)_

## 8. HTTP API as built (catalog)

Owner: `p6-cinema-data` (crate `sr-cinema`, `sr-db::cinema_repo`, `sr-api::routes::cinema`). This section is the contract the web agents code against; it was written before the code and is kept in step with it. Later changes are listed at the end of the handoff (`docs/dev/handoff/feat-p6-cinema-data.md`). Playback manifests, assets, renditions and transcoding (CIN-ING) and watch progress, lists, ratings and the other social tables (CIN-SOC, CIN-MY) belong to other work and are not in this section.

Conventions (same as the Library): ids are Snowflakes and travel as decimal **strings**; timestamps are Unix **milliseconds**; every route needs a session (401 otherwise); errors use the standard `{code, message}` body; unknown, unpublished or merged-away objects are 404 (a merged title answers with its target).

### 8.1 Kinds and age restriction (D-184)

* `kind` is `movie`, `series` or `anime`. An `anime` title is episodic when it has seasons, otherwise it is a single film (playable through the title's own asset). Doc 04 listed four kinds (`anime_series`, `anime_movie`); the catalog uses three because the episode structure already tells them apart.
* Every account sees age-restricted titles everywhere (browse, search, rows, detail, seasons, episodes, artwork). `age=include|hide|only` on listings, default `include`; a member who set `cinema.hide_age_restricted: true` in the user settings blob (`{"cinema": {"hide_age_restricted": true}}`, default false) gets `hide` as the default. An explicit `age=` always wins. The same flag leaves restricted titles out of search suggestions.
* **Opening** a restricted title (the `/play` routes below, and the trailers' `asset_id`) answers **403 code 900011** `AGE_CONFIRMATION_REQUIRED` until `accounts.age_confirmed_at` is set (`POST /sr/age-gate {over_18:true}`, D-032); retry afterwards. Other cinema backends gate on the same rule through `CinemaService::resolve_play`.

### 8.2 Member routes (`/cinema/*`)

| Route | Result |
|---|---|
| `GET /cinema/discover` | `Discover {hero: Row, rows: Row[]}` |
| `GET /cinema/rows/{key}?limit=&...` | `Row` (`limit` 1..50, default 20; other query params go to provider rows, e.g. `scope=friends\|known\|global`) |
| `GET /cinema/collections?surface=` | `CollectionList {items: Collection[]}` (published, by `position`); `surface` is `discover\|movies\|series\|anime` |
| `GET /cinema/titles` | `TitlePage {items: Title[], total, next_cursor?}` browse, see 8.4 |
| `GET /cinema/facets?kind=` | `Facets` for the genre chips and the filters drawer |
| `GET /cinema/titles/{id}` | `TitleDetail {title, seasons, variants, trailers, markers}` |
| `GET /cinema/titles/{id}/episodes?season=&limit=&after=` | `EpisodeList {seasons, episodes, next_cursor?}` |
| `GET /cinema/episodes/{id}` | `Episode` |
| `GET /cinema/titles/{id}/markers`, `GET /cinema/episodes/{id}/markers` | `MarkerList {markers: Marker[]}` |
| `GET /cinema/titles/{id}/play?variant=` | `PlayTarget`, 403 `900011` for a restricted title without age confirmation |
| `GET /cinema/episodes/{id}/play` | `PlayTarget` (same gate) |
| `GET /cinema/search?q=&limit=&kind=` | `InstantSearch {titles, people, genres, tags}` (`limit` 1..50, default 8) |

#### Title

```
Title {
  id, kind, title, original_title?, alt_titles[], year?, runtime_min?, content_rating?,
  synopsis, tagline?, genres[], tags[], languages[], subtitle_languages[],
  cast[], directors[], writers[], studios[], crew[],      // free text lists (D-089)
  age_restricted, poster_url?, backdrop_url?, logo_url?,  // signed /cdn/cinema/... links
  external_ids: {imdb?, tmdb?, ...},
  season_count, episode_count,                            // published seasons/episodes
  has_trailer, playable,                                  // playable: something can be opened
  published, published_at_ms?, last_content_at_ms?, created_at_ms, updated_at_ms,
  asset_id?                                               // staff routes only
}
```

`RowItem` is a `Title` plus optional `episode_id`, `progress_percent` (0..100) and `reason` (row-provider extras), flattened into one object. `Season {id, title_id, number, name?, synopsis?, poster_url?, episode_count}`. `Episode {id, title_id, season_id, season_number, number, absolute_number?, title, synopsis, air_date? ("YYYY-MM-DD"), runtime_min?, still_url?, playable, published, published_at_ms?, asset_id?}`. `Variant {id, title_id, label, notes?, runtime_min?, playable, position, asset_id?}` (the title itself is the default cut; variants are the other cuts, for example "Director's Cut"). `Trailer {id, title_id, label, kind (trailer|teaser|clip), language?, playable, age_gated, asset_id?}` (`asset_id` is withheld for a restricted title until the account confirmed its age). `Marker {kind (intro|credits|recap), start_ms, end_ms}` (staff routes add `id` and `source`).

`PlayTarget {title_id, episode_id?, variant_id?, asset_id, title, episode_title?, season_number?, episode_number?, runtime_min?, age_restricted, markers[], next_episode_id?, previous_episode_id?}`. `asset_id` is what the ingest/playback routes take; `next_episode_id` follows season then episode order over published, playable episodes.

#### Rows

`Row {key, kind (curated|generated|provided), display (row|hero|banner), title, eyebrow?, subtitle?, collection_id?, explore?, items: RowItem[]}`. `explore` is a query string for `GET /cinema/titles` that lists the same set ("Explore all"). Keys:

* generated: `new-this-week` (changed in the last 7 days), `recently-added`, `anime-room`, `one-more-episode` (episodic titles by latest episode), `films` ("For the love of cinema"), `animation-banner` (display `banner`, the fanned poster collage), `genre:<name>`;
* curated: `collection:<id>` and the spotlight rows (display `hero`);
* provided (other backends plug these in through `RowProvider`, section 8.6): `continue-watching`, `recently-explored`, `trending`, `because-you-watched`, `friends-watching`, `requests-fulfilled`. A key nobody provides is 404 on `/cinema/rows/{key}` and simply absent from `discover`.

`discover` order: hero, continue-watching, recently-explored, the curated rows for surface `discover`, animation-banner, anime-room, one-more-episode, films, trending, because-you-watched, new-this-week, friends-watching, requests-fulfilled, recently-added. Empty rows are left out. The hero is the published collection with `display=hero` for the surface (staff-curated), falling back to the newest published titles that have a backdrop.

`Collection {id, slug, name, eyebrow?, blurb?, display, surfaces[], position, published, item_count}`.

#### 8.3 Facets

`Facets {genres: [{name, count}], ratings: [{name, count}], languages: [{name, count}], subtitle_languages: [{name, count}], year_min?, year_max?, runtime_max?, total}` over the published titles of `kind` (all kinds when omitted).

#### 8.4 Browse parameters

`GET /cinema/titles`: `kind`, `genres` (csv, every one), `exclude_genres` (csv), `tags` (csv), `year_from`, `year_to`, `rating` (csv of content ratings, any), `runtime_min`, `runtime_max` (minutes), `language` (audio, BCP 47), `subtitle_language` (both read in the short form: `eng` is `en`, D-719), `age` (`include|hide|only`), `collection` (collection id, "Room selection"), `sort` (`updated` default, `newest`, `title`, `year`, `runtime`, `curated` only with `collection`), `order` (`asc|desc`, default depends on the sort: title, runtime and curated ascending, the others descending), `limit` (1..100, default 24), `cursor` (the previous page's `next_cursor`). Keyset pagination: `next_cursor` is absent on the last page; a cursor made for another sort is 400. `total` is the count for the filters, independent of the cursor.

### 8.5 Staff routes (`/admin/cinema/*`)

Staff session required (401/403). Every successful change is written to the staff access log (`cinema.title.create`, `cinema.title.publish`, `cinema.episode.update`, `cinema.collection.update`, ...). Permissions (doc 07): `PUBLISH_MEDIA` creates, edits and publishes; `DELETE_CONTENT` deletes titles, seasons and episodes; unpublishing takes either; merging takes both; collections take `MANAGE_COLLECTIONS`.

| Route | Body -> result |
|---|---|
| `GET\|POST /admin/cinema/titles` | list (filters `kind`, `published`, `title`, `age`, `sort`, `order`, `limit`, `offset`; drafts included) -> `TitlePage`; `TitleInput` -> 201 `Title` |
| `GET\|PUT\|DELETE /admin/cinema/titles/{id}` | `AdminTitleDetail {title, seasons, episodes, variants, trailers, markers}` (everything, unpublished too); `TitleInput` -> `Title`; 204 |
| `POST /admin/cinema/titles/{id}/publish`, `/unpublish` | `Title` (publish needs something playable, else 409) |
| `POST /admin/cinema/titles/{id}/merge` | `{target_id}` -> target `Title` |
| `POST /admin/cinema/titles/{id}/artwork` | `{slot: poster\|backdrop\|logo\|still\|season-poster, content_type: image/webp\|image/jpeg\|image/png}` -> `ArtworkUpload {key, upload_url, content_type, expires_in_secs}`: `PUT` the image to `upload_url` (same `Content-Type`), then save `key` as `poster_key` / `backdrop_key` / `logo_key` / `still_key` / a season's `poster_key` |
| `PUT /admin/cinema/titles/{id}/asset` | `{asset_id: string\|null}` -> `Title` (links the playable asset; the asset tables belong to the ingest work) |
| `GET|POST /admin/cinema/assets/{id}/subtitles`, `PATCH|DELETE .../subtitles/{track_id}` | the subtitles manager of a video asset (D-685): the tracks, an uploaded subtitle file, edits and the delete of an uploaded track; section 11.4. The Admin screen is the Subtitles block of the asset panel in the title editor (label, language, default, forced and hearing-impaired switches, Hide or Show for a track from the file, Delete for an uploaded one, Add subtitles with progress and the server's reason when it refuses) |
| `POST /admin/cinema/titles/{id}/seasons` | `SeasonInput` -> 201 `Season` |
| `PUT\|DELETE /admin/cinema/seasons/{id}` | `SeasonInput` -> `Season`; 204 |
| `POST /admin/cinema/seasons/{id}/episodes` | `EpisodeInput` -> 201 `Episode` |
| `PUT\|DELETE /admin/cinema/episodes/{id}` | `EpisodeInput` -> `Episode`; 204 |
| `POST /admin/cinema/episodes/{id}/publish`, `/unpublish` | `Episode` (publish needs an asset, else 409) |
| `PUT /admin/cinema/episodes/{id}/asset` | `{asset_id\|null}` -> `Episode` |
| `POST /admin/cinema/titles/{id}/variants`, `PUT\|DELETE /admin/cinema/variants/{id}` | `VariantInput` -> `Variant` |
| `POST /admin/cinema/titles/{id}/trailers`, `PUT\|DELETE /admin/cinema/trailers/{id}` | `TrailerInput` -> `Trailer` |
| `PUT /admin/cinema/titles/{id}/markers`, `GET\|PUT /admin/cinema/episodes/{id}/markers` | `{markers: [{kind, start_ms, end_ms}]}` replaces the set -> `MarkerList` |
| `GET\|POST /admin/cinema/collections` | all collections, drafts too; `CollectionInput` -> 201 `Collection` |
| `GET\|PUT\|DELETE /admin/cinema/collections/{id}` | `CollectionDetail {collection, items: Title[]}`; `CollectionInput` -> `Collection`; 204 |
| `PUT /admin/cinema/collections/{id}/items` | `{title_ids: string[]}` (ordered, replaces) -> `CollectionDetail` |

`TitleInput` carries the editable fields of `Title` (`kind`, `title`, `original_title`, `alt_titles`, `year`, `runtime_min`, `content_rating`, `synopsis`, `tagline`, `genres`, `tags`, `languages`, `subtitle_languages`, `cast`, `directors`, `writers`, `studios`, `crew`, `age_restricted`, `poster_key`, `backdrop_key`, `logo_key`, `external_ids`); artwork keys must start with `cinema/`. A published title always has something playable: unlinking the last asset, unpublishing or deleting the last published episode (or its season) unpublishes the title. The asset link is deliberately not part of the metadata input, so editing metadata never unlinks a playable asset. `SeasonInput {number, name?, synopsis?, poster_key?}`, `EpisodeInput {number, absolute_number?, title, synopsis, air_date?, runtime_min?, still_key?}`, `VariantInput {label, notes?, runtime_min?, asset_id?, position?}`, `TrailerInput {label, kind, language?, asset_id?}`, `CollectionInput {slug, name, eyebrow?, blurb?, display (row|hero|banner), surfaces[], position, published}`.

### 8.6 Plugging in user-data rows (`RowProvider`)

Rows that need user data are produced by the social work through `sr_cinema::RowProvider` (`key()`, `async row(&RowContext) -> Option<ProvidedRow>`); register with `CinemaService::with_provider`. The provider returns ordered `RowEntry {title_id, episode_id?, progress_percent?, reason?}`; the service loads the titles through the viewer's scope (published, age filter), so a provider cannot leak a draft. Catalog changes that social tables must follow (a merge) reach them through `sr_cinema::CatalogObserver::title_merged`.

### 8.7 Member video submissions (`/submissions/{id}/cinema/*`, RDY-MED-001)

A member sends a film, a series or new episodes through the review pipeline (spec 11.7 for the kinds). `POST /submissions` with kind
`cinema.title` (`{kind: movie|series|anime, title, year?, synopsis?, ...TitleInput}`) or `cinema.episodes` (`{title_id, season?, episodes?: []}`
for a published series; the list may be empty, the member adds episodes afterwards) writes an unpublished draft through the catalog with the
sponsored actor of the kind. The routes below build that draft. All need a session. Writes are the submitter's while the submission is a draft or
has changes requested (409 otherwise); metadata writes (`title`, `episodes/{id}` `PUT`) are also open to the reviewer holding the claim (D-255)
and show on the timeline as `metadata_edited`. Everything stays inside the one title of the submission: an episode the submission does not own, or a
published one, answers 404, and a video must be an upload of the caller (400 otherwise).

| Route | Result |
|---|---|
| `GET .../cinema/draft` | `{draft: {new_title, title, seasons, episodes, published_episodes}, items: [{target_kind, target_id, season_number?, number?, label, video?}], pending: [{video, target_kind, target_id, part_size, part_count}]}`; `video` is `{asset_id, state, error?, filename, size_bytes, duration_ms?, has_proxy, playable}` with the asset states of the media pipeline. Submitter or reviewer of the kind. |
| `PUT .../cinema/title` | `TitleInput` -> `Title`. New titles only (409 for new episodes of a published series). Stored artwork keys stay; a key in the body is ignored. A film cannot become a series (or the other way) once it has a video. |
| `POST .../cinema/episodes` | `{season?, number, title, synopsis, air_date?, runtime_min?}` -> 201 `Episode`; series only (409 for a film), 409 when the number is taken. |
| `PUT\|DELETE .../cinema/episodes/{id}` | `EpisodeInput` -> `Episode`; 204 (the video it had is given up). |
| `POST .../cinema/files` | `{filename, size_bytes, season?, episode?, episode_id?}` -> 201 `{item, created, asset_id, part_size, part_count, parts: [{part_number, url}], expires_in_secs, warnings, resumable}`. A film takes its video on the title. For a series the season and episode come from the body or from the file name (`sr_media::naming::parse_path`, the naming tester's rules; a multi-episode file warns and takes the first number); the draft episode is created when it is new, and a number that exists in the catalog (published) is a 409. The file must be a known video container (400 for subtitles, artwork and others), at most `cinema.upload.max_gb` (400), and counts against the daily upload allowance (409, staff exempt). A refused file leaves no empty episode behind. |
| `GET .../cinema/uploads/{asset}` | The `video` object above (poll while it processes). |
| `GET .../cinema/uploads/{asset}/parts` | `{part_size, part_count, received, missing: [{part_number, url}], expires_in_secs}`, from the store's `ListParts` (409 when the storage cannot resume, or the upload is complete). |
| `POST .../cinema/uploads/{asset}/complete` | 202 `video`. Completes the multipart upload from the parts the store holds (the browser never needs the ETags; a missing or wrongly sized part is a 409 that names it), checks the object size against the announced size, queues the probe and attaches the video to its film or episode, replacing (and giving up) a video it had. Repeating it is harmless. |
| `DELETE .../cinema/uploads/{asset}` | 204. Aborts the multipart upload and discards the reserved asset (409 once complete: upload another video to replace it). |

The upload sessions (the object store's upload id, which the browser never sees) live in `cinema_submission_uploads` (migration 1240). An upload
that is never completed expires with its media slot (24 h). Processing is the normal pipeline: probe, review proxy, ladder (`auto_ladder` stays on);
the submission is ready when every video is `published` (spec 11.7), and reviewers watch the 480p proxy at `/admin/review/submissions/{id}/media`.
Artwork keeps its own route (`POST /submissions/{id}/artwork/{poster|backdrop}`, new titles only). Reviewer decisions are written to the staff access
log by the review routes as for every kind.

## 9. Social and progress API as built (phase 6, crate `sr-cinema-social`)

Ids are decimal strings, times are Unix milliseconds, errors are the usual `{code, message}` body, all routes need a signed-in
user session. The OpenAPI document (`packages/api-client/openapi.json`) is the exact contract; this is the reading guide.
The tables keep plain `title_id` / `episode_id` columns **without foreign keys** to the catalog (the catalog lives in
`sr-cinema`); every request is validated through the `CatalogLookup` port (section 8.9). **A movie is addressed by its title
alone; its `episode_id` is `"0"` everywhere** (progress, ratings, comments, history).

Shared shapes:
- Every schema of this section is `Cinema`-prefixed in the OpenAPI document (`CinemaProgress`, `CinemaReview`, `CinemaTitleRef`, ...) so it cannot clash with the Library's `Progress`, `HistoryPage` and friends.
- `TitleRef` `{id, kind: movie|series|anime, title, year?, age_restricted, poster_url?}` (`poster_url` is a signed `/cdn/cinema/...` link, hour-rounded like the catalog's artwork URLs; the storage key is not exposed) and `EpisodeRef`
  `{id, title_id, season, number, title?, runtime_secs?}` come from the catalog at read time (a title that is unpublished or
  gone is left out of lists).
- `Progress` `{title_id, episode_id, position_secs, duration_secs, percent, completed, updated_at_ms}`.
- Pages: `{items, next_before?}`; pass `next_before` back as `before`; `limit` 1 to 100 (default 24).

### 9.1 Watch progress (CIN-PLY-007)

| Route | Meaning |
|---|---|
| `GET /cinema/titles/{title_id}/progress`, `GET /cinema/titles/{title_id}/episodes/{episode_id}/progress` | The caller's progress (`404` when none). |
| `PUT` the same paths | Heartbeat / save. Body `{position_secs, duration_secs, completed?, playing?, base_updated_at_ms?, force?}`. Answers `{progress, applied, recorded}`. |
| `DELETE` the same paths | Forget this item (history per-item delete). `204`, or `404`. |
| `GET /cinema/titles/{title_id}/watch-state` | `{items: Progress[]}`: every item of a title (episode ticks, "mark season watched" state). |
| `POST /cinema/titles/{title_id}/watched` | Body `{watched, episode_id?, season?}`: mark one episode, a season, or (neither) the whole title watched/unwatched. Answers `{changed}`. |

The player saves every 10 s while playing, on pause and on unload. `completed` is `percent >= 90` unless the body says
otherwise, and it is sticky: a rewatch keeps the item watched until the client sends `completed:false` (or `DELETE`).
`playing:false` (pause, stop) also ends the "watching" presence at once. Writes cost one row; the default API bucket (40 per
10 s per route) is far above the 10 s cadence. Opening an age-restricted title needs age confirmation (`900011`) like the Library.

**Conflicts** work as in the Library: with `base_updated_at_ms` (the `updated_at_ms` last seen, `0` for none) and a newer stored
row, nothing is written and the answer is `{applied:false, progress:<server's>}`; repeat with `force:true` to overwrite. Without a
base the write always applies. **Paused history** (section 8.2): the heartbeat is accepted (`applied:true`) but not stored
(`recorded:false`).

### 9.2 History, continue watching

| Route | Meaning |
|---|---|
| `GET /cinema/me/history` | `{items: [{title, episode?, progress}], next_before}`, newest first, every item (episodes separately). |
| `DELETE /cinema/me/history` | Clear all history (progress included). `204`. |
| `GET /cinema/me/history/settings`, `PUT` | `{paused}`. While paused nothing is recorded and no presence is shown. |
| `GET /cinema/me/continue-watching` | `{items: [{reason, title, episode?, progress?}]}`: per title the latest touched item. `reason: "resume"` is an unfinished item with its `progress`; `"up_next"` is a finished episode whose next episode exists (`episode` is the next one, no `progress`). Finished movies are left out. Capped at `limit` (default 24). |

### 9.3 Gateway: `SR_CINEMA_UPDATE` (cross-device sync)

User-scoped, to the caller's own sessions (doc 05 section 6.3). `d.type`: `progress` (the `Progress`), `progress_cleared`
(`title_id`, `episode_id`), `watched` (`title_id`, `changed`), `history_cleared`, `history_settings` (`paused`),
`list_item_added` / `list_item_removed` (`list_id`, `title_id`), `list_changed` (the list), `list_deleted` (`list_id`),
`rating` (`title_id`, `episode_id`, `score`) / `rating_removed`. Clients treat it as a hint and refetch. Resume position
reaches the other device within the 10 s heartbeat plus delivery.

### 9.4 "Watching" presence (CIN-PLY-009)

User setting **`cinema.share_watching`** in the settings blob: `"off"`, `"friends"` (default) or `"everyone"` (friends and people
who share a server, D-120). Absent or unknown means `friends`. A heartbeat with `playing` true writes a short-lived record
(45 s, refreshed by each heartbeat) and, when the item changed or the record had lapsed, dispatches **`SR_ACTIVITY_UPDATE`**
to the audience: `{type:"watching", user_id, activity:{type:3, name:"SIDE ROOM Cinema", details, state, timestamps:{start},
application_id:null}, title_id?, episode_id?, expires_at_ms}`; `{type:"stopped", user_id}` when it ends. `activity` is
the Discord "Watching" shape so it renders like an activity card. Clients drop the activity at `expires_at_ms` if no refresh
came. **Age-restricted titles** are announced to friends only (never to the shared-server audience) and masked
(`details:"An age-restricted title"`, no ids); `GET /cinema/me/friends-watching` shows the real title only to a
viewer who confirmed 18+. `GET /cinema/me/friends-watching` returns `{items: [{user_id, title, episode?, started_at_ms,
expires_at_ms}]}` for the friends who share. `DELETE /cinema/me/watching` stops the caller's own presence. Merging the activity
into the gateway's `PRESENCE_UPDATE.activities` is a gateway follow-up; the dedicated event carries the same object.

### 9.5 Lists (CIN-MY-002)

`visibility`: `private` (default), `friends` (shared with friends), `public` (everyone signed in). List: `{id, owner_id, name,
description, kind: saved|custom, visibility, item_count, created_at_ms, updated_at_ms}`; item `{title, note, added_at_ms}` in order.

| Route | Meaning |
|---|---|
| `GET /cinema/me/list` | "My list": the saved titles `{items, next_before}`, newest first. |
| `PUT /cinema/me/list/{title_id}`, `DELETE` | Save / unsave. `PUT` is idempotent. |
| `GET /cinema/lists` | The caller's lists (the saved one first), `{lists}`. |
| `POST /cinema/lists` | `{name, description?, visibility?}`. 100 lists per account. |
| `GET /cinema/lists/{id}` | `{list, items, next_before}` if the caller owns it or its visibility allows (else `404`). Items in the owner's order (`before` is an offset cursor). |
| `PATCH /cinema/lists/{id}` | Rename / describe / change visibility. The saved list cannot be renamed. |
| `DELETE /cinema/lists/{id}` | Delete (custom lists only). |
| `PUT /cinema/lists/{id}/items/{title_id}` | Add at the end (body `{note?}`); 1000 items per list. `DELETE` removes. |
| `PUT /cinema/lists/{id}/order` | Body `{title_ids: []}`, the complete new order (must be the same set). |
| `GET /cinema/users/{user_id}/lists` | The lists of someone else that the caller may see. |

The Library's reading lists (`/library/lists`, section 3.5 of its spec) have their own tables; the two were not merged.

### 9.6 Ratings, reviews, comments (CIN-SOC-001)

Ratings are integers 1 to 10 (no thumbs). `PUT /cinema/titles/{id}/rating` and `PUT .../episodes/{eid}/rating` with `{score}`;
`DELETE` removes. `GET .../ratings` answers `{mine?, global, friends, known}` each `{average?, count}` (ratings are public
independent of history, D-120; `known` is people sharing a server).

Reviews (one per account and title): `GET /cinema/titles/{id}/reviews?sort=helpful|recent`, `PUT /cinema/titles/{id}/review`
(`{body, spoiler?, rating?}`, creates or replaces; `rating` also sets the rating), `DELETE ...`, `PUT/DELETE /cinema/reviews/{id}/helpful`.
Review `{id, title_id, author_id, rating?, body, spoiler, helpful_count, voted, mine, created_at_ms, updated_at_ms}`.

Comments on a title or an episode, threaded one level: `GET/POST /cinema/titles/{id}/comments`,
`GET/POST /cinema/titles/{id}/episodes/{eid}/comments` (`{body, spoiler?, parent_id?}`; a reply's parent must be top level),
`GET /cinema/comments/{id}/replies`, `PATCH/DELETE /cinema/comments/{id}` (author), `PUT/DELETE /cinema/comments/{id}/like`.
Comment `{id, title_id, episode_id, parent_id?, author_id?, body, spoiler, like_count, reply_count, liked, mine, created_at_ms,
edited_at_ms?, deleted}`. Authors the caller blocked or ignored are left out. Deleting a comment that has replies keeps it as a
tombstone (D-572): body and author cleared (`body` "", `author_id` null), likes dropped, `deleted: true`, shown as "Comment
deleted" with its replies; it takes no edit, like, report or new reply, is listed only while it has a visible reply, and is
removed with its last reply. A comment with no replies is deleted outright.

**Moderation hooks.** `POST /cinema/reviews/{id}/report` and `POST /cinema/comments/{id}/report` (`{reason}`) store a report (once per
reporter and target) and call `ModerationHook::on_report`; `ModerationHook::screen` runs before a review or comment is stored and
may reject it. Staff hiding is `CinemaService::set_hidden`; hidden content is not listed. The staff HTTP surface is section 9.10.

### 9.7 Trending and recommendations (CIN-SOC-002)

`GET /cinema/trending?scope=global|friends|known&kind=movie|series|anime&limit=` answers `{scope, items: [{title, score, viewers}]}`.
Score is distinct viewers in the last 7 days plus twice the completions plus high ratings (7+). Scopes count only people whose
`cinema.share_watching` allows it (friends scope: not `off`; known scope: `everyone`); global is an anonymous aggregate of everyone
who is not `off`, and a title needs at least 2 viewers to appear in it. Age-restricted titles appear in the `friends` scope for confirmed
adults only and are never in `known` or `global`.
`GET /cinema/me/recommendations` answers `{rows: [{because: TitleRef, items: [{title, score, reasons}]}]}` ("Because you watched X"):
candidates are the titles other viewers of X also watched (at least 2 of them) plus catalog titles sharing tags with X
(`CatalogLookup::titles_with_tags`), scored together (co-watchers count 1 each up to 10, tag overlap up to 3), minus what the
caller already started. People with `cinema.share_watching = off` are not counted as co-watchers, and age-restricted titles are never recommended.

### 9.8 Gaps

CIN-SOC-003 contribution credits are built (p15): `GET /cinema/titles/{id}/contributors` and the Contributors tab on the title page (credits are granted by `cinema.title` and `cinema.episodes`; D-074 counts approved movies and episodes).
No featured lists (the Library has them). "Requests fulfilled" still has no row provider registered (`crates/sr-cinema-social/src/hooks.rs:376`), although the requests board accepts `section=cinema` (submissions spec section 7). The presence sweep runs as the
job `cinema.presence_sweep` (every minute, singleton id 160).

### 9.9 `CatalogLookup` (implemented by `sr-cinema`)

```rust
#[async_trait]
pub trait CatalogLookup: Send + Sync {
    async fn title(&self, id: i64) -> CatalogResult<Option<CatalogTitle>>;        // None: unknown, unpublished or merged
    async fn titles(&self, ids: &[i64]) -> CatalogResult<Vec<CatalogTitle>>;      // missing ids are skipped
    async fn episode(&self, title_id: i64, episode_id: i64) -> CatalogResult<Option<CatalogEpisode>>;
    async fn episodes(&self, title_id: i64, season: Option<i32>) -> CatalogResult<Vec<CatalogEpisode>>; // published, in order
    async fn next_episode(&self, title_id: i64, after_episode_id: i64) -> CatalogResult<Option<CatalogEpisode>>;
    async fn titles_with_tags(&self, tags: &[String], exclude: &[i64], limit: u32) -> CatalogResult<Vec<CatalogTitle>>;
}
```
`CatalogTitle {id, kind, title, year, age_restricted, runtime_secs, poster_url, tags}` (tags include genres, lower-case);
`CatalogEpisode {id, title_id, season, number, title, runtime_secs}`. `sr-cinema-social` ships `MemoryCatalog` for tests.

## 10. Playback source contract (phase 7, `sr-api` playback routes)

The player calls two routes with an `asset_id` (the id the catalog's `/play` answer carries). Both live in
`crates/sr-api/src/routes/cinema/playback.rs` and need a signed-in session:

| Route | Meaning |
|---|---|
| `GET /cinema/assets/{asset_id}/playback` | `{master_url, expires_at, refresh_at, duration_secs?, subtitles[], audio_tracks[], sprites_url?, sprite?, markers[]}`; times are Unix **seconds**. |
| `POST /cinema/assets/{asset_id}/refresh` | `{master_url, expires_at, refresh_at}`: a fresh `sr_media::playlist::grant`; nothing stored per viewer. |

Both run the **catalog play check** first. The catalog finds which published title, episode, variant or trailer uses the asset
(`asset_id` columns of `video_titles`, `video_episodes`, `video_title_variants`, `video_trailers`); an unknown or unpublished owner
is `404`; a restricted title needs age confirmation (`403`, code `900011`, D-184). Only then is the `PlaybackSource` asked for
renditions, so a non-owner never learns whether an asset exists. The restricted rule for trailers is the catalog's (withheld until confirmed).

### 10.1 The trait (what the Postgres implementation must provide)

The port lives in `sr_media::playback` (so `sr-db` or `sr-server` can implement it without depending on `sr-api`), with `MemoryPlaybackSource` and `sample_asset` for tests:

```rust
#[async_trait]
pub trait PlaybackSource: Send + Sync {
    /// `None`: no such asset, or it is not playable (state other than published, or no video rendition yet).
    async fn asset(&self, asset_id: i64) -> Result<Option<PlaybackAsset>, PlaybackError>;
}
pub struct PlaybackAsset {
    pub id: i64,
    pub duration_ms: Option<i64>,                      // video_assets.duration_ms
    pub media: sr_media::playlist::MediaSet,           // video + audio + subtitle variants, segments included
    pub subtitle_extras: Vec<SubtitleExtra>,           // per subtitle: vtt_path (key), id, ass_path
    pub sprite: Option<sr_media::plan::SpritePlan>,    // None: no scrub thumbnails
}
```
The HTTP side (routes, the `/cdn/hls` playlist renderer) is in `crates/sr-api/src/routes/cinema/playback.rs`; the route tests use `MemoryPlaybackSource`.

### 10.2 Table shape needed (columns of section 4.5, with the additions marked NEW)

An asset is playable when `video_assets.state = 'published'` and it has at least one `kind = 'video'` rendition with a non-empty
`segment_index`. The implementation maps rows to a `MediaSet` like this (the `path` values are relative to the asset root, forward
slashes, exactly the layout of section 4.3):

| Rendition `kind` | Maps to | Columns used |
|---|---|---|
| `video` | `VideoVariant` | `name` (`1080p`), `width`, `height`, `bandwidth_bps` (peak), `codecs` (`avc1.640028`), `playlist_key` (`v/1080p/index.m3u8`), `segment_index` = JSON array `[{"path":"v/1080p/seg_00000.m4s","duration_secs":6.0}, ...]`; NEW `frame_rate double precision`; NEW `average_bandwidth_bps bigint NULL`; `init_path` = `v/<name>/init.mp4` (the directory of `playlist_key` plus `init.mp4`) |
| `audio` | `AudioVariant` | `name`, `language` (BCP 47 or null), NEW `channels int`, `is_default`, `playlist_key` (`a/00-eng-stereo/index.m3u8`), `segment_index` as above, `init_path` as for video |
| `subtitle` | `SubtitleVariant` | `name`/`label`, `language`, `forced`, `is_default`, `playlist_key` = the virtual wrapper `subs/00-eng.m3u8` (rendered on demand, never stored), NEW `meta jsonb` = `{"vtt_path":"subs/00-eng.vtt","ass_path":"subs/00-eng.ass"|null,"duration_secs":5400.0}` (the `SubtitleExtra` is `{vtt_path, id = rendition id, ass_path}`) |
| `sprite` | `SpritePlan` | NEW `meta jsonb` = the serialized `sr_media::plan::SpritePlan` (it is `Serialize`/`Deserialize`) |
| `poster`, `proxy` | not played | |

`video_assets.duration_ms` supplies `duration_ms`. Rendition `id` (decimal string on the wire) is the subtitle track id.
Everything is read-only for the playback routes; one query per table by `asset_id` is enough (renditions per asset are < 30).

### 10.3 Files and playlists under `/cdn/hls`

The master URL is `/cdn/hls/<asset_id>/master.m3u8?ex=&sig=` (CDN signer, 6 h). The CDN gets a new kind `hls` whose object key prefix is
`video` (the asset root is `video/<asset_id>/`; ingest promotes `transcode/<job>/<attempt>/...` there on `complete`). Segments, init files,
WebVTT, ASS, fonts and sprite sheets are plain objects; every `.m3u8` and the sprite `.vtt` map are **rendered on request** from the
`PlaybackSource` with `sr_media::playlist` (`render_master`, `render_video_playlist`, `render_audio_playlist`, `render_subtitle_playlist`,
`render_sprite_vtt`), so the URLs inside carry fresh signatures. (Delivery of rendered playlists: see the handoff of `feat/p7-cinema-wiring` for what is built.)

### 9.10 Wiring in `sr-server` (phase 7)

- `sr-server::cinema_catalog::RepoCatalog` implements `CatalogLookup` over the catalog repository (published, non-merged titles; published episodes; restricted titles returned, play gated by 900011; an anime without episodes is reported as a movie; `poster_url` signed; tags = genres + tags; next episode = the repository's playable neighbour).
- `sr_cinema_social::row_providers(&social)` registers `continue-watching` (reasons `resume` / `up_next`, progress percent), `recently-explored` (history, one entry per title), `trending` (`?scope=friends|known|global`, default `known`), `because-you-watched` (title "Because you watched X") and `friends-watching` on the catalog service. `requests-fulfilled` has no provider yet.
- `sr_cinema_social::SocialObserver` is registered with `with_observer`: a merge moves progress (newest row wins per user and episode, `completed` stays sticky), ratings (newest wins), list items (the target's place wins), comments, reviews (newest wins; the loser's votes go) and presence from the merged title to the survivor, remapping dropped duplicate episodes; deleting a title removes all its rows, deleting episodes removes theirs.
- The job `cinema.presence_sweep` removes lapsed presence rows and sends the "stopped" event.

Staff moderation (`DELETE_CONTENT`, staff session; every change goes to the access log):

| Route | Meaning |
|---|---|
| `GET /admin/cinema/reports?status=open|actioned|dismissed|all&before=&limit=` | The report queue, newest first: `{items: [{id, reporter_id, target_kind: review|comment, target_id, reason, status, created_at_ms, content?: {title_id, episode_id?, author_id, excerpt, hidden, created_at_ms}}], next_before}`; `content` is absent when the text was deleted. |
| `POST /admin/cinema/reports/{id}/resolve` | `{status: open|actioned|dismissed, reason?}`. Log: `cinema.report.resolve`. |
| `PUT /admin/cinema/reviews/{id}/hidden`, `PUT /admin/cinema/comments/{id}/hidden` | `{hidden, reason?}`. Hiding also marks the open reports about it `actioned`. Log: `cinema.review.hide` / `unhide`, `cinema.comment.hide` / `unhide`. |

## 11. Media pipeline as built (phase 7, `p7-cinema-ingest-db`)

> Merge note: this section was written before it met section 10. In the merged tree the player always uses asset-id URLs under `/cdn/hls/<asset>/...` (section 10.3; rendered by the playback renderer from `PgPlaybackSource`), stored transcode files and Patron downloads are served under the CDN kind `transcode` (`/cdn/transcode/<job>/<attempt>/...`), and the key-based playlist renderer (`HlsDeps`, `sr_media::grant`) is not mounted.

Nothing here has run against real FFmpeg or a real S3: ffprobe and ffmpeg are faked, storage is the in-memory
store, the S3 multipart signer is checked against the AWS documentation vectors and an in-process fake S3.

### 11.1 Tables (migrations 0420..0423)

`video_assets` (state machine `awaiting_upload, uploaded, probing, proxy_ready, in_review, approved, transcoding,
published, rejected, removed, failed, expired`; original key/size/tier, probe JSON, `hls_prefix`, `proxy_key`),
`video_renditions` (video rungs with their `segment_index`), `video_audio_tracks`, `video_subtitle_tracks`
(migration 2890 adds `source` `embedded|uploaded`, `hidden`, `source_ordinal` (the source stream the track came from), `edited`,
and makes `job_id` nullable: an uploaded track belongs to no job; see 11.4a),
`worker_tokens` (SHA-256 only), `transcode_workers`, `transcode_jobs` (kinds `proxy`, `ladder`, `remux`; lease,
attempt, progress, log tail), `transcode_uploads`, `cinema_download_grants`, `cinema_download_cache`,
`cinema_downloads`, `cinema_media_gc`. `title_id`/`episode_id` on an asset and `video_titles.asset_id` stay plain
references; the catalog link is `CinemaService::link_title_asset` / `link_episode_asset`.

### 11.2 Where files live

* Originals: `originals/<asset>/source.<ext>`, served signed at `/cdn/originals/<asset>/source.<ext>` (CDN kind
  `originals`). There is no public access.
* Transcode outputs stay where the worker uploaded them: `transcode/<job>/<attempt>/<path>`, served signed at
  `/cdn/transcode/<job>/<attempt>/<path>` (CDN kind `transcode`; the player reaches the same files by asset id through `/cdn/hls/<asset>/...`, which `PlaylistRenderer::storage_key` maps to the asset's storage prefix). **They are not copied to a final prefix** (the spec said the
  catalog promotes them): a copy of 4.7 GB per hour would double the storage traffic for nothing, so the asset
  records the prefix (`video_assets.hls_prefix`) and a re-transcode switches it; the replaced prefix goes to
  `cinema_media_gc` and is deleted after a grace period.
* Subtitle files staff uploaded (D-685, 11.4a) are under `subtitles/<asset>/<track>.vtt` (and `.ass`), outside every
  prefix a transcode job writes and the collector lists. The player reaches them through the `hls` kind as
  `/cdn/hls/<asset>/u/<track>.vtt`; `PlaylistRenderer::storage_key` maps a `u/...` path of a track the playback answer lists
  to that key (a hidden or deleted track maps to nothing).
* `master.m3u8`, every media playlist, the subtitle wrapper playlists and `sprites/sprites.vtt` are **rendered on
  request** by the `hls` kind (`PlaylistRenderer`, sr-server `PgPlaylistRenderer`) with every URL signed for 6 hours,
  because the playlists ffmpeg wrote name their segments relatively. Segments, init files, WebVTT, ASS, fonts and
  sheet images are stored objects. `?dl=1` on any CDN URL forces `Content-Disposition: attachment`.

### 11.3 Data for the playback endpoints

`MediaRepository::playback(asset)` / `playback_by_prefix(prefix)` return `AssetPlayback {asset_id, base_path
(/cdn/transcode/<job>/<attempt>), duration_secs, profile_version, media: MediaSet, sprite, ass_paths}` (None while no ladder
exists). `sr_media::playback::playback_grant(&pb, signer, now)` turns it into the answer the player expects
(`master_url`, `expires_at`, `refresh_at`, `duration_secs`, `subtitles[]`, `sprites_url`; Unix seconds) and
`manifest_grant` is the refresh. The caller does the permission and age checks first.

### 11.4 HTTP

* Worker API `/api/v1/transcode/worker/*`: section 4.4, merged in `sr-server` outside the rate limiter. A claim of a
  `remux` job also carries `inputs[{path, url, size_bytes}]`.
* Staff (`PUBLISH_MEDIA`): `GET|POST /admin/cinema/assets`, `GET /admin/cinema/assets/{id}`, `POST .../complete`
  (`{upload_id, parts[{part_number, etag}]}`), `POST .../probe` (queue the probe again), `POST .../transcode`
  (ladder for an asset that waited for approval), `PUT .../link` (`{title_id?, episode_id?, set_playable?}`, links the
  catalog once the ladder is published), `PUT .../original-downloads`. Upload: `POST` returns presigned multipart
  URLs (`part_size` 128 MiB); `PUT` each part, keep the `ETag`, complete, poll the asset (`uploaded, probing,
  transcoding, published | failed + error`). Limit `cinema.upload.max_gb` (default 60, `crates/sr-admin/src/settings.rs:769`), containers mkv mp4 m4v mov avi
  webm ts m2ts mts wmv flv mpg mpeg ogv. Begin and complete are written to the staff access log
  (`cinema.asset.upload.begin|complete`).
* Transcoding admin (`MANAGE_TRANSCODE`): tokens (`GET|POST /admin/transcode/tokens`, `DELETE .../{id}`; the secret
  `srw_<64 hex>` is in the create response only), workers (`GET`, `PUT .../{id}/drain`; each worker also carries `speed_now`, the sum of the `speed` of its running jobs whose lease has not run out (none when it runs nothing), and `jobs_done_24h` and `jobs_failed_24h`, read from the job rows in the one query that lists the workers; the page shows the GPU name, else the hardware encoders the worker found, else "no hardware encoder", with "2.4x now" and "14 done, 1 failed in 24 h"; migration 2930 indexes `(worker_id, finished_at)` for finished jobs, since nothing indexed `worker_id` and jobs are never deleted), `GET .../queue`, jobs
  (`GET .../jobs`, `GET .../jobs/{id}` with log tail, `POST .../cancel`, `POST .../retry`), `POST .../retranscode`
  (`{scope: asset|title|all, id?, only_older_than_profile?, reason?}`, capped at 500 assets), `POST .../sweep`.
* Staff subtitles (`PUBLISH_MEDIA`, D-685): `GET /admin/cinema/assets/{asset_id}/subtitles`
  (`{tracks: [{id, label, language, forced, hearing_impaired, is_default, hidden, source, styled}]}`, hidden tracks included),
  `POST .../subtitles?language=&label=&forced=&hearing_impaired=` (the body is the file's bytes, at most 20 MiB, route limit
  `MAX_SUBTITLE_BYTES` plus 64 KiB; the format is read from the content, never from a name), `PATCH .../subtitles/{track_id}`
  (`label` 1 to 80 characters, `language` as the title editor validates one, `forced`, `hearing_impaired`, `is_default`,
  `hidden`), `DELETE .../subtitles/{track_id}` (uploaded tracks only; an embedded one is 400 "hide it instead"). A track of
  another asset under this asset's path is 404; an asset whose `mount_id` is not the instance bucket answers an upload with 409
  ("this video's storage does not take subtitle uploads"). Written to the staff access log as `cinema.subtitle.upload|update|delete`.
* Patron downloads (`/cinema/titles/{id}/downloads[?episode=]` GET picker / POST start, `/cinema/downloads/{id}`,
  `/cinema/downloads/{id}/file`): section 11.6.

### 11.4a Subtitles staff manage (D-685, SEC-AUD-200)

* **An upload is untrusted input.** `sr_media::subtitles::convert_upload` reads the format from the content (a `WEBVTT` header
  line, an ASS `[Script Info]` or `[Events]` section, otherwise a SubRip `-->` line), parses it and writes WebVTT again
  (`srt_to_webvtt`, `ass_to_webvtt`, and `vtt_to_webvtt` for WebVTT, which drops the header, `STYLE`, `REGION` and `NOTE` blocks and
  cue identifiers, keeps well-formed `vertical`, `line`, `position`, `size` and `align` settings, keeps `<b> <i> <u>`, drops every other tag
  with its text kept and escapes `&`, `<`, `>`). The stored file is never the uploaded bytes; an ASS file is kept next to the
  WebVTT for styled rendering, as for extracted tracks. A file with no readable cue, over `MAX_SUBTITLE_BYTES` (20 MiB) or with
  more than `MAX_CUES` cues is 400 with the converter's message.
* **Why a re-transcode cannot touch an uploaded track.** A ladder completion (`apply_ladder`) replaces the renditions, the audio
  tracks and the **embedded** subtitle rows only, in one transaction under the asset row's lock. Uploaded rows are kept with their
  ids; their files are not under the new or the old transcode prefix (`subtitles/<asset>/`, never queued in `cinema_media_gc`),
  and the playback path of an uploaded track is `u/<track>.vtt`, independent of `hls_prefix`. The ordinals (`UNIQUE (asset_id,
  ordinal)`) are renumbered so the uploaded tracks follow the embedded ones.
* **Edits of an embedded track survive by stream.** The plan's `source_ordinal` (`-map 0:s:<n>`) is stored as
  `source_ordinal`. Before the embedded rows are replaced, the rows staff edited (`edited`: label, language, forced, hearing impaired
  or default) or hid are read, and the new row of the same source stream gets those fields back; a track staff did not touch takes the
  plan's values. Rows written before migration 2890 get their stream read back from the plan of the newest finished ladder job
  (the migration); a row no plan names has none and its edits reset once. Setting a default clears the other defaults in one
  transaction, and after a re-transcode a default staff chose wins over the plan's.
* **Hidden tracks** are filtered in `MediaRepository::playback`, so they are in neither the playback answer nor any rendered
  master or subtitle playlist, nor served by `storage_key`.
* **Removal.** Deleting a track deletes its row and objects. An asset that is removed or rejected takes no uploads, and the
  retention sweep that deletes its original also deletes the uploaded subtitle rows and objects.
* **Language codes are stored in the short form (D-719, SEC-AUD-225).** A title's `languages` and `subtitle_languages`, an audio or subtitle
  track's `language_tag` and a trailer's `language` hold the two-letter ISO 639-1 code when the language has one (`en`, `fi`, `de`), whatever
  the file or the editor said: the title editor, a subtitle upload or edit and the catalog filters go through `sr_cinema::rules::language`, and
  a track read from the file (`sr_media::plan`, `language_tag`) goes through the same table (`sr_core::language::short_language`, every ISO
  639-2 code that has a 639-1 code, both the bibliographic and the terminologic form: `ger` and `deu` are `de`). The rest of a tag is kept
  (`por-BR` becomes `pt-BR`); a language without a two-letter code stays (`fil`). The probed code stays in the track's `language` column and in
  file names, storage keys and playlist paths (`a/00-eng-stereo/`, `subs/00-eng.m3u8`); only the tag a client sees is short. Migration 2970
  rewrote the lists and tags that already existed (order kept, a duplicate the rewrite made removed, rows without a three-letter code
  untouched, `updated_at` unchanged); the catalog's filters compare codes as stored, so they now find a title by `en` or `eng` alike. D-746 (migration 3050, wave 71): one function, `sr_core::language::normalise_tag`, is the form for the Cinema and the Library, and a script subtag is stored in title case (`zh-hant` becomes `zh-Hant`, `sr-latn-rs` becomes `sr-Latn-RS`); the migration rewrote the Cinema columns above to it.
* **The title's `subtitle_languages` (D-694, SEC-AUD-214).** A track that members can pick adds its language to the list of the title the video
  plays for when it is missing: after a staff upload, after a hidden track is shown, after a track's language is edited, and when a
  transcode finishes (every not-hidden track it wrote). "The title" (D-710) is every title the video plays for or was uploaded for: the title's own asset, an episode's show, a cut
  (`video_title_variants`), and the title or episode named when the video was uploaded; an asset linked to none adds nothing. The language is
  stored as the title editor accepts it, in its short form (D-719: `eng` becomes `en`, `por-br` becomes `pt-BR`, `fil` stays; one table,
  `sr_core::language`); `und`, an empty tag and a tag the editor would refuse add nothing, and the list stops at its 40 entries. A track never
  removes a language: hiding or deleting a track leaves the list (staff edit it in the title editor), and a language staff took off the list by
  hand comes back with the next change of a visible track that has it (D-709: the list answers "which subtitles can I pick here"). To keep a
  language off the list, hide its track; a hidden track adds nothing. The title editor says so under the "Subtitle languages" field. A failure is logged and never fails the upload, the edit or the completion; the audit entry of an upload or an edit
  carries `language_added` (the language, or null). The list is what the catalog's "subtitles in" filter and facet read; the search index
  holds no languages, so the column is all there is to update. Titles that already have tracks are not backfilled: the next upload, edit or
  re-encode fills the list. The SQL lives in `sr-db` (`media_repo/languages.rs`) behind `MediaRepository::add_subtitle_language`, called by
  `MediaService::add_track_language_to_title` from the subtitle routes and by the repository itself after the ladder completion commits
  (`sr-media` does not depend on `sr-cinema`). A title editor that is open in another tab shows the old list until it is reloaded.

### 11.5 Jobs

`cinema.probe` (per upload, 3 attempts, 2 at a time): a `probe` transcode job comes first. The worker (capability `probe`;
older workers are not given it) runs `ffprobe` on the original and returns the JSON, which the server treats as untrusted
(4 MiB and 256 streams) and stores; `cinema.probe` then plans and enqueues the proxy (priority 9) and, for `auto_ladder`
assets, the ladder (priority 5). With `SR_FFPROBE` set the server spools the original to `SR_MEDIA_SPOOL` (default OS
temp dir, needs room for the largest original) and probes it itself. With no worker the upload stays `uploaded` and is
not failed. An unreadable file or an unplannable video fails the asset with an explanation (`error`); "Probe again"
clears the stored probe and retries. A heartbeat renews only the leases of the jobs it names.
`cinema.transcode.reap` (every 30 s) requeues running jobs whose lease (120 s) expired, 3 attempts, then `failed`
(heartbeats also reap). `cinema.media.sweep` (hourly): `retention::plan_cleanup` (originals and proxies; **moves to the
cold tier are only counted, no second bucket exists**), upload slots older than a day, unreferenced transcode
prefixes, expired download files.

### 11.6 Patron downloads (CIN-DL-001)

Who may download: `DownloadEntitlements`, implemented by `EntitlementDownloads` over the donations entitlements (`downloads_per_day` of the member's own Patron perks; server levels never unlock downloads, D-075; `crates/sr-db/src/media_repo/downloads.rs:337`). The placeholder table `cinema_download_grants` was copied into entitlements by migration 0542 and dropped by 0871.
A request (`POST`) needs the grant, an open title (same age gate as playback), and fewer than `per_day` requests in the
last 24 h (429). A rendition nobody prepared gets one `remux` job (stream copy of the HLS rung plus up to four audio
tracks into `remux/video.mp4`, no re-encode, subtitles not included); the prepared file is shared between members for
7 days. `original` is offered when staff switch `original_downloads` on for the asset. The link is
`/cinema/downloads/{id}/file`, which only its owner can use and which redirects to a signed CDN URL valid 15 minutes
(`dl=1`). Non-Patrons get 403 on all four routes.

### 11.7 Review kinds (CIN-ING-010)

`cinema.title` (a film with `asset_id`, or a series with `seasons[].episodes[]`) and `cinema.episodes`
(`{title_id, season, episodes[]}` for a published series) create unpublished drafts through `CinemaService` with a
sponsored actor, ignore member-supplied artwork keys, accept only assets the submitter uploaded, are not ready until every
item has a published ladder, and publish only the approved episodes (then the title). The member upload and draft-edit routes (`/submissions/{id}/cinema/*`) are section 8.7.

### 6.1 Share dialog (D-226)
"Share to Lounge" on a title opens a dialog with a channel picker (channels where the person holds `SEND_MESSAGES` and `USE_LIBRARY_EMBEDS`; DMs and groups included), an optional comment, and posts the `<cinema:id>` rich card as the person's own message. "Copy link" is the second item.

## 12. Shelves, mounts and conversion (BYOS, waves 27 to 29, 41 and 63)

The Cinema also plays video that lives in a bucket the member or a server owns (a **storage mount**, `storage_mounts`, migration 1400; mount 1 is the instance bucket). Nothing here changes the catalog above for instance media: `video_assets`, `video_titles` and `video_episodes` carry `mount_id` and `source` (`instance` or `mount`, migration 1420).

- **Shelves.** The `storage.index` job reads a mount's folders and builds catalog rows with `source = 'mount'`, written unpublished so no instance query lists them; the shelf queries read them for the members who may reach the mount (own mount, a friend's shared shelf, `storage_mount_shares`; a server's shelf by role grant, `guild_storage_grants`, migration 1410; catalog `storage_objects`, migration 1450). Folder and name rules are in `ingest-naming-conventions.md` section 4. Web: `/cinema/shelves` (`apps/web/src/storage/shelves/`), shown in the Cinema's navigation as Shelves.
- **Playing from a mount.** `ShelfPlayer` streams a web-native file straight from the bucket through a presigned URL with range requests; the URL is held in state only and renewed a minute before it expires (`apps/web/src/storage/shelves/ShelfPlayer.tsx`). Media of a mount is linked as `/cdn/mount/<id>/<key>` (signed), answered with a redirect to a presigned GET of that bucket (`crates/sr-api/src/routes/cdn/mod.rs:29`).
- **Response-type rules (D-629, D-637, D-641 to D-645).** A browser-direct upload to a mount never keeps a content type a browser would run (HTML, SVG, XML, script and most `text/*` become `application/octet-stream`). Every presigned GET handed to a client carries response overrides from one table: a file whose extension is on the inline media list is served as that media type, anything else as `application/octet-stream` with `Content-Disposition: attachment`. `mkv`, `avi`, `ts`, `wma` and similar stay off the list (D-642). The connection test of a mount checks that the provider honours the overrides (row `response_type`); a mount that fails it hands out no presigned GET, and the daily recheck covers every live mount (D-643 to D-645).
- **Making an unplayable file playable.** Files a browser cannot play (MKV, HEVC and the like) are converted in the member's browser before upload (`apps/web/src/convert/`: a decision table, `decide(info, caps)`, picks native, remux with ffmpeg.wasm, WebCodecs re-encode or an in-tab transcode; the Convert step is in the storage upload panel and in Cinema > Submit; BYOS-CNV-001/002). The optional `mount_transcode` job (BYOS-CNV-003, migration 1500) runs `sr-transcoder` on the member's own machine with a mount-scoped worker token (`worker_tokens.scope = 'mount:<id>'`): the server hands the worker a presigned GET of the source and presigned PUTs for each output under `transcoded/<key>/` in the same mount, and never carries the bytes (`crates/sr-media/src/mount_job.rs`). For a file already in a bucket the shelf page still shows a greyed "Convert to play" with the hint that conversion arrives in a later update (`ShelfItemPage.tsx`).
- **Live TV over shelves** is in `cinema-live-tv.md` section 9.
