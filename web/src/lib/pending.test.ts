import { describe, expect, it, vi } from 'vitest';
import { type Entry, Pending, recover, replay, type Notes } from './pending';
import { readRoute, recoveredAddress } from './routes';

/// Records kept as IndexedDB keeps them: each write a moment later. What
/// they hold survives the page (a reload is a new `Pending` over them).
function kept() {
  const records = new Map<string, Entry>();
  let puts = 0;
  const later = () => new Promise((r) => setTimeout(r, Math.random() * 3));
  return {
    store: {
      put: async (key: string, e: Entry) => {
        await later();
        puts++;
        records.set(key, JSON.parse(JSON.stringify(e)));
      },
      del: async (key: string) => {
        await later();
        records.delete(key);
      },
    },
    entries: () => [...records.values()],
    puts: () => puts,
  };
}

/// A vault as last kept on disk: each note's versions (a version's text),
/// and the one it's at. An edit from a version it doesn't know is
/// refused, as `NoteDoc::apply_from` refuses one; from an older one, its
/// change made beside those since, as a merge does.
function vault(notes: Record<string, [string, string][]>): Notes & { text(key: string): string | undefined } {
  const docs = new Map(Object.entries(notes).map(([k, vs]) => [k, { versions: new Map(vs), at: vs[vs.length - 1][0] }]));
  let n = 0;
  return {
    source: (key) => {
      const d = docs.get(key);
      return d ? [d.versions.get(d.at)!, d.at] : null;
    },
    create: () => {
      const key = `add${++n}`;
      docs.set(key, { versions: new Map([['v0', '']]), at: 'v0' });
      return key;
    },
    edit: (key, base, md) => {
      const d = docs.get(key);
      if (!d || !d.versions.has(base)) return null;
      const now = d.versions.get(d.at)!;
      const was = d.versions.get(base)!;
      // From an older version: what was added since it, kept after.
      const merged = base === d.at ? md : md + now.slice(was.length);
      const v = `${d.at}+`;
      d.versions.set(v, merged);
      d.at = v;
      return [merged, v];
    },
    text: (key) => {
      const d = docs.get(key);
      return d?.versions.get(d.at);
    },
  };
}

describe('words typed, then a reload', () => {
  // The finding: words typed within about 2 s of a reload were lost: the
  // editor sends them after 500 ms, and the vault is kept 1.5 s after
  // that. They're kept apart at once now, and made again on opening.
  it('are made again on the vault as it was kept, when neither sent nor kept', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('n', 'v1', 'Hello', null);
    p.typed('n', 'v1', 'Hello world', null);
    await p.settled();
    // Reloaded: the vault on disk is at v1, as it was opened.
    const disk = vault({ n: [['v1', 'Hel']] });
    expect(replay(k.entries(), disk)).toEqual(new Map([['n', 'n']]));
    expect(disk.text('n')).toBe('Hello world');
  });

  it('sent and not kept: made from the version kept, once', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('n', 'v1', 'Hello', null);
    p.sent('n', 'v2', 'Hello');
    p.typed('n', 'v2', 'Hello there', null);
    await p.settled();
    expect(k.entries()[0].bases).toEqual(['v2', 'v1']);
    // The vault kept before the send: v2 unknown to it.
    const disk = vault({ n: [['v1', 'Hel']] });
    replay(k.entries(), disk);
    expect(disk.text('n')).toBe('Hello there');
  });

  it('sent and kept, then more: made from the version kept, not twice', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('n', 'v1', 'Hello', null);
    p.sent('n', 'v2', 'Hello');
    p.kept([['n', 'v2']]);
    await p.settled();
    expect(k.entries(), 'all of it kept: let go').toEqual([]);
    p.typed('n', 'v2', 'Hello again', null);
    await p.settled();
    const disk = vault({ n: [['v1', 'Hel'], ['v2', 'Hello']] });
    replay(k.entries(), disk);
    expect(disk.text('n')).toBe('Hello again');
  });

  it('sent and kept, the record not told yet: not made twice', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('n', 'v1', 'Hello', null);
    await p.settled();
    // Kept with the edit in it (v2); this record still at v1.
    const disk = vault({ n: [['v1', 'Hel'], ['v2', 'Hello']] });
    expect(replay(k.entries(), disk).get('n')).toBe('n');
    expect(disk.source('n')?.[1]).toBe('v2');
    expect(disk.text('n')).toBe('Hello');
  });

  it('with words from another device kept since: both stay', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('n', 'v1', 'Mine. ', null);
    await p.settled();
    // Kept on disk: another device's words, after v1.
    const disk = vault({ n: [['v1', ''], ['v1r', 'Theirs.']] });
    replay(k.entries(), disk);
    expect(disk.text('n')).toBe('Mine. Theirs.');
  });

  it('recovers a separate copy when no saved version can accept the draft', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('aa', 'lost', 'My changes', null);
    p.typed('bb', 'lost', 'Second note', null);
    await p.settled();
    const disk = vault({ aa: [['v2', 'Other changes']] });
    const recovered = replay(k.entries(), disk);
    expect(disk.text('aa')).toBe('Other changes');
    expect(disk.text(recovered.get('aa')!)).toBe('My changes');
    expect(disk.text(recovered.get('bb')!)).toBe('Second note');
    for (const original of ['#note/aa', '#note/aa/history', '#note/aa?section=trip']) {
      expect(recoveredAddress(original, recovered, (key) => !!disk.source(key))).toBe(original);
    }
  });

  it('in a new note the vault never kept: a note again, in its folder', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('fresh', 'v0', '# Trip\n\nPack the tent', 'Plans');
    await p.settled();
    const disk = vault({});
    const create = vi.spyOn(disk, 'create');
    const made = replay(k.entries(), disk);
    expect(create).toHaveBeenCalledWith('Plans');
    expect(made.get('fresh')).toBe('add1');
    expect(disk.text('add1')).toBe('# Trip\n\nPack the tent');
  });

  it('reopens the note being written after a reload and keeps the next edit in it', async () => {
    const k = kept();
    const p = new Pending(k.store);
    p.typed('aa', 'v0', '# Packing', 'Plans');
    p.typed('bb', 'v0', '# Trip', 'Plans');
    await p.settled();
    const disk = vault({});
    const recovered = replay(k.entries(), disk);
    const address = recoveredAddress('#note/bb/new', recovered, (key) => !!disk.source(key));
    const route = readRoute(address);
    if (route.kind !== 'note' || !route.editing) throw new Error('Expected to be writing');
    expect(route.fresh).toBe(false);
    const source = disk.source(route.key);
    expect(source?.[0]).toBe('# Trip');
    disk.edit(route.key, source![1] as string, '# Trip\n\nPack the tent');
    expect(disk.text(route.key)).toBe('# Trip\n\nPack the tent');
  });

  it('cleans up only records accounted for in a successful save', async () => {
    const record = (key: string, md: string) => new TextEncoder().encode(JSON.stringify({
      key, bases: ['v1'], md, folder: 'Plans', sent: false,
    }));
    const records = new Map([
      ['existing', record('existing', 'Edited')],
      ['blank', record('blank', '')],
      ['invalid', new Uint8Array([255])],
      ['wrong', record('existing', 'Wrong note')],
      ['unplaced', record('unplaced', 'Keep for later')],
    ]);
    const disk = vault({ existing: [['v1', 'Original']] });
    disk.create = () => null;
    const read = async (key: string) => records.get(key) ?? null;
    const save = vi.fn(async (_keys: string[]) => true);
    const keys = [...records.keys(), 'unreadable'];
    const interrupted = await recover(keys, disk, { read, save: async () => false });
    expect(interrupted.size).toBe(0);
    const recovered = await recover(keys, disk, { read, save });
    expect(disk.text('existing')).toBe('Edited');
    expect([...recovered]).toEqual([['existing', 'existing']]);
    expect(save).toHaveBeenCalledExactlyOnceWith(['existing', 'blank']);
  });

  it('keeps words typed as the last write completes', async () => {
    let saved = '';
    const p = new Pending({
      async put(_, entry) { saved = entry.md; },
      async del() {},
    });
    p.typed('n', 'v1', 'First', null);
    await Promise.resolve();
    p.typed('n', 'v1', 'First and second', null);
    await p.settled();
    expect(saved).toBe('First and second');
  });

  it('are written at once, the latest last, each note on its own', async () => {
    const k = kept();
    const p = new Pending(k.store);
    for (const w of ['a', 'ab', 'abc', 'abcd']) p.typed('n', 'v1', w, null);
    p.typed('m', 'w1', 'other', null);
    await p.settled();
    expect(k.puts()).toBeLessThanOrEqual(3);
    expect(Object.fromEntries(k.entries().map((e) => [e.key, e.md]))).toEqual({ n: 'abcd', m: 'other' });
  });
});

it('retires only the journal entries present when a merged snapshot was taken', async () => {
  const p = new Pending({ put: async () => {}, del: async () => {} });
  p.typed('n', 'first', 'my words', null);
  p.sent('n', 'mine', 'my words');
  const versions = p.checkpoint(() => 'both tabs');
  expect(p.included(versions)).toEqual(['n']);
  p.typed('n', 'both tabs', 'newer still', null);
  expect(p.included(versions)).toEqual([]);
  p.kept(versions);
  await p.settled();
  expect(p.drafts()[0].md).toBe('newer still');
});
