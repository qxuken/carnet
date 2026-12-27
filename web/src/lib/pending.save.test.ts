import { afterEach, expect, it, vi } from 'vitest';
import * as sealed from './sealed';
import * as db from './db';
import { sync } from './sync.svelte';

vi.mock('../wasm/carnet_web.js', () => ({}));
vi.mock('./sealed', () => ({
  put: vi.fn(), get: vi.fn(), drop: vi.fn(),
  snapshot: (bytes: Uint8Array) => sealed.put('state', bytes),
}));
vi.mock('./db', () => ({ keys: vi.fn(async () => []), get: vi.fn(), delMany: vi.fn(), destroy: vi.fn(), Newer: class extends Error {} }));

afterEach(async () => {
  await sync.pending.forget();
  Object.assign(sync, { vault: null, unsent: [], removed: null, error: null, revision: undefined });
  vi.resetAllMocks();
});

it('a slow autosave cannot replace the last words saved as the editor goes offline', async () => {
  let finish!: () => void;
  const slow = new Promise<void>((resolve) => { finish = resolve; });
  const disk = new Map<string, string>();
  vi.mocked(sealed.put).mockImplementation(async (key, bytes) => {
    const text = new TextDecoder().decode(bytes);
    if (key === 'state' && text === 'First') await slow;
    disk.set(key, text);
  });
  vi.mocked(db.delMany).mockImplementation(async (keys) => {
    for (const key of keys) disk.delete(key);
  });
  let words = 'First';
  Object.assign(sync, { vault: {
    unsent: () => [],
    save: () => new TextEncoder().encode(words),
    identity: () => new Uint8Array(),
    source: () => [words, words],
  } });
  const save = async (base: string) => {
    sync.pending.typed('n', base, words, null);
    sync.pending.sent('n', words, words);
    await sync.pending.settled();
    return sync.keepNow();
  };
  const autosave = save('initial');
  await new Promise((resolve) => setTimeout(resolve, 0));
  words = 'First and second';
  const leaving = save('First');
  await new Promise((resolve) => setTimeout(resolve, 0));
  finish();
  await Promise.all([autosave, leaving]);
  await sync.pending.settled();
  expect([...disk.keys()].some((key) => key.startsWith('pending:'))).toBe(false);
  expect(disk.get('state')).toBe('First and second');
});

it('warns when local storage refuses an offline save and keeps the draft until a retry works', async () => {
  Object.assign(sync, { vault: {
    unsent: () => [],
    save: () => new Uint8Array([1]),
    identity: () => new Uint8Array(),
    source: () => ['Field notes', 'v1'],
  } });
  sync.pending.typed('n', 'v0', 'Field notes', null);
  sync.pending.sent('n', 'v1', 'Field notes');
  await sync.pending.settled();
  vi.mocked(sealed.put).mockRejectedValueOnce(new Error('Quota exceeded'));
  expect(await sync.keepNow()).toBe(false);
  expect(sync.error).toMatch(/save/);
  expect(sync.pending.keys()).toEqual(['n']);
  expect(db.delMany).not.toHaveBeenCalled();
  expect(await sync.keepNow()).toBe(true);
  expect(sync.error).toBeNull();
  expect(sync.pending.keys()).toEqual([]);
  await sync.pending.settled();
});

it('combines requests arriving while storage is busy into one fresh snapshot', async () => {
  let finish!: () => void;
  const slow = new Promise<void>((resolve) => { finish = resolve; });
  vi.mocked(sealed.put).mockReturnValueOnce(slow);
  let words = 'First';
  const save = vi.fn(() => new TextEncoder().encode(words));
  Object.assign(sync, { vault: { unsent: () => [], save, identity: () => new Uint8Array() } });
  const first = sync.keepNow();
  await new Promise((resolve) => setTimeout(resolve, 0));
  words = 'Second';
  const next = sync.keepNow();
  words = 'Third';
  const last = sync.keepNow();
  finish();
  await Promise.all([first, next, last]);
  expect(save).toHaveBeenCalledTimes(2);
  expect(vi.mocked(sealed.put).mock.calls.filter(([key]) => key === 'state')
    .map(([, bytes]) => new TextDecoder().decode(bytes))).toEqual(['First', 'Third']);
});

it('includes words still in the typing delay when the browser is removed offline', async () => {
  let text = 'Before';
  const vault = {
    unsent: () => text === 'Before' ? [] : ['n'],
    files_waiting: () => 0,
    unsent_notes_count: (keys: string[]) => keys.length,
    save: () => new TextEncoder().encode(text),
    identity: () => new Uint8Array(),
    source: () => [text, text],
    edit: (_key: string, _base: string, md: string) => {
      text = md;
      return [md, md];
    },
    free: vi.fn(),
  };
  Object.assign(sync, { vault });
  sync.pending.typed('n', 'Before', 'Before and after', null);
  await sync['turnedAway']('Removed', false);
  expect(db.destroy).not.toHaveBeenCalled();
  expect(sync.removed).toBe('Removed');
  expect(sync.unsentCounts.notes).toBe(1);
  expect(sync['unsent']).toEqual(['n']);
  expect(text).toBe('Before and after');
  expect(sealed.put).toHaveBeenCalledWith('unsent', new TextEncoder().encode('["n"]'));
});

it('waits for the previous save before forgetting, without writing its identity again', async () => {
  let finish!: () => void;
  const slow = new Promise<void>((resolve) => { finish = resolve; });
  vi.mocked(sealed.put).mockReturnValueOnce(slow);
  const vault = {
    save: () => new Uint8Array([1]),
    identity: () => new Uint8Array(),
    ready: () => false,
    unsent: () => [],
    free: vi.fn(),
  };
  Object.assign(sync, { vault });
  const saving = sync.keepNow();
  await new Promise((resolve) => setTimeout(resolve, 0));
  const leaving = sync.forget();
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(db.destroy).not.toHaveBeenCalled();
  finish();
  expect(await saving).toBe(false);
  await leaving;
  expect(sealed.put).toHaveBeenCalledTimes(1);
  expect(db.destroy).toHaveBeenCalledTimes(1);
});

it('keeps the latest list of unsent notes when a slow write overlaps another edit', async () => {
  let finish!: () => void;
  const slow = new Promise<void>((resolve) => { finish = resolve; });
  let rooms = ['first'];
  let kept = '';
  vi.mocked(sealed.put).mockImplementation(async (key, bytes) => {
    if (key !== 'unsent') return;
    const list = new TextDecoder().decode(bytes);
    if (list === '["first"]') await slow;
    kept = list;
  });
  Object.assign(sync, { vault: {
    unsent: () => rooms,
    files_waiting: () => 0,
    files_held: () => undefined,
    save: () => new Uint8Array(),
    identity: () => new Uint8Array(),
  } });
  sync['flush']();
  await new Promise((resolve) => setTimeout(resolve, 0));
  // A backlog of acknowledgements arrives faster than IndexedDB can
  // write. Only the newest remaining list needs to follow the slow one.
  for (let n = 100; n > 0; n--) {
    rooms = Array.from({ length: n }, (_, i) => String(i));
    sync['flush']();
  }
  rooms = ['first', 'second'];
  sync['flush']();
  const saving = sync.keepNow();
  await new Promise((resolve) => setTimeout(resolve, 0));
  finish();
  await saving;
  expect(kept).toBe('["first","second"]');
  expect(vi.mocked(sealed.put).mock.calls.filter(([name]) => name === 'unsent')).toHaveLength(2);
});

it('stores the freshest vault even if the separate draft write failed', async () => {
  let kept = '';
  vi.mocked(sealed.put).mockImplementation(async (key, bytes) => {
    if (key.startsWith('pending:')) throw new Error('Quota exceeded');
    if (key === 'state') kept = new TextDecoder().decode(bytes);
  });
  Object.assign(sync, { vault: {
    unsent: () => ['n'],
    save: () => new TextEncoder().encode('Latest words'),
    identity: () => new Uint8Array(),
    source: () => ['Latest words', 'v1'],
  } });
  sync.pending.typed('n', 'v0', 'Latest words', null);
  sync.pending.sent('n', 'v1', 'Latest words');
  expect(await sync.keepNow()).toBe(true);
  await sync.pending.settled();
  expect(kept).toBe('Latest words');
  expect(sync.pending.keys()).toEqual([]);
});

it('keeps the current device identity when it changes during an offline save', async () => {
  let unblock!: () => void;
  const slow = new Promise<void>((resolve) => { unblock = resolve; });
  let identity = 1;
  let saved = 0;
  vi.mocked(sealed.put).mockImplementation(async (key, value) => {
    if (key === 'state') await slow;
    if (key === 'identity') saved = value[0];
  });
  Object.assign(sync, { vault: {
    unsent: () => [], save: () => new Uint8Array([1]), identity: () => new Uint8Array([identity]),
  } });
  const saving = sync.keepNow();
  await new Promise((resolve) => setTimeout(resolve, 0));
  identity = 2;
  sync['said']({ rekeyed: true });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(saved).toBe(2);
  unblock();
  expect(await saving).toBe(true);
  expect(saved).toBe(2);
});

it('stops writing if another tab upgraded the database while edits were waiting', async () => {
  const newer = new db.Newer();
  newer.message = 'Reload for a newer Carnet';
  vi.mocked(sealed.put).mockRejectedValueOnce(newer);
  Object.assign(sync, { phase: 'ready', vault: {
    unsent: () => ['n'], save: () => new Uint8Array([1]), identity: () => new Uint8Array(), free: vi.fn(),
  } });
  expect(await sync.keepNow()).toBe(false);
  expect(sync.phase).toBe('loading');
  expect(sync.error).toBe(newer.message);
  expect(sealed.put).toHaveBeenCalledTimes(1);
});

it('a clean tab never erases shared storage on remote removal', async () => {
  Object.assign(sync, { vault: {
    unsent: () => [], unsent_notes_count: () => 0, files_waiting: () => 0,
    save: () => new Uint8Array([1]), identity: () => new Uint8Array(),
  } });
  await sync['turnedAway']('Removed', false);
  expect(db.destroy).not.toHaveBeenCalled();
  expect(sync.removed).toBe('Removed');
});

it('defers forgetting until the first check finishes and warns if it stalls', async () => {
  Object.assign(sync, { vault: {
    unsent: () => [], unsent_notes_count: () => 0, files_waiting: () => 0,
    save: () => new Uint8Array([1]), identity: () => new Uint8Array(),
  } });
  let resume!: () => void;
  const stalled = new Promise<void>((resolve) => { resume = resolve; });
  const list = vi.spyOn(sync['uploads'], 'list').mockImplementation(async () => {
    await stalled;
    return [['attachments/report.pdf', 'id']];
  });
  vi.useFakeTimers();
  try {
    const checking = sync['turnedAway']('Removed', false);
    expect(sync.checkingUnsent).toBe(true);
    sync.forgetRemoved();
    expect(sync['vault']).not.toBeNull();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(sync.checkingUnsent).toBe(false);
    expect(sync.error).toMatch(/check all unsent changes/);
    resume();
    await checking;
    expect(sync.unsentCounts.files).toBe(1);
    expect(sync.error).toBeNull();
  } finally {
    resume();
    list.mockRestore();
    vi.useRealTimers();
  }
});

it('consumes the old draft with its replacement when a phone deletes the original before removal', async () => {
  let words = '';
  const vault = {
    unsent: () => ['copy'], unsent_notes_count: () => 1, files_waiting: () => 0,
    save: () => new TextEncoder().encode(words), identity: () => new Uint8Array(),
    source: (key: string) => key === 'copy' ? [words, 'v1'] : undefined,
    create: () => 'copy',
    edit: (_key: string, _base: string, md: string) => {
      words = md;
      return [words, 'v1'];
    },
  };
  Object.assign(sync, { vault });
  sync.pending.typed('gone', 'old', 'Last paragraph', null);
  const saved: [string, string[]][] = [];
  // An earlier snapshot is still sealing when the draft is replayed.
  let resume!: () => void;
  const slow = new Promise<void>((resolve) => { resume = resolve; });
  const snapshot = vi.spyOn(sealed, 'snapshot').mockImplementation(async (bytes, _, remove) => {
    if (!bytes.length) await slow;
    saved.push([new TextDecoder().decode(bytes), remove()]);
    const revision = String(saved.length);
    if (saved.length === 1) vi.mocked(db.get).mockResolvedValueOnce(revision);
    return revision;
  });
  try {
    const saving = sync.keepNow();
    await vi.waitFor(() => expect(snapshot).toHaveBeenCalledOnce());
    const removed = sync['turnedAway']('Removed', false);
    await vi.waitFor(() => expect(words).toBe('Last paragraph'));
    resume();
    await Promise.all([saving, removed]);
    expect(saved).toEqual([['', []], ['Last paragraph', [sync['draftPrefix'] + 'gone']]]);
    expect(sync.pending.keys()).toEqual([]);
  } finally {
    resume();
    snapshot.mockRestore();
  }
});

it('rescues a sent edit when another tab’s deletion is first merged during removal', async () => {
  let deleted = false;
  let copy = '';
  Object.assign(sync, { vault: {
    source: (key: string) => key === 'copy' ? [copy, 'new'] : deleted ? undefined : ['Last words', 'sent'],
    create: () => 'copy',
    edit: (_key: string, _base: string, md: string) => {
      copy = md;
      return [copy, 'new'];
    },
    merge_saved: () => { deleted = true; return true; },
    has_changed: () => false,
    unsent: () => copy ? ['copy'] : [], unsent_notes_count: (rooms: string[]) => rooms.length,
    save: () => new TextEncoder().encode(copy), identity: () => new Uint8Array(),
    can_update_identity: () => false,
  } });
  sync.pending.typed('gone', 'base', 'Last words', null);
  sync.pending.sent('gone', 'sent', 'Last words');
  vi.mocked(db.get).mockResolvedValueOnce('deletion');
  vi.mocked(sealed.get).mockImplementation(async (name) => name === 'state' || name === 'identity' ? new Uint8Array([1]) : null);
  await sync['turnedAway']('Removed', false);
  expect(copy).toBe('Last words');
  expect(sync.unsentCounts.notes).toBe(1);
  expect(sync.pending.keys()).toEqual([]);
});

it('offers and exports an offline file from another tab after that tab has closed', async () => {
  const unsent_zip = vi.fn(() => new Uint8Array());
  Object.assign(sync, { vault: {
    unsent: () => [], unsent_notes_count: () => 0, files_waiting: () => 0, uploading: () => [], upload_paths: () => [],
    save: () => new Uint8Array(), identity: () => new Uint8Array(), upload_id: () => 'id', unsent_zip,
  } });
  const bytes = new Uint8Array([1, 2, 3]);
  vi.mocked(sealed.get).mockImplementation(async (name) => name === 'uploads'
    ? new TextEncoder().encode('[["attachments/notes.pdf","id"]]')
    : name === 'picture:id' ? bytes : null);
  vi.stubGlobal('document', { createElement: () => ({ click: vi.fn() }) });
  try {
    await sync['turnedAway']('Removed', false);
    expect(sync.unsentCounts.files).toBe(1);
    await sync.downloadUnsent();
    expect(unsent_zip).toHaveBeenCalledWith([], ['attachments/notes.pdf'], [bytes]);
  } finally {
    vi.unstubAllGlobals();
  }
});

it('exports an abandoned tab’s last journal after removal and leaves live drafts alone', async () => {
  const lost = 'pending:closed:n';
  const live = 'pending:writing:n';
  const record = (md: string) => new TextEncoder().encode(JSON.stringify({
    key: 'n', bases: ['base'], md, folder: null, sent: false,
  }));
  vi.mocked(db.keys).mockResolvedValue([lost, live]);
  vi.mocked(sealed.get).mockImplementation(async (key) => key === lost ? record('Last words')
    : key === live ? record('In progress') : null);
  const request = (name: string, work: () => unknown, check?: (lock: object | null) => unknown) =>
    check ? check(name === 'carnet-drafts-closed' ? {} : null) : work();
  vi.stubGlobal('navigator', { locks: { request } });
  let words = 'Before';
  const unsent_zip = vi.fn(() => new TextEncoder().encode(words));
  Object.assign(sync, { vault: {
    unsent: () => words === 'Before' ? [] : ['n'], unsent_notes_count: (rooms: string[]) => rooms.length, upload_paths: () => [],
    save: () => new TextEncoder().encode(words), identity: () => new Uint8Array(),
    source: () => [words, 'base'],
    edit: (_key: string, _base: string, md: string) => {
      words = md;
      return [words, 'new'];
    },
    unsent_zip,
  } });
  const commits: [string, string[]][] = [];
  const snapshot = vi.spyOn(sealed, 'snapshot').mockImplementation(async (bytes, _, remove) => {
    commits.push([new TextDecoder().decode(bytes), remove()]);
    return 'saved';
  }).mockRejectedValueOnce(new Error('No space'));
  vi.stubGlobal('document', { createElement: () => ({ click: vi.fn() }) });
  try {
    await sync['turnedAway']('Removed', false);
    expect(sync.unsentCounts.notes).toBe(1);
    expect(sync.error).toMatch(/save/);
    expect(await sync.keepNow()).toBe(true);
    expect(vi.mocked(sealed.get).mock.calls.filter(([key]) => key === lost)).toHaveLength(1);
    expect(commits).toEqual([['Last words', [lost]]]);
    await sync.downloadUnsent();
    expect(unsent_zip).toHaveBeenCalledWith(['n'], [], []);
  } finally {
    vi.unstubAllGlobals();
    snapshot.mockRestore();
  }
});

it('warns when a queued attachment is damaged and still exports the unsent notes', async () => {
  const unsent_zip = vi.fn(() => new Uint8Array());
  Object.assign(sync, { vault: {
    unsent: () => ['n'], unsent_notes_count: () => 1, unsent_zip, upload_id: () => 'wrong', upload_paths: () => [],
  } });
  vi.mocked(sealed.get).mockImplementation(async (name) => name === 'uploads'
    ? new TextEncoder().encode('[["attachments/notes.pdf","id"]]')
    : new Uint8Array([9]));
  vi.stubGlobal('document', { createElement: () => ({ click: vi.fn() }) });
  try {
    await sync.downloadUnsent();
    expect(sync.error).toMatch(/attachments/i);
    expect(unsent_zip).toHaveBeenCalledWith(['n'], [], []);
  } finally {
    vi.unstubAllGlobals();
  }
});
