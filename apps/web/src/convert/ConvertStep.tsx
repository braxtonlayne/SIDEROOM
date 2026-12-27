// The shared "Convert" step of the upload dialogs (BYOS-CNV-001): the Cinema submit picker and the bucket browser
// use it (Library takes books and comics, Music arrives in wave 30). It gets the files that do not play in a
// browser as they are, converts them one at a time in this tab (remux through ffmpeg.wasm, or the WebCodecs
// transcoder when the decision table in `decide.ts` picks it), shows progress with a
// cancel, and hands the results to the dialog, which uploads them by its own path.
import { Button, Checkbox, Notice } from '@sideroom/ui';
import { useEffect, useRef, useState } from 'react';
import { useT } from '../i18n';
import { getShelvesSummary, type ConvertPolicy } from '../storage/navModes';
import { ConvertProgressBar } from './ConvertProgress';
import { decideRemux, getConverter } from './index';
import { planWithWebCodecs, transcodeInTab } from './webcodecsBridge';
import {
  ConvertError,
  type ConvertedFile,
  type ConvertedSubtitle,
  type ConvertProgress,
  type Converter,
  type Decision,
  type StreamInfo,
} from './types';
import './convert.css';

export interface ConvertItem {
  original: File;
  /** The playable file (MP4 or WebM). */
  output: ConvertedFile;
  subtitles: ConvertedSubtitle[];
  /** Which route made it (`remux`, `webcodecs`). */
  route: Decision['route'];
}

type Row =
  | { state: 'waiting' }
  | { state: 'working'; progress: ConvertProgress }
  | { state: 'done'; item: ConvertItem; skippedSubs: StreamInfo[]; droppedAudio: StreamInfo[] }
  | { state: 'native' }
  | { state: 'failed'; message: string };

const REASON_KEY: Record<string, string> = {
  'no-video': 'convert.reason.noVideo',
  'video-codec': 'convert.reason.videoCodec',
};

export function ConvertStep({
  files,
  required: requiredProp,
  subtitles = true,
  maxMiB: maxMiBProp,
  converter,
  onDone,
  onAsIs,
  onCancel,
}: {
  /** Files that need conversion (`needsConversion(name)`). */
  files: File[];
  /** The server wants converted files (`byos.require_client_remux`): no "upload as they are". When unset, the
   *  shelves summary's `convert.require_client_remux` decides (P29-CNV-1); a failed fetch means not required. */
  required?: boolean;
  /** Offer subtitle extraction (a dialog with nowhere to put sidecar files passes false). */
  subtitles?: boolean;
  /** `byos.client_convert_max_mib`; when unset, the shelves summary's `convert.max_mib`, else 2048. */
  maxMiB?: number;
  converter?: Converter;
  /** The files that worked (the dialog uploads `items`; `native` needed nothing). A file in neither list failed and
   *  must not be uploaded (D-1080). */
  onDone: (items: ConvertItem[], native: File[]) => void;
  /** The person chose to upload the files unchanged. */
  onAsIs: () => void;
  onCancel: () => void;
}) {
  const t = useT();
  const [rows, setRows] = useState<Row[]>(() => files.map(() => ({ state: 'waiting' })));
  const [subs, setSubs] = useState(subtitles);
  const [running, setRunning] = useState(false);
  const [finished, setFinished] = useState<{ items: ConvertItem[]; native: File[] } | null>(null);
  const abort = useRef<AbortController | null>(null);
  // What has worked so far, by position in `files` (`null`: needed nothing). A retry keeps these.
  const results = useRef(new Map<number, ConvertItem | null>());
  // The operator's converter policy, from the shelves summary, when the dialog did not pass one (P29-CNV-1).
  const [policy, setPolicy] = useState<ConvertPolicy | null>(null);
  const needPolicy = requiredProp === undefined || maxMiBProp === undefined;
  useEffect(() => {
    if (!needPolicy) return;
    let live = true;
    getShelvesSummary()
      .then((s) => {
        if (live && s.convert) setPolicy(s.convert);
      })
      .catch(() => undefined);
    return () => {
      live = false;
    };
  }, [needPolicy]);
  const required = requiredProp ?? policy?.require_client_remux ?? false;
  const maxMiB = maxMiBProp ?? (policy && policy.max_mib > 0 ? policy.max_mib : undefined);

  const setRow = (i: number, r: Row) => setRows((cur) => cur.map((x, j) => (j === i ? r : x)));

  const failure = (e: unknown): string => {
    if (e instanceof ConvertError) {
      switch (e.code) {
        case 'TOO_LARGE':
          return t('convert.error.tooLarge', { limit: e.limitMiB ?? 0 });
        case 'UNSUPPORTED': {
          if (!e.message.startsWith('Remux cannot')) return t('convert.error.unsupported');
          const reason = /\((.*)\)/.exec(e.message)?.[1] ?? '';
          if (reason === 'audio-codec') return t('p1162m.convert.noAudio');
          return t('convert.error.needsTranscode', {
            reason: t(REASON_KEY[reason] ?? 'convert.reason.videoCodec'),
          });
        }
        case 'CANCELLED':
          return t('convert.error.cancelled');
        case 'NO_OUTPUT':
          return t('convert.error.noOutput');
        case 'NO_ENGINE':
          return t('convert.error.noEngine');
        default:
          return t('convert.error.engine', { detail: e.message });
      }
    }
    return t('convert.error.engine', { detail: e instanceof Error ? e.message : String(e) });
  };

  const run = async (retry = false) => {
    const conv = converter ?? getConverter();
    const ctl = new AbortController();
    abort.current = ctl;
    setRunning(true);
    setFinished(null);
    if (!retry) results.current.clear();
    for (let i = 0; i < files.length && !ctl.signal.aborted; i++) {
      if (results.current.has(i)) continue;
      const file = files[i]!;
      const opts = {
        signal: ctl.signal,
        ...(maxMiB ? { maxMiB } : {}),
        onProgress: (progress: ConvertProgress) => setRow(i, { state: 'working', progress }),
      };
      setRow(i, {
        state: 'working',
        progress: { phase: 'loading', fraction: null, mediaSec: 0, elapsedSec: 0, etaSec: null },
      });
      try {
        const probe = await conv.probe(file, opts);
        // The WebCodecs decision table first (it knows what this browser plays), the remux rule for the
        // `-c copy` plan itself and for the reason shown when nothing in the tab can do it.
        const wcPlan = await planWithWebCodecs(probe, file);
        const remuxRule = decideRemux(probe);
        const decision: Decision = !wcPlan
          ? remuxRule
          : wcPlan.path === 'native' || wcPlan.path === 'webcodecs'
            ? { route: wcPlan.path, reason: wcPlan.path }
            : wcPlan.path === 'remux'
              ? remuxRule
              : {
                  route: 'worker',
                  reason: wcPlan.audioBlocked
                    ? 'audio-codec'
                    : remuxRule.route === 'worker'
                      ? remuxRule.reason
                      : 'video-codec',
                  estimateMin: wcPlan.estimateMinutes,
                };
        if (decision.route === 'native') {
          results.current.set(i, null);
          setRow(i, { state: 'native' });
          continue;
        }
        let output: ConvertedFile;
        let skippedSubs: StreamInfo[] = [];
        let extracted: ConvertedSubtitle[] = [];
        let droppedAudio: StreamInfo[] = [];
        if (decision.route === 'remux') {
          const r = await conv.remux(file, { ...opts, probe });
          output = r.output;
          const left = new Set(
            r.plan.dropped.filter((d) => d.reason === 'incompatible-audio').map((d) => d.index),
          );
          droppedAudio = probe.streams.filter((s) => left.has(s.index));
        } else if (decision.route === 'webcodecs' && wcPlan?.path === 'webcodecs') {
          output = await transcodeInTab(conv, file, probe, wcPlan, opts);
          // The transcoder writes one audio track.
          droppedAudio = probe.streams.filter(
            (s) => s.kind === 'audio' && s.index !== wcPlan.audioStream,
          );
        } else {
          // `ffmpeg-transcode` and `worker`: not something a remux can do; say so with the reason.
          throw new ConvertError(
            'UNSUPPORTED',
            `Remux cannot make this playable (${decision.reason}).`,
          );
        }
        if (subs && probe.streams.some((s) => s.kind === 'subtitle')) {
          const e = await conv.extractSubtitles(file, { ...opts, probe });
          extracted = e.subtitles;
          skippedSubs = e.skipped;
        }
        const item: ConvertItem = {
          original: file,
          output,
          subtitles: extracted,
          route: decision.route,
        };
        results.current.set(i, item);
        setRow(i, { state: 'done', item, skippedSubs, droppedAudio });
      } catch (e) {
        setRow(i, { state: 'failed', message: failure(e) });
        if (e instanceof ConvertError && e.code === 'CANCELLED') break;
      }
    }
    abort.current = null;
    setRunning(false);
    const items: ConvertItem[] = [];
    const native: File[] = [];
    files.forEach((file, i) => {
      const item = results.current.get(i);
      if (item) items.push(item);
      else if (item === null) native.push(file);
    });
    // One success is enough to go on (D-1080). A stopped retry keeps what had already worked.
    if ((!ctl.signal.aborted || retry) && results.current.size > 0) setFinished({ items, native });
  };

  const stop = () => abort.current?.abort();
  const ready = finished ? finished.items.length + finished.native.length : 0;
  const failedCount = finished ? files.length - ready : 0;
  const stateText = (r: Row) =>
    t(
      r.state === 'waiting'
        ? 'convert.step.state.waiting'
        : r.state === 'working'
          ? 'convert.step.state.working'
          : r.state === 'done'
            ? 'convert.step.state.done'
            : r.state === 'native'
              ? 'convert.step.state.skipped'
              : 'convert.step.state.failed',
    );

  return (
    <section className="cnv-step" aria-label={t('convert.step.title')}>
      <h3 className="cnv-title">{t('convert.step.title')}</h3>
      <p className="us-muted">{t('convert.step.intro', { count: files.length })}</p>
      {required && <Notice variant="info">{t('convert.step.required')}</Notice>}
      <ul className="cnv-list" aria-label={t('convert.step.list')}>
        {files.map((f, i) => {
          const r = rows[i]!;
          return (
            <li key={`${f.name}-${i}`}>
              <strong>{f.name}</strong>
              {r.state === 'working' ? (
                <ConvertProgressBar name={f.name} progress={r.progress} />
              ) : (
                <span>{stateText(r)}</span>
              )}
              {r.state === 'failed' && <span role="alert">{r.message}</span>}
              {r.state === 'done' && r.item.subtitles.length > 0 && (
                <span className="us-muted">
                  {t('convert.step.subtitles', { count: r.item.subtitles.length })}
                </span>
              )}
              {r.state === 'done' && r.skippedSubs.length > 0 && (
                <span className="us-muted">
                  {t('convert.step.bitmapSubtitles', { count: r.skippedSubs.length })}
                </span>
              )}
              {r.state === 'done' &&
                r.droppedAudio.map((a) => (
                  <span key={a.index} className="us-muted">
                    {t('p1162m.convert.audioDropped', {
                      language: a.language ?? t('p1162m.convert.unknownLanguage'),
                      codec: a.codec,
                    })}
                  </span>
                ))}
            </li>
          );
        })}
      </ul>
      {finished ? (
        <>
          <p role="status">
            {failedCount > 0
              ? t('p1162m.convert.partial', { done: ready, failed: failedCount })
              : t('convert.step.done', { count: finished.items.length })}
          </p>
          <div className="us-actions">
            <Button onClick={() => onDone(finished.items, finished.native)}>
              {failedCount > 0
                ? t('p1162m.convert.continue', { count: ready })
                : t('convert.step.continue')}
            </Button>
            {failedCount > 0 && (
              <>
                <Button variant="secondary" onClick={() => void run(true)}>
                  {t('p1162m.convert.retry')}
                </Button>
                {!required && (
                  <Button variant="ghost" onClick={onAsIs}>
                    {t('convert.step.asIs')}
                  </Button>
                )}
                <Button variant="ghost" onClick={onCancel}>
                  {t('convert.step.cancel')}
                </Button>
              </>
            )}
          </div>
        </>
      ) : (
        <>
          {subtitles && (
            <Checkbox
              checked={subs}
              disabled={running}
              onChange={(e) => setSubs(e.target.checked)}
              label={t('convert.step.extractSubtitles')}
            />
          )}
          <div className="us-actions">
            {running ? (
              <Button variant="secondary" onClick={stop}>
                {t('convert.step.stop')}
              </Button>
            ) : (
              <Button onClick={() => void run()}>{t('convert.step.start')}</Button>
            )}
            {!required && (
              <Button variant="ghost" disabled={running} onClick={onAsIs}>
                {t('convert.step.asIs')}
              </Button>
            )}
            <Button variant="ghost" disabled={running} onClick={onCancel}>
              {t('convert.step.cancel')}
            </Button>
          </div>
        </>
      )}
    </section>
  );
}
