import { afterEach, beforeEach, expect, it, vi } from 'vitest';

let stored: Map<string, string>;
beforeEach(() => {
  vi.resetModules();
  stored = new Map();
  vi.stubGlobal('localStorage', {
    get length() { return stored.size; },
    key: (i: number) => [...stored.keys()][i] ?? null,
    getItem: (key: string) => stored.get(key) ?? null,
    removeItem: (key: string) => stored.delete(key),
    setItem: (key: string, value: string) => stored.set(key, value),
  });
});
afterEach(() => vi.unstubAllGlobals());

it('only checks and learns after opt-in, and remembers both choices across reloads', async () => {
  let spelling = await import('./spelling');
  expect(spelling.checkSpelling()).toBe(false);
  expect(spelling.learnWord('Ордо')).toBe(false);
  spelling.setCheckSpelling(true);
  expect(spelling.learnWord('Ордо')).toBe(true);
  vi.resetModules();
  spelling = await import('./spelling');
  expect(spelling.checkSpelling()).toBe(true);
  expect(spelling.learnedRanges('😀 ОРДО Ордонос')).toEqual([[3, 7]]);
  expect(spelling.wordToLearn('Ордо')).toBeNull();
  spelling.setCheckSpelling(false);
  expect(spelling.learnedRanges('Ордо')).toEqual([]);
  expect(spelling.learnWord('other')).toBe(false);
});

it('learns one whole word and keeps the original UTF-16 offsets', async () => {
  const spelling = await import('./spelling');
  spelling.setCheckSpelling(true);
  expect(spelling.learnWord('two words')).toBe(false);
  expect(spelling.learnWord(' . ')).toBe(false);
  expect(spelling.learnWord(' Éowyn ')).toBe(true);
  expect(spelling.learnedRanges('😀 E\u0301owyn, Éowyneth Éowyn')).toEqual([[3, 9], [20, 25]]);
  expect(spelling.learnWord('éowyn')).toBe(false);
  expect(spelling.dictionaryRevision()).toBe(2);
});

it('retains a word learned in another tab when saving, and works with storage blocked', async () => {
  const spelling = await import('./spelling');
  spelling.setCheckSpelling(true);
  spelling.learnWord('first');
  stored.set('carnet.learnedWord.another', '1');
  spelling.learnWord('third');
  expect([...stored.keys()].filter((k) => k.startsWith('carnet.learnedWord.'))).toHaveLength(3);
  vi.stubGlobal('localStorage', { setItem() { throw new Error('blocked'); } });
  expect(spelling.learnWord('fourth')).toBe(true);
  expect(spelling.learnedRanges('fourth')).toEqual([[0, 6]]);
});
