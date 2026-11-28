// The browser supplies the dictionary and its native correction menu.
const key = 'carnet.spellcheck';
const wordPrefix = 'carnet.learnedWord.';
let enabled = false;
try {
  enabled = localStorage.getItem(key) === 'on';
} catch { /* Storage is optional in private browsing. */ }

export const checkSpelling = () => enabled;
let revision = 0;
export const dictionaryRevision = () => revision;
const listeners = new Set<() => void>();

function changed() {
  revision++;
  for (const listener of listeners) listener();
}

export function onSpellingChange(listener: () => void) {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

// One entry per learned word keeps simultaneous additions in different tabs.
let dictionary: Set<string> | undefined;
function words(): Set<string> {
  if (!dictionary) {
    dictionary = new Set();
    try {
      for (let i = 0; i < localStorage.length; i++) {
        const entry = localStorage.key(i);
        if (entry?.startsWith(wordPrefix)) dictionary.add(entry.slice(wordPrefix.length));
      }
    } catch { /* Keep words learned in this session. */ }
  }
  return dictionary;
}

if (typeof window !== 'undefined') window.addEventListener('storage', (event) => {
  if (event.storageArea !== localStorage) return;
  if (event.key === key || event.key === null) {
    enabled = event.newValue === 'on';
    if (event.key === null) dictionary = undefined;
  } else if (event.key.startsWith(wordPrefix)) {
    const word = event.key.slice(wordPrefix.length);
    if (event.newValue === null) dictionary?.delete(word);
    else dictionary?.add(word);
  } else return;
  changed();
});

const token = /\p{L}[\p{L}\p{M}\p{N}]*(?:['’\-][\p{L}\p{M}\p{N}]+)*/gu;
const fold = (s: string) => s.normalize('NFC').toLowerCase();

export function wordToLearn(selection: string): string | null {
  const word = selection.trim();
  if (!enabled || !word || word.length > 200 || words().has(fold(word))) return null;
  return word.match(token)?.[0] === word ? word : null;
}

export function learnWord(selection: string): boolean {
  const word = wordToLearn(selection);
  if (!word) return false;
  const entry = fold(word);
  words().add(entry);
  try { localStorage.setItem(wordPrefix + entry, '1'); } catch { /* Session only. */ }
  changed();
  return true;
}

export function learnedRanges(text: string): [number, number][] {
  if (!enabled) return [];
  const dictionary = words();
  if (!dictionary.size) return [];
  const ranges: [number, number][] = [];
  for (const match of text.matchAll(token)) {
    if (dictionary.has(fold(match[0]))) ranges.push([match.index, match.index + match[0].length]);
  }
  return ranges;
}

export function setCheckSpelling(on: boolean) {
  if (enabled === on) return;
  enabled = on;
  try {
    if (on) localStorage.setItem(key, 'on');
    else localStorage.removeItem(key);
  } catch { /* The choice still applies for this session. */ }
  changed();
}
