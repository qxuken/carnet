import { afterEach, expect, it, vi } from 'vitest';
import { sync } from './sync.svelte';
import * as db from './db';
import * as sealed from './sealed';

const { vault } = vi.hoisted(() => ({
  vault: {
    account: () => 'train', take_changed() {}, notes: () => '[]', folders: () => [],
    uploading: () => [], waiting: () => 0, files_waiting: () => 1, files_held: () => null,
    unsent: (before: string[]) => before, take_out: () => [],
    connected: vi.fn(), disconnected: vi.fn(), receive: vi.fn(),
  },
}));
vi.mock('../wasm/carnet_web.js', () => ({
  default: async () => {}, Vault: { open: () => vault }, state_refusal: () => null,
  protocol: () => 1, app_version: () => 'test',
}));
vi.mock('./sealed', () => ({
  get: vi.fn(async (name: string) => name === 'identity' ? new Uint8Array([1])
    : name === 'unsent' ? new TextEncoder().encode('["note"]') : null),
}));
vi.mock('./passkey', () => ({ support: async () => 'no' }));
vi.mock('./db', () => ({ get: async () => undefined, keys: vi.fn(async () => []), Newer: class extends Error {} }));

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  Object.assign(sync, { phase: 'loading', error: null, vault: null });
});

async function startWithoutIdentity(keys: string[]) {
  vi.stubGlobal('navigator', { onLine: false });
  vi.stubGlobal('location', new URL('http://localhost/'));
  vi.stubGlobal('addEventListener', vi.fn());
  vi.mocked(sealed.get).mockResolvedValueOnce(null);
  vi.mocked(db.keys).mockResolvedValueOnce(keys);
  await sync.start();
}

it.each(['state', 'revision', 'pending:old-tab:note', 'uploads'])('protects %s from a new pairing when the identity is missing', async (key) => {
  await startWithoutIdentity([key]);
  expect(sync.phase).toBe('loading');
  expect(sync.error).toMatch(/identity/);
});

it('allows first pairing when the browser has no account data', async () => {
  await startWithoutIdentity(['wrap']);
  expect(sync.phase).toBe('setup');
  expect(sync.error).toBeNull();
});

it('retains offline counts at startup and ignores late messages from a replaced socket', async () => {
  vi.useFakeTimers();
  const events = new EventTarget();
  const network = { userAgent: 'Browser', onLine: false };
  const sockets: Socket[] = [];
  class Socket {
    static OPEN = 1;
    readyState = 0;
    onopen?: () => void;
    onmessage?: (e: { data: ArrayBuffer }) => void;
    onclose?: () => void;
    constructor() { sockets.push(this); }
    close() { this.readyState = 3; }
  }
  vi.stubGlobal('WebSocket', Socket);
  vi.stubGlobal('navigator', network);
  vi.stubGlobal('location', new URL('http://localhost/'));
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  vi.stubGlobal('addEventListener', events.addEventListener.bind(events));
  vi.stubGlobal('dispatchEvent', events.dispatchEvent.bind(events));
  await sync.start();
  expect(sync.phase).toBe('ready');
  expect(sync.waiting).toBe(1);
  expect(sync.filesWaiting).toBe(1);
  expect(sync.status).toBe('Offline');
  expect(sockets).toHaveLength(0);
  network.onLine = true;
  events.dispatchEvent(new Event('online'));
  expect(sockets).toHaveLength(1);
  network.onLine = false;
  events.dispatchEvent(new Event('offline'));
  network.onLine = true;
  events.dispatchEvent(new Event('online'));
  expect(sockets).toHaveLength(2);
  sockets[0].onopen?.();
  sockets[0].onmessage?.({ data: new ArrayBuffer(1) });
  sockets[0].onclose?.();
  expect(vault.receive).not.toHaveBeenCalled();
  expect(vault.connected).not.toHaveBeenCalled();
  sockets[1].onopen?.();
  expect(vault.connected).toHaveBeenCalledOnce();
  sockets[1].onclose?.();
  network.onLine = false;
  events.dispatchEvent(new Event('offline'));
  await vi.advanceTimersByTimeAsync(3000);
  expect(sockets).toHaveLength(2);
});
