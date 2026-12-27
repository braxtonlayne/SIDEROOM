// The pieces of the subtree-case screen (MOD-GRD-001): a node row with its buttons, the request list with the
// second approver's and the Operator's buttons, the cross-case waiting list and the appeals of restrictions.
import { Badge, Button, ConfirmDialog, Notice } from '@sideroom/ui';
import { useState, type ReactNode } from 'react';
import { formatNumber, useT, type MessageKey } from '../../i18n';
import * as g from '../../moderation/graduated';
import { getAccount } from '../api';
import { ApiProblem, ReasonDialog, fmtMs, useAdminViewer, useResource } from '../ui';

export const STATUS_KEYS: Record<g.NodeStatus, MessageKey> = {
  auto_frozen: 'admin.moderation.grd.status.autoFrozen',
  review: 'admin.moderation.grd.status.review',
  frozen: 'admin.moderation.grd.status.frozen',
  banned: 'admin.moderation.grd.status.banned',
  sterilized: 'admin.moderation.grd.status.sterilized',
  cleared: 'admin.moderation.grd.status.cleared',
  removed: 'admin.moderation.grd.status.removed',
  not_active: 'admin.moderation.grd.status.notActive',
};

export const ROLE_KEYS: Record<g.SubtreeNode['role'], MessageKey> = {
  root: 'admin.moderation.grd.role.root',
  descendant: 'admin.moderation.grd.role.descendant',
  inviter: 'admin.moderation.grd.role.inviter',
  inviter2: 'admin.moderation.grd.role.inviter2',
};

export type NodeAct =
  'clear' | 'freeze' | 'ban' | 'sterilize' | 'warn' | 'timeout' | 'inviteFreeze' | 'revoke';

export function NodeRow({
  node: n,
  closed,
  onAct,
}: {
  node: g.SubtreeNode;
  closed: boolean;
  onAct: (kind: NodeAct) => void;
}) {
  const t = useT();
  const live =
    !closed && n.role !== 'root' && !['banned', 'removed', 'not_active'].includes(n.status);
  const variant =
    n.status === 'auto_frozen' || n.status === 'frozen'
      ? 'warning'
      : n.status === 'banned'
        ? 'danger'
        : n.status === 'review'
          ? 'accent'
          : 'neutral';
  return (
    <tr>
      <td>
        @{n.username}
        {n.parent_account_id && (
          <div className="ss-meta">
            {t('admin.moderation.grd.invitedBy', { id: n.parent_account_id })}
          </div>
        )}
      </td>
      <td>
        {t(ROLE_KEYS[n.role])}
        {n.depth !== 0 && <span className="ss-meta"> ({n.depth})</span>}
      </td>
      <td>{fmtMs(n.registered_at_ms)}</td>
      <td>
        {t('admin.moderation.grd.activity', {
          messages: formatNumber(n.messages),
          voice: formatNumber(n.voice_seconds),
        })}
        {n.unactivated && <> · {t('admin.moderation.grd.unactivated')}</>}
      </td>
      <td>
        <Badge variant={variant}>{t(STATUS_KEYS[n.status])}</Badge>
        {n.note && <div className="ss-meta">{n.note}</div>}
      </td>
      <td>
        {live && (
          <div className="adm-actions">
            {(n.status === 'auto_frozen' || n.status === 'frozen' || n.status === 'review') && (
              <Button size="sm" variant="secondary" onClick={() => onAct('clear')}>
                {t('admin.moderation.grd.clear')}
              </Button>
            )}
            {(n.status === 'review' || n.status === 'cleared') && (
              <Button size="sm" variant="secondary" onClick={() => onAct('freeze')}>
                {t('admin.moderation.grd.freeze')}
              </Button>
            )}
            <Button size="sm" variant="danger" onClick={() => onAct('ban')}>
              {t('admin.moderation.grd.ban')}
            </Button>
            {n.status !== 'sterilized' && (
              <Button size="sm" variant="secondary" onClick={() => onAct('sterilize')}>
                {t('admin.moderation.grd.sterilize')}
              </Button>
            )}
            <Button size="sm" variant="ghost" onClick={() => onAct('warn')}>
              {t('admin.moderation.grd.warn')}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => onAct('timeout')}>
              {t('admin.moderation.grd.timeout')}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => onAct('inviteFreeze')}>
              {t('admin.moderation.grd.inviteFreeze')}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => onAct('revoke')}>
              {t('admin.moderation.grd.revokeCodes')}
            </Button>
          </div>
        )}
      </td>
    </tr>
  );
}

const REQUEST_STATE_KEYS: Record<g.ModRequest['state'], MessageKey> = {
  pending: 'admin.moderation.grd.req.pending',
  approved: 'admin.moderation.grd.req.approved',
  executing: 'admin.moderation.grd.req.executing',
  executed: 'admin.moderation.grd.req.executed',
  rejected: 'admin.moderation.grd.req.rejected',
  cancelled: 'admin.moderation.grd.req.cancelled',
};

/** An account's username: from the case it is listed in, else from the accounts lookup. */
async function lookupName(accountId: string, caseId: string | null): Promise<string> {
  if (caseId) {
    try {
      const node = (await g.getCase(caseId)).nodes.find((n) => n.account_id === accountId);
      if (node) return node.username;
    } catch {
      // Fall through to the accounts lookup.
    }
  }
  return (await getAccount(accountId)).account.username;
}

/** Who a request is about: the account to stop inviting, or the case a branch action runs from. */
interface RequestTarget {
  name: string;
  /** Accounts the case lists (branch actions only). */
  listed: number;
}

async function lookupTarget(r: g.ModRequest): Promise<RequestTarget> {
  if (r.kind === 'sterilize' && r.target_account_id) {
    return { name: await lookupName(r.target_account_id, r.case_id), listed: 0 };
  }
  const d = await g.getCase(r.case_id);
  return { name: d.case.root_username, listed: d.nodes.length };
}

/** One request with who it is about; `actions` gets that too, and `undefined` until it is known. */
function RequestItem({
  request: r,
  badge,
  actions,
}: {
  request: g.ModRequest;
  badge?: ReactNode;
  actions: (target: RequestTarget | undefined, who: string) => ReactNode;
}) {
  const t = useT();
  const res = useResource(`grd-target:${r.id}`, () => lookupTarget(r));
  const who = res.data
    ? `@${res.data.name}`
    : t('p116n.requests.account', { id: r.target_account_id ?? r.case_id });
  return (
    <li className="ss-row">
      <div className="ss-grow">
        <div className="ss-name">
          {badge}
          {r.kind === 'sterilize'
            ? t('admin.moderation.grd.reqSterilize')
            : t('admin.moderation.grd.reqBranch', { action: r.action ?? '' })}
          {' · '}
          <strong>{who}</strong>
        </div>
        <div className="ss-meta">{r.reason}</div>
      </div>
      {actions(res.data, who)}
    </li>
  );
}

/** What the confirm dialog is about to do. */
interface Pending {
  request: g.ModRequest;
  step: 'approve' | 'execute';
  target: RequestTarget | undefined;
  who: string;
}

/** Requests of one case: approve (a second staff member, behind the step-up), reject, and the Operator's execute. */
export function RequestList({
  requests,
  onChanged,
}: {
  requests: g.ModRequest[];
  onChanged: () => void;
}) {
  const t = useT();
  const viewer = useAdminViewer();
  const [error, setError] = useState<string | null>(null);
  const [reject, setReject] = useState<g.ModRequest | null>(null);
  const [pending, setPending] = useState<Pending | null>(null);
  const [outcome, setOutcome] = useState<g.BranchOutcome | null>(null);
  const guard = async (fn: () => Promise<unknown>) => {
    setError(null);
    try {
      await fn();
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : t('admin.moderation.case.failed'));
    }
  };
  const describe = (p: Pending) => {
    const values = { who: p.who, action: p.request.action ?? '', n: p.target?.listed ?? 0 };
    if (p.step === 'execute') return t('p116n.requests.executeBody', values);
    return p.request.kind === 'sterilize'
      ? t('p116n.requests.approveSterilize', values)
      : t('p116n.requests.approveBranch', values);
  };
  const confirm = () => {
    if (!pending) return;
    const { request, step } = pending;
    setPending(null);
    void guard(async () => {
      if (step === 'approve') await g.approveRequest(request.id);
      else setOutcome(await g.branchAction(request.id));
    });
  };
  return (
    <>
      <h4>{t('admin.moderation.grd.requestsTitle')}</h4>
      <ApiProblem error={error} />
      {outcome && (
        <Notice variant="success" role="status">
          {t('admin.moderation.grd.branchDone', {
            n: outcome.nodes_actioned,
            body: outcome.notice.body,
          })}
        </Notice>
      )}
      <ul className="ss-list" aria-label={t('admin.moderation.grd.requestsTitle')}>
        {requests.map((r) => (
          <RequestItem
            key={r.id}
            request={r}
            badge={
              <>
                <Badge
                  variant={r.state === 'pending' || r.state === 'approved' ? 'warning' : 'neutral'}
                >
                  {t(REQUEST_STATE_KEYS[r.state])}
                </Badge>{' '}
              </>
            }
            actions={(target, who) => (
              <>
                {r.state === 'pending' && r.proposed_by !== viewer.userId && (
                  <Button
                    size="sm"
                    onClick={() => setPending({ request: r, step: 'approve', target, who })}
                  >
                    {t('admin.moderation.grd.approve')}
                  </Button>
                )}
                {(r.state === 'pending' || r.state === 'approved') && (
                  <Button size="sm" variant="ghost" onClick={() => setReject(r)}>
                    {r.proposed_by === viewer.userId
                      ? t('admin.moderation.grd.withdraw')
                      : t('admin.moderation.grd.reject')}
                  </Button>
                )}
                {r.kind === 'branch_action' && r.state === 'approved' && viewer.isOwner && (
                  <Button
                    size="sm"
                    variant="danger"
                    // The confirmation names the case's account: nothing to run until it is known.
                    disabled={!target}
                    onClick={() => setPending({ request: r, step: 'execute', target, who })}
                  >
                    {t('admin.moderation.grd.execute')}
                  </Button>
                )}
              </>
            )}
          />
        ))}
      </ul>
      <ConfirmDialog
        open={pending !== null}
        title={
          pending?.step === 'execute'
            ? t('p116n.requests.executeTitle')
            : t('p116n.requests.approveTitle')
        }
        description={pending ? describe(pending) : undefined}
        confirmLabel={
          pending?.step === 'execute'
            ? t('admin.moderation.grd.execute')
            : t('admin.moderation.grd.approve')
        }
        danger
        requireText={pending?.step === 'execute' ? pending.target?.name : undefined}
        onConfirm={confirm}
        onCancel={() => setPending(null)}
      />
      <ReasonDialog
        open={reject !== null}
        title={t('admin.moderation.grd.reject')}
        confirmLabel={t('admin.moderation.grd.confirm')}
        onConfirm={async (reason) => {
          if (reject) await g.rejectRequest(reject.id, reason);
          setReject(null);
          onChanged();
        }}
        onCancel={() => setReject(null)}
      />
    </>
  );
}

/** Every request waiting for a second staff member or the Operator, across cases. */
export function RequestsPanel({ onOpenCase }: { onOpenCase: (id: string) => void }) {
  const t = useT();
  const res = useResource('grd-requests', () => g.listRequests());
  const waiting = (res.data ?? []).filter((r) => r.state === 'pending' || r.state === 'approved');
  if (waiting.length === 0) return <ApiProblem error={res.error} />;
  return (
    <>
      <h4>{t('admin.moderation.grd.waitingTitle')}</h4>
      <ul className="ss-list" aria-label={t('admin.moderation.grd.waitingTitle')}>
        {waiting.map((r) => (
          <RequestItem
            key={r.id}
            request={r}
            actions={() => (
              <Button size="sm" variant="secondary" onClick={() => onOpenCase(r.case_id)}>
                {t('admin.moderation.grd.openCase')}
              </Button>
            )}
          />
        ))}
      </ul>
    </>
  );
}

/** One appeal: who was restricted, why, until when, and what they say. */
function AppealItem({
  restriction: r,
  onDecide,
  onOpenCase,
}: {
  restriction: g.RestrictionView;
  onDecide: (decision: 'upheld' | 'overturned', who: string) => void;
  onOpenCase?: ((id: string) => void) | undefined;
}) {
  const t = useT();
  const res = useResource(`grd-appellant:${r.id}`, () => lookupName(r.account_id, r.case_id));
  const who = res.data ? `@${res.data}` : t('p116n.requests.account', { id: r.account_id });
  const caseId = r.case_id;
  return (
    <li className="ss-row">
      <div className="ss-grow">
        <div className="ss-name">
          {r.kind.replace(/_/g, ' ')} · <strong>{who}</strong>
        </div>
        <div className="ss-meta">{t('p116n.appeals.reason', { reason: r.reason })}</div>
        {r.ends_at_ms > 0 && (
          <div className="ss-meta">{t('p116n.appeals.ends', { date: fmtMs(r.ends_at_ms) })}</div>
        )}
        <div className="ss-meta">
          {t('p116n.appeals.says', { message: r.appeal_message ?? '' })}
        </div>
      </div>
      {caseId && onOpenCase && (
        <Button size="sm" variant="secondary" onClick={() => onOpenCase(caseId)}>
          {t('admin.moderation.grd.openCase')}
        </Button>
      )}
      <Button size="sm" onClick={() => onDecide('overturned', who)}>
        {t('admin.moderation.grd.overturn')}
      </Button>
      <Button size="sm" variant="ghost" onClick={() => onDecide('upheld', who)}>
        {t('admin.moderation.grd.uphold')}
      </Button>
    </li>
  );
}

/** Appeals of restrictions (a freeze, a sterilization, a timeout, a warning): decided by someone other than the imposer. */
export function RestrictionAppeals({ onOpenCase }: { onOpenCase?: (id: string) => void }) {
  const t = useT();
  const res = useResource('grd-appeals', () => g.restrictionAppeals());
  const [target, setTarget] = useState<{
    r: g.RestrictionView;
    decision: 'upheld' | 'overturned';
    who: string;
  } | null>(null);
  const items = res.data ?? [];
  if (items.length === 0) return <ApiProblem error={res.error} />;
  return (
    <>
      <h4>{t('admin.moderation.grd.appealsTitle')}</h4>
      <ul className="ss-list" aria-label={t('admin.moderation.grd.appealsTitle')}>
        {items.map((r) => (
          <AppealItem
            key={r.id}
            restriction={r}
            onDecide={(decision, who) => setTarget({ r, decision, who })}
            onOpenCase={onOpenCase}
          />
        ))}
      </ul>
      <ReasonDialog
        open={target !== null}
        title={t(
          target?.decision === 'overturned'
            ? 'admin.moderation.grd.overturn'
            : 'admin.moderation.grd.uphold',
        )}
        description={
          target
            ? t('p116n.appeals.deciding', { who: target.who, decision: target.decision })
            : undefined
        }
        confirmLabel={t('admin.moderation.grd.confirm')}
        onConfirm={async (reason) => {
          if (target) await g.decideRestrictionAppeal(target.r.id, target.decision, reason);
          setTarget(null);
          await res.reload();
        }}
        onCancel={() => setTarget(null)}
      />
    </>
  );
}
