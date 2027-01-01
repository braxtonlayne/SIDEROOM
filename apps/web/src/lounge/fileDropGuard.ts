/**
 * A file dropped where nothing takes it would make the browser open the file and leave the app (WEBMSG-16).
 * Drop zones handle their own events first (they call `preventDefault`), and a file input keeps the browser's
 * own drop. Everything else is refused.
 */
export function guardFileDrops(target: Window = window): () => void {
  const refuse = (e: Event) => {
    const data = (e as DragEvent).dataTransfer;
    if (e.defaultPrevented || !data || !Array.from(data.types ?? []).includes('Files')) return;
    if (e.target instanceof HTMLInputElement && e.target.type === 'file') return;
    e.preventDefault();
    if (e.type === 'dragover') data.dropEffect = 'none';
  };
  target.addEventListener('dragover', refuse);
  target.addEventListener('drop', refuse);
  return () => {
    target.removeEventListener('dragover', refuse);
    target.removeEventListener('drop', refuse);
  };
}
