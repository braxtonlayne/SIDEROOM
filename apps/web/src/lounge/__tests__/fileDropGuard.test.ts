import { guardFileDrops } from '../fileDropGuard';

const drag = (type: string, types: string[], on: Element = document.body) => {
  const e = new Event(type, { bubbles: true, cancelable: true });
  const dataTransfer = { types, dropEffect: 'copy' };
  Object.defineProperty(e, 'dataTransfer', { value: dataTransfer });
  on.dispatchEvent(e);
  return { prevented: e.defaultPrevented, dropEffect: dataTransfer.dropEffect };
};

describe('file drop guard (WEBMSG-16)', () => {
  it('refuses a file dropped outside a drop zone, and nothing else', () => {
    const stop = guardFileDrops();
    expect(drag('dragover', ['Files'])).toEqual({ prevented: true, dropEffect: 'none' });
    expect(drag('drop', ['Files']).prevented).toBe(true);
    expect(drag('drop', ['text/plain']).prevented).toBe(false);
    const input = document.body.appendChild(document.createElement('input'));
    input.type = 'file';
    expect(drag('drop', ['Files'], input).prevented).toBe(false);
    input.remove();
    stop();
    expect(drag('drop', ['Files']).prevented).toBe(false);
  });

  it('leaves a drop zone that handles the files alone', () => {
    const stop = guardFileDrops();
    const zone = document.body.appendChild(document.createElement('div'));
    zone.addEventListener('dragover', (e) => e.preventDefault());
    expect(drag('dragover', ['Files'], zone)).toEqual({ prevented: true, dropEffect: 'copy' });
    zone.remove();
    stop();
  });
});
