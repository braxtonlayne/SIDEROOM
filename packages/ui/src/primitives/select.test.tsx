import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useState } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { Modal } from './Modal/Modal';
import { Popover } from './Overlay/Overlay';
import { Combobox, MultiSelect, Select, type SelectOption } from './Select/Select';

const fruit: SelectOption[] = [
  { value: 'apple', label: 'Apple' },
  { value: 'banana', label: 'Banana', disabled: true },
  { value: 'cherry', label: 'Cherry' },
  { value: 'date', label: 'Date' },
];

describe('Select', () => {
  it('opens a listbox, navigates (skipping disabled) and selects with the keyboard', async () => {
    const onValueChange = vi.fn();
    render(
      <Select
        aria-label="Fruit"
        options={fruit}
        placeholder="Pick one"
        onValueChange={onValueChange}
      />,
    );
    const box = screen.getByRole('combobox', { name: 'Fruit' });
    expect(box).toHaveTextContent('Pick one');
    expect(box).toHaveAttribute('aria-expanded', 'false');
    box.focus();
    await userEvent.keyboard('{ArrowDown}');
    expect(box).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByRole('listbox')).toBeInTheDocument();
    expect(box).toHaveAttribute('aria-activedescendant', screen.getAllByRole('option')[0]?.id);
    await userEvent.keyboard('{ArrowDown}');
    expect(screen.getByRole('option', { name: /Cherry/ })).toHaveAttribute('data-active', 'true');
    await userEvent.keyboard('{Enter}');
    expect(onValueChange).toHaveBeenCalledWith('cherry');
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(box).toHaveTextContent('Cherry');
    expect(box).toHaveFocus();
  });

  it('selects by mouse, marks aria-selected, closes on Escape', async () => {
    render(<Select aria-label="Fruit" options={fruit} defaultValue="date" />);
    const box = screen.getByRole('combobox');
    await userEvent.click(box);
    expect(screen.getByRole('option', { name: /Date/ })).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByRole('option', { name: /Banana/ })).toHaveAttribute('aria-disabled', 'true');
    await userEvent.keyboard('{Escape}');
    expect(screen.queryByRole('listbox')).toBeNull();
    await userEvent.click(box);
    await userEvent.click(screen.getByRole('option', { name: /Apple/ }));
    expect(box).toHaveTextContent('Apple');
  });

  it('type-ahead moves the active option', async () => {
    render(<Select aria-label="Fruit" options={fruit} />);
    screen.getByRole('combobox').focus();
    await userEvent.keyboard('c');
    expect(screen.getByRole('option', { name: /Cherry/ })).toHaveAttribute('data-active', 'true');
  });

  it('virtualizes large option sets', async () => {
    const many = Array.from({ length: 5000 }, (_, i) => ({ value: `v${i}`, label: `Option ${i}` }));
    render(<Select aria-label="Big" options={many} />);
    await userEvent.click(screen.getByRole('combobox'));
    const rendered = screen.getAllByRole('option');
    expect(rendered.length).toBeGreaterThan(0);
    expect(rendered.length).toBeLessThan(40);
    expect(rendered[0]).toHaveAttribute('aria-setsize', '5000');
  });
});

describe('Combobox', () => {
  it('filters as you type, shows an empty state, and commits the choice', async () => {
    const onValueChange = vi.fn();
    render(<Combobox aria-label="Fruit" options={fruit} onValueChange={onValueChange} />);
    const input = screen.getByRole('combobox');
    await userEvent.click(input);
    expect(screen.getAllByRole('option')).toHaveLength(4);
    await userEvent.type(input, 'ch');
    expect(screen.getAllByRole('option')).toHaveLength(1);
    await userEvent.keyboard('{Enter}');
    expect(onValueChange).toHaveBeenCalledWith('cherry');
    expect(input).toHaveValue('Cherry');

    await userEvent.clear(input);
    await userEvent.type(input, 'zzz');
    expect(screen.queryAllByRole('option')).toHaveLength(0);
    expect(screen.getByRole('status')).toHaveTextContent('No results');
  });

  it('closes when focus leaves and restores the selected label', async () => {
    render(
      <>
        <Combobox aria-label="Fruit" options={fruit} defaultValue="apple" />
        <button>after</button>
      </>,
    );
    const input = screen.getByRole('combobox');
    await userEvent.click(input);
    await userEvent.type(input, 'x');
    await userEvent.click(screen.getByText('after'));
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(input).toHaveValue('Apple');
  });
});

describe('MultiSelect', () => {
  function Harness() {
    const [values, setValues] = useState<string[]>(['apple']);
    return (
      <MultiSelect aria-label="Fruit" options={fruit} values={values} onValuesChange={setValues} />
    );
  }

  it('toggles several values, keeps the list open, and removes chips', async () => {
    render(<Harness />);
    const input = screen.getByRole('combobox');
    expect(screen.getByRole('button', { name: 'Remove Apple' })).toBeInTheDocument();
    await userEvent.click(input);
    expect(screen.getByRole('listbox')).toHaveAttribute('aria-multiselectable', 'true');
    await userEvent.click(screen.getByRole('option', { name: /Cherry/ }));
    await userEvent.click(screen.getByRole('option', { name: /Date/ }));
    expect(screen.getByRole('listbox')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Remove Cherry' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: /Date/ })).toHaveAttribute('aria-selected', 'true');
    await userEvent.click(screen.getByRole('option', { name: /Apple/ }));
    expect(screen.queryByRole('button', { name: 'Remove Apple' })).toBeNull();
    await userEvent.click(screen.getByRole('button', { name: 'Remove Date' }));
    expect(screen.queryByRole('button', { name: 'Remove Date' })).toBeNull();
  });

  it('Backspace on an empty query removes the last chip', async () => {
    render(<Harness />);
    await userEvent.click(screen.getByRole('combobox'));
    await userEvent.keyboard('{Backspace}');
    expect(screen.queryByRole('button', { name: 'Remove Apple' })).toBeNull();
  });
});

describe('Select row height (D-1022)', () => {
  const orig = window.matchMedia;
  const phone = (on: boolean) => {
    window.matchMedia = ((q: string) => ({
      matches: on && q.includes('720px'),
      media: q,
      addEventListener() {},
      removeEventListener() {},
      addListener() {},
      removeListener() {},
      onchange: null,
      dispatchEvent: () => false,
    })) as unknown as typeof window.matchMedia;
  };
  const open = async (rowHeight?: number) => {
    render(<Select aria-label="F" options={fruit} rowHeight={rowHeight} />);
    const box = screen.getByRole('combobox', { name: 'F' });
    box.focus();
    await userEvent.keyboard('{ArrowDown}');
    return screen.getByRole('listbox');
  };
  const rows = () => screen.getAllByRole('option').map((o) => (o as HTMLElement).style.height);
  afterEach(() => {
    window.matchMedia = orig;
  });
  it('is 36 at pointer widths', async () => {
    phone(false);
    const list = await open();
    expect(rows()[0]).toBe('36px');
    expect(list.style.height).toBe('144px');
  });
  it('is 44 on a phone, list height agrees; a smaller caller height becomes 44, a larger one stays', async () => {
    phone(true);
    const list = await open();
    expect(rows()[0]).toBe('44px');
    expect(list.style.height).toBe('176px');
  });
  it('keeps a caller height of 44 or more on a phone', async () => {
    phone(true);
    await open(52);
    expect(rows()[0]).toBe('52px');
  });
});

describe('Escape and Tab with a list open inside a dialog', () => {
  it('Escape closes only the list, and a second Escape closes the dialog', async () => {
    const onClose = vi.fn();
    render(
      <Modal open title="T" onClose={onClose}>
        <input aria-label="Name" />
        <Select aria-label="Fruit" options={fruit} />
      </Modal>,
    );
    await userEvent.type(screen.getByLabelText('Name'), 'kept');
    await userEvent.click(screen.getByRole('combobox'));
    await userEvent.keyboard('{Escape}');
    expect(screen.queryByRole('listbox')).toBeNull();
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByLabelText('Name')).toHaveValue('kept');
    await userEvent.keyboard('{Escape}');
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it('Tab from an open list stays inside the dialog', async () => {
    render(
      <>
        <button type="button">outside</button>
        <Modal open title="T" onClose={() => {}}>
          <Select aria-label="Fruit" options={fruit} />
        </Modal>
      </>,
    );
    await userEvent.click(screen.getByRole('combobox'));
    await userEvent.tab();
    expect(screen.getByRole('button', { name: /close/i })).toHaveFocus();
    expect(screen.queryByRole('listbox')).toBeNull();
  });

  it('Escape in a popover inside a dialog closes only the popover', async () => {
    const onClose = vi.fn();
    render(
      <Modal open title="T" onClose={onClose}>
        <Popover label="Filters" trigger={<button type="button">Filter</button>}>
          <p>inside</p>
        </Popover>
      </Modal>,
    );
    await userEvent.click(screen.getByRole('button', { name: 'Filter' }));
    await userEvent.keyboard('{Escape}');
    expect(screen.queryByRole('dialog', { name: 'Filters' })).toBeNull();
    expect(onClose).not.toHaveBeenCalled();
  });
});
