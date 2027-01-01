import type { ThreadInfo } from './threadStore';

export interface ThreadCaps {
  /** Rename, archive duration and close. */
  edit: boolean;
  reopen: boolean;
  /** Change a forum post's tags. */
  tags: boolean;
  /** Pin or unpin a forum post. */
  pin: boolean;
  remove: boolean;
}

/** What the viewer may do to a thread: the server's rules (`sr_chat::threads::rules`), used to offer controls. */
export function threadCaps(i: {
  thread: Pick<ThreadInfo, 'ownerId' | 'archived' | 'locked'>;
  viewerId: string;
  manageThreads: boolean;
  /** SEND_MESSAGES_IN_THREADS, and not timed out. */
  sendInThreads: boolean;
  /** The parent is a forum or media channel. */
  forumPost: boolean;
}): ThreadCaps {
  const { archived, locked, ownerId } = i.thread;
  const owner = ownerId === i.viewerId;
  const edit = !archived && (i.manageThreads || (owner && i.sendInThreads));
  return {
    edit,
    reopen: archived && (i.manageThreads || (!locked && i.sendInThreads)),
    tags: edit && i.forumPost,
    pin: !archived && i.forumPost && i.manageThreads,
    remove: i.manageThreads || (owner && i.forumPost),
  };
}
