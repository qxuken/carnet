// What the viewer keeps is sealed (AES-GCM) under a key the browser made
// and will not hand out: kept in IndexedDB as a CryptoKey that cannot be
// exported. Page script can't read it, but the browser keeps it with the
// site's data: Chromium and Firefox in the profile's files, where a copy
// of the profile opens it; Safari wrapped by the system's keychain
// (docs/SYNC.md §7, "Where the keys live").
//
// Each record is bound to its name (AES-GCM's associated data): moved
// under another name, one record doesn't open as another.

import * as db from './db';

const WRAP = 'wrap';

let wrap: Promise<CryptoKey> | null = null;

/// The key, read once and kept for the page's life (made, the first time).
function wrapKey(): Promise<CryptoKey> {
  wrap ??= (async () => {
    const have = await db.get<CryptoKey>(WRAP);
    if (have) return have;
    const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
    try {
      await db.add(WRAP, key);
    } catch (error) {
      // Another tab may have made the first key while we were waiting.
      const winner = await db.get<CryptoKey>(WRAP);
      if (!winner) throw error;
      return winner;
    }
    return key;
  })().catch((e) => {
    wrap = null;
    throw e;
  });
  return wrap;
}

/// Forgets the key held: the database was cleared, and a new one is made
/// on next use.
export function drop() {
  wrap = null;
}

/// A record as kept: `bound` when its name is its associated data (all
/// but those sealed before that was so).
type Kept = { iv: Uint8Array<ArrayBuffer>; sealed: ArrayBuffer; bound?: 1 };

const named = (name: string) => new TextEncoder().encode(`carnet sealed v1 ${name}`);

async function seal(name: string, bytes: Uint8Array): Promise<Kept> {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const sealed = await crypto.subtle.encrypt({ name: 'AES-GCM', iv, additionalData: named(name) }, await wrapKey(), new Uint8Array(bytes));
  return { iv, sealed, bound: 1 };
}

export async function put(name: string, bytes: Uint8Array): Promise<void> {
  await db.set(name, await seal(name, bytes));
}

export async function putMany(entries: [string, Uint8Array][]): Promise<void> {
  await db.setMany(await Promise.all(entries.map(async ([k, bytes]): Promise<[string, Kept]> => [k, await seal(k, bytes)])));
}

/// A cheap marker for other tabs. Only changes with the snapshot, in
/// the same transaction that consumes any recovered drafts.
export async function snapshot(bytes: Uint8Array, before: string | undefined, remove: () => string[]): Promise<string> {
  const revision = crypto.randomUUID();
  await db.snapshot(await seal('state', bytes), before, revision, remove);
  return revision;
}

/// The record kept as `name`; none if there's none, or it doesn't open
/// as that name's.
export async function get(name: string, requiredIfPresent = false): Promise<Uint8Array<ArrayBuffer> | null> {
  const v = await db.get<Kept>(name);
  if (v === undefined) return null;
  if (!v?.iv || !v.sealed) {
    if (requiredIfPresent) throw new Error('Unreadable record');
    return null;
  }
  const key = await wrapKey();
  let plain: Uint8Array<ArrayBuffer>;
  try {
    // (No `additionalData` at all for an unbound one: Chromium refuses
    // the member set to undefined.)
    const params: AesGcmParams = v.bound ? { name: 'AES-GCM', iv: v.iv, additionalData: named(name) } : { name: 'AES-GCM', iv: v.iv };
    plain = new Uint8Array(await crypto.subtle.decrypt(params, key, v.sealed));
  } catch (error) {
    if (requiredIfPresent) throw error;
    return null;
  }
  // A full disk may prevent migration. The old record is still readable.
  if (!v.bound) {
    try {
      await put(name, plain);
    } catch (error) {
      if (error instanceof db.Newer) throw error;
    }
  }
  return plain;
}
