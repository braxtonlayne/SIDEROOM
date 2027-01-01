import { useRef, useState, type ChangeEvent, type KeyboardEvent, type ReactNode } from 'react';

type TextBox = HTMLInputElement | HTMLTextAreaElement;

/** What to spread onto the text box. */
export interface DraftBox {
  value: string;
  onChange: (e: ChangeEvent<TextBox>) => void;
  onBlur: () => void;
  onKeyDown: (e: KeyboardEvent<TextBox>) => void;
}

export interface DraftInputProps<T> {
  /** The stored value. The box shows `format(value)` while nobody is typing in it. */
  value: T;
  format: (value: T) => string;
  /** The text as typed so far, or `undefined` while it is not a usable value yet. */
  parse: (text: string) => T | undefined;
  /**
   * The text once typing is over (blur or Enter): this is where numbers are clamped. `undefined` goes back to
   * the stored value. Defaults to `parse`.
   */
  finish?: (text: string) => T | undefined;
  onCommit: (value: T) => void;
  /** Draws the box. `draft` is the typed text, or `null` when the box shows the stored value. */
  children: (box: DraftBox, draft: string | null) => ReactNode;
}

/**
 * A text box whose text is never rewritten while it is being typed in. Every keystroke that `parse` accepts is
 * committed at once, so a Save button always sees what is in the box; the text is tidied on blur or Enter.
 */
export function DraftInput<T>({
  value,
  format,
  parse,
  finish,
  onCommit,
  children,
}: DraftInputProps<T>) {
  const [draft, setDraft] = useState<string | null>(null);
  // What this typing session last committed, so leaving the box does not send the same value again (it could
  // overwrite a newer one from somebody else).
  const sent = useRef<string | null>(null);

  const commit = (next: T) => {
    sent.current = format(next);
    onCommit(next);
  };
  const settle = () => {
    if (draft === null) return;
    const next = (finish ?? parse)(draft);
    if (next !== undefined && format(next) !== sent.current) commit(next);
    sent.current = null;
    setDraft(null);
  };

  const box: DraftBox = {
    value: draft ?? format(value),
    onChange: (e) => {
      const text = e.currentTarget.value;
      setDraft(text);
      const next = parse(text);
      if (next !== undefined) commit(next);
    },
    onBlur: settle,
    onKeyDown: (e) => {
      // In a text area Enter is a new line, not the end of typing.
      if (e.key !== 'Enter' || e.nativeEvent.isComposing) return;
      if (e.currentTarget instanceof HTMLInputElement) settle();
    },
  };

  return <>{children(box, draft)}</>;
}
