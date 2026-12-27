// The files put in here and not yet on the server, as kept across a
// reload: `[path, id]`s. Every change is made in the order it was asked,
// one after another, so the server's word that a file is in (asked
// the moment it comes) is never kept before the file was, nor lost
// between a read and a write of another change (uploads.test.ts).

export type Entry = [path: string, id: string];

/// A PUT stays in flight across socket reconnects. Give it the server's
/// full transfer window (BLOB_TIMEOUT), then let the retry queue take it.
export async function putFile(url: string, body: Uint8Array<ArrayBuffer> | undefined): Promise<Response> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 10 * 60_000);
  try {
    return await fetch(url, {
      method: 'PUT', body, signal: controller.signal,
      headers: { 'Content-Type': 'application/octet-stream' },
    });
  } finally {
    clearTimeout(timer);
  }
}

/// Where the list is kept: sealed, in the browser's database.
export type Keep = { read(): Promise<Entry[]>; write(list: Entry[]): Promise<void> };

export class Uploads {
  private last: Promise<unknown> = Promise.resolve();

  constructor(private keep: Keep) {}

  /// Keep the lock through the whole read, seal and write, including
  /// when another tab is adding a file or pruning its offline cache.
  withList<T>(work: (list: Entry[]) => Promise<T>): Promise<T> {
    const run = async () => work(await this.keep.read());
    const next = this.last.then(async () => globalThis.navigator?.locks
      ? navigator.locks.request('carnet-uploads', run)
      : run());
    // One that failed (storage refused) doesn't stop those after it.
    this.last = next.catch(() => {});
    return next;
  }

  /// `change` made to the list once every change asked before it is
  /// done (it may wait on more); `null` from it leaves the list as it
  /// is. The list after.
  private change(change: (list: Entry[]) => Entry[] | null | Promise<Entry[] | null>): Promise<Entry[]> {
    return this.withList(async (list) => {
      const now = await change(list);
      if (now) await this.keep.write(now);
      return now ?? list;
    });
  }

  /// The list, once the changes asked before are made.
  list(): Promise<Entry[]> {
    return this.change(() => null);
  }

  /// The id of the file on its way to `path`, if one is: the last put
  /// in there. What this browser shows there until the vault names it,
  /// from the copy kept here (after a reload, offline, say).
  async going(path: string): Promise<string | undefined> {
    const list = await this.list();
    for (let n = list.length - 1; n >= 0; n--) if (list[n][0] === path) return list[n][1];
    return undefined;
  }

  /// A file put in at `path`: kept as on its way. Asked before it's
  /// sent, so its "sent" comes after.
  add(path: string, id: string): Promise<Entry[]> {
    return this.change((list) => (list.some(([p, i]) => p === path && i === id) ? null : [...list, [path, id]]));
  }

  /// The same bytes may be going to another path in a different tab.
  /// Forget only paths already named in the saved vault.
  sent(id: string, saved: (path: string) => boolean = () => true): Promise<Entry[]> {
    return this.change((list) => {
      const now = list.filter(([path, i]) => i !== id || !saved(path));
      return now.length === list.length ? null : now;
    });
  }

  /// Resume verified bytes after a reload. The reader returns null for
  /// entries safe to forget, including files already in the saved vault.
  /// A missing or damaged pending file returns undefined so its entry
  /// stays protected from pruning. Keep active uploads by their new id.
  /// On reconnect the live vault can have acknowledgements not yet
  /// saved. Omit `going` then to leave cleanup to the save transaction.
  resume(bytes: (id: string, path: string) => Promise<Uint8Array | null | undefined>, upload: (path: string, bytes: Uint8Array) => string | undefined, going?: () => string[]): Promise<Entry[]> {
    return this.change(async (list) => {
      const handed: Entry[] = [];
      const unreadable = new Set<string>();
      for (const [path, id] of list) {
        const b = await bytes(id, path);
        if (b === undefined) {
          unreadable.add(id);
          handed.push([path, id]);
          continue;
        }
        const as = b ? upload(path, b) : undefined;
        if (as) handed.push([path, as]);
      }
      if (!going) return null;
      const on = new Set(going());
      const now = handed.filter(([, id]) => on.has(id) || unreadable.has(id));
      return now.length === list.length && now.every(([p, i], n) => p === list[n][0] && i === list[n][1]) ? null : now;
    });
  }
}
