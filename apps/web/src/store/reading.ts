/**
 * The message on top of the view in each channel whose reader is in the history, not at the newest
 * message. The message list writes it; the window model reads it, so a new message never deletes what
 * is being read and a reload fetches the same place again. It is not store state: it changes while
 * scrolling and nothing renders from it.
 */
export const readingAt = new Map<string, string>();

/**
 * The linked message whose page is being fetched in each channel. A reconnect can replace that
 * fetch, and the next one still has to go to the message.
 */
export const jumpingTo = new Map<string, string>();
