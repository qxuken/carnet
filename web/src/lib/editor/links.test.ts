import { beforeAll, describe, expect, it, vi } from 'vitest';
import { EditorState } from '@codemirror/state';
import { type EditorView } from '@codemirror/view';
import { initSync, link_hand, link_opens, link_preview, note_href, typed_link_address, PageEditor } from '../../wasm/carnet_web.js';

// No window here: a store for the setting, as a browser keeps it.
const kept = vi.hoisted(() => {
  const m = new Map<string, string>();
  (globalThis as unknown as { localStorage: Storage }).localStorage = {
    getItem: (k: string) => m.get(k) ?? null,
    setItem: (k: string, v: string) => void m.set(k, v),
    removeItem: (k: string) => void m.delete(k),
  } as Storage;
  m.set('carnet.openLinks', 'double-click');
  return m;
});

import { followFragment, linkOpen, linkOpenWords, pressed, setLinkOpen } from './links';

beforeAll(async () => {
  const fs = await import(/* @vite-ignore */ ['node', 'fs'].join(':'));
  initSync({ module: fs.readFileSync(new URL('../../wasm/carnet_web_bg.wasm', import.meta.url)) });
});

describe('how links open', () => {
  it('keeps the original Markdown when confirming an unchanged address', () => {
    for (const link of ['[plan](docs/plan.pdf)', 'www.example.com', '<me@x.test>']) {
      const pe = new PageEditor('# Title\n\nRead ' + link);
      pe.select(1, 6, 1, 6);
      const before = pe.markdown();
      const address = pe.link_here();
      expect(address).toBeTruthy();
      pe.set_link(address);
      expect(pe.markdown()).toBe(before);
      pe.free();
    }
  });

  it('keeps the filename when linking to a different note named source.md', () => {
    expect(note_href('Work', 'Work/source.md', '#next')).toBe('source.md#next');
  });

  it('recognizes pasted local addresses, ports and attachments', () => {
    for (const address of ['localhost:8080/foo', 'www.x.org:88', 'attachments/Photo%201.png']) {
      expect(typed_link_address(address)).toBe(true);
    }
    expect(link_preview('attachments/Photo%201.png')).toBe('attachments/Photo%201.png');
  });

  it('previews the edited destination with the same address rules as insertion', () => {
    expect(link_preview('example.org/a b')).toBe('https://example.org/a%20b');
    expect(link_preview('me@x.test')).toBe('mailto:me@x.test');
    expect(link_preview('docs/plan.pdf', 'docs/plan.pdf')).toBe('docs/plan.pdf');
    expect(link_preview('Plan.md#next')).toBe('Plan.md#next');
    expect(link_preview('attachments/plan.pdf')).toBe('attachments/plan.pdf');
    expect(link_preview('#here')).toBe('#here');
    expect(link_preview('javascript:alert(1)')).toBeUndefined();
    expect(link_preview('me@x.test?attach=test')).toBeUndefined();
    expect(link_preview('  ')).toBeUndefined();
  });

  it('scrolls to a same-note anchor without opening a tab', () => {
    const pe = new PageEditor('# T\n\n[section](#section-1)\n<a id="section-1"></a>\n## A different heading');
    const dispatch = vi.fn();
    const view = { state: EditorState.create({ doc: pe.text() }), dispatch } as unknown as EditorView;
    expect(followFragment(pe, view, '#section-1')).toBe(true);
    expect(dispatch).toHaveBeenCalledOnce();
    expect(dispatch.mock.calls[0][0].effects.value.y).toBe('center');
    dispatch.mockClear();
    expect(followFragment(pe, view, '#missing')).toBe(true);
    expect(followFragment(pe, view, 'https://example.com')).toBe(false);
    expect(dispatch).not.toHaveBeenCalled();
    pe.free();
  });

  it('is kept in this browser, ⌘-click when none is', () => {
    expect(linkOpen()).toBe('double-click');
    setLinkOpen('click');
    expect(linkOpen()).toBe('click');
    expect(kept.get('carnet.openLinks')).toBe('click');
    setLinkOpen('cmd-click');
    expect(linkOpen()).toBe('cmd-click');
    expect(kept.has('carnet.openLinks')).toBe(false);
    expect(['Click', 'Double-click']).toEqual([linkOpenWords('click'), linkOpenWords('double-click')]);
    expect(['⌘-click', 'Ctrl-click']).toContain(linkOpenWords('cmd-click'));
  });

  // 0: no; 1: at the press; 2: once let go where it was pressed.
  it('opens by the press the setting names, and no other', () => {
    expect(link_opens('cmd-click', 1, true, false)).toBe(1);
    expect(link_opens('cmd-click', 1, false, false)).toBe(0);
    expect(link_opens('click', 1, false, false)).toBe(2);
    expect(link_opens('click', 1, true, false)).toBe(0);
    expect(link_opens('click', 1, false, true)).toBe(0);
    expect(link_opens('double-click', 1, false, false)).toBe(0);
    expect(link_opens('double-click', 2, false, false)).toBe(1);
    expect(link_opens('double-click', 1, true, false)).toBe(1);
  });

  it('shows a hand just when a press would open', () => {
    expect([link_hand('cmd-click', false, false), link_hand('cmd-click', true, false)]).toEqual([false, true]);
    expect([link_hand('click', false, false), link_hand('click', true, false), link_hand('click', false, true)]).toEqual([true, false, false]);
    expect(link_hand('double-click', false, false)).toBe(true);
  });

  // "see docs run": docs at 4..8, run (a script's) at 9..12.
  it('finds the link under a press: inside its words; never one that would run', () => {
    const pe = new PageEditor('# T\n\nsee [docs](https://a.test) [run](javascript:alert(1))\n');
    expect(pe.text().split('\n')[1]).toBe('see docs run');
    expect(pe.link_under(1, 6, 'click')).toBe('https://a.test');
    expect(pe.link_under(1, 8, 'click')).toBeUndefined();
    expect(pe.link_under(1, 8, 'cmd-click')).toBe('https://a.test');
    expect(pe.link_under(1, 2, 'click')).toBeUndefined();
    expect(pe.link_under(1, 11, 'click')).toBeUndefined();
    expect(pe.link_under(1, 11, 'cmd-click')).toBeUndefined();
  });

  // A bare address, as GitHub links one: a link here too.
  it('finds a bare address under a press', () => {
    const pe = new PageEditor('# T\n\nsee www.x.test/d, or me@y.test.\n');
    expect(pe.text().split('\n')[1]).toBe('see www.x.test/d, or me@y.test.');
    expect(pe.link_under(1, 6, 'click')).toBe('https://www.x.test/d');
    expect(pe.link_under(1, 24, 'cmd-click')).toBe('mailto:me@y.test');
    expect(pe.link_under(1, 2, 'click')).toBeUndefined();
  });

  // The finding: in Double-click, the second press of a triple-click
  // opened the link and the third chose its line. The third goes nowhere.
  it('takes a triple-click on a link for the double-click that opened it', () => {
    const link = (): string | null => 'https://a.test';
    let opened = false;
    const press = (n: number, url = link) => {
      const does = pressed('double-click', n, false, false, url, opened);
      opened = does === 'open' || (does === 'ignore' && opened);
      return does;
    };
    expect([press(1), press(2), press(3), press(4)]).toEqual([null, 'open', 'ignore', 'ignore']);
    // Not on a link: three presses choose the line, as anywhere.
    expect([press(1, () => null), press(2, () => null), press(3, () => null)]).toEqual([null, null, null]);
    expect(pressed('click', 1, false, false, link, false)).toBe('release');
    expect(pressed('click', 3, false, false, link, true)).toBe(null);
  });
});
