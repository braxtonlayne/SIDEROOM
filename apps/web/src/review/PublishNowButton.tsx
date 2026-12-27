// "Publish now" (REV-CORE-011, D-1107): someone with the kind's publish permission sends their own
// submission live without a second reviewer, so a lone owner can upload. The server is the boundary; the
// button only shows where its answer can be yes.
import { Button, Notice } from '@sideroom/ui';
import { useMutation, useQuery } from '@tanstack/react-query';
import { getMe } from '../admin/api';
import { hasPerm, parsePerms } from '../admin/permissions';
import { withReauth } from '../admin/reauth';
import { useT } from '../i18n';
import { errorMessages, publishNow } from './api';
import type { Submission, SubmissionDetail } from './types';

export function PublishNowButton({
  submission: s,
  onPublished,
  onFailed,
}: {
  submission: Submission;
  onPublished: (d: SubmissionDetail) => void;
  /** A refusal can leave the submission approved: the page reads it again. */
  onFailed: () => void;
}) {
  const t = useT();
  // An approved one is offered again only to retry its own "publish now" that stopped half way.
  const offered =
    s.state === 'draft' ||
    s.state === 'changes_requested' ||
    (s.state === 'approved' && s.decided_by === s.submitter_id);
  const me = useQuery({
    queryKey: ['publish-now', 'staff-me'],
    queryFn: getMe,
    enabled: offered,
    staleTime: 5 * 60_000,
    retry: false,
    refetchOnWindowFocus: false,
  });
  const publish = useMutation({
    mutationFn: () => withReauth(() => publishNow(s.id)),
    onSuccess: onPublished,
    onError: onFailed,
  });
  const permission = s.kind.startsWith('cinema.')
    ? 'PUBLISH_MEDIA'
    : s.kind.startsWith('library.')
      ? 'PUBLISH_READING'
      : null;
  if (!offered || !permission || !me.data) return null;
  if (!hasPerm(parsePerms(me.data.platform_permissions), permission)) return null;
  return (
    <>
      <Button variant="secondary" loading={publish.isPending} onClick={() => publish.mutate()}>
        {t('review.publishNow.button')}
      </Button>
      {publish.isError && (
        <Notice variant="danger" role="alert">
          {errorMessages(publish.error).join(' ')}
        </Notice>
      )}
    </>
  );
}
