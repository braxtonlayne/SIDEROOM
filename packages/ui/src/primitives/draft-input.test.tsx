import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useState } from 'react';
import { DraftInput } from './DraftInput/DraftInput';

const list = (t: string) =>
  t
    .split(',')
    .map((x) => x.trim())
    .filter(Boolean);
const clamp = (n: number) => Math.min(25, Math.max(2, n));
const inRange = (t: string) => {
  const n = Number(t);
  return t !== '' && n >= 2 && n <= 25 ? n : undefined;
};

function Boxes({ onList, onFps }: { onList: (v: string[]) => void; onFps: (v: number) => void }) {
  const [hosts, setHosts] = useState<string[]>([]);
  const [fps, setFps] = useState(10);
  return (
    <>
      <DraftInput
        value={hosts}
        format={(v) => v.join(', ')}
        parse={list}
        onCommit={(v) => {
          setHosts(v);
          onList(v);
        }}
      >
        {(box) => <input aria-label="Hosts" {...box} />}
      </DraftInput>
      <DraftInput
        value={fps}
        format={String}
        parse={inRange}
        finish={(t) => (t === '' ? undefined : clamp(Number(t)))}
        onCommit={(v) => {
          setFps(v);
          onFps(v);
        }}
      >
        {(box) => <input aria-label="Frames" {...box} />}
      </DraftInput>
    </>
  );
}

/** A store that trims what it is given, as the server does with a room title. */
function Trimmed({ onCommit }: { onCommit: (v: string) => void }) {
  const [title, setTitle] = useState('');
  return (
    <DraftInput
      value={title}
      format={(v) => v}
      parse={(t) => t}
      onCommit={(v) => {
        setTitle(v.trim());
        onCommit(v);
      }}
    >
      {(box) => <input aria-label="Title" {...box} />}
    </DraftInput>
  );
}

describe('DraftInput', () => {
  it('keeps separators while a list is typed and commits as it goes', async () => {
    const onList = vi.fn();
    render(<Boxes onList={onList} onFps={vi.fn()} />);
    const box = screen.getByLabelText('Hosts');
    await userEvent.type(box, 'a.com, b.com,');
    expect(box).toHaveValue('a.com, b.com,');
    expect(onList).toHaveBeenLastCalledWith(['a.com', 'b.com']);
    await userEvent.tab();
    expect(box).toHaveValue('a.com, b.com');
  });

  it('clamps a number only when typing is over', async () => {
    const onFps = vi.fn();
    render(<Boxes onList={vi.fn()} onFps={onFps} />);
    const box = screen.getByLabelText('Frames');
    await userEvent.clear(box);
    await userEvent.type(box, '15');
    expect(box).toHaveValue('15');
    expect(onFps).toHaveBeenLastCalledWith(15);
    await userEvent.clear(box);
    await userEvent.type(box, '99{Enter}');
    expect(box).toHaveValue('25');
    expect(onFps).toHaveBeenLastCalledWith(25);
    await userEvent.clear(box);
    await userEvent.tab();
    expect(box).toHaveValue('25');
  });

  it('does not lose a space the store trims, and does not send the text twice', async () => {
    const onCommit = vi.fn();
    render(<Trimmed onCommit={onCommit} />);
    const box = screen.getByLabelText('Title');
    await userEvent.type(box, 'Best pizza');
    expect(box).toHaveValue('Best pizza');
    const calls = onCommit.mock.calls.length;
    await userEvent.tab();
    expect(onCommit).toHaveBeenCalledTimes(calls);
  });
});
