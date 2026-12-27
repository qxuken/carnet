import { afterEach, expect, it, vi } from 'vitest';
import * as sealed from './sealed';
import { sync } from './sync.svelte';

vi.mock('../wasm/carnet_web.js', () => ({ is_picture_name: () => false, protocol: () => 1, app_version: () => 'test' }));
vi.mock('./sealed', () => ({ put: vi.fn(), putMany: vi.fn(), get: vi.fn() }));
vi.mock('./db', () => ({ get: async () => undefined, Newer: class extends Error {} }));

const file = { name: 'report.pdf', type: 'application/pdf', arrayBuffer: async () => new Uint8Array([4]).buffer } as File;
const vault = () => ({
  file_free: () => 'attachments/report.pdf',
  picture_free: (name: string, ext: string) => `attachments/${name}.${ext}`,
  file_id: () => 'id',
  upload_id: () => 'id',
  upload: vi.fn(() => 'id'),
  uploading: () => ['id'],
});
const quota = new DOMException('No space', 'QuotaExceededError');

afterEach(() => {
  Object.assign(sync, { vault: null, error: null });
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  vi.resetAllMocks();
});

it('downloads unsent work from the open vault even when browser storage stops responding', async () => {
  const zip = new Uint8Array([80, 75, 3, 4]);
  const click = vi.fn();
  vi.stubGlobal('document', { createElement: () => ({ click }) });
  const create = vi.spyOn(URL, 'createObjectURL').mockReturnValue('blob:test');
  Object.assign(sync, { vault: { ...vault(), unsent: () => [], upload_paths: () => ['attachments/report.pdf'], unsent_zip: () => zip } });
  vi.mocked(sealed.get).mockRejectedValue(new Error('Storage unavailable'));
  await sync.downloadUnsent();
  expect(click).toHaveBeenCalledOnce();
  expect(new Uint8Array(await (create.mock.calls[0][0] as Blob).arrayBuffer())).toEqual(zip);
});

it('does not offer a failed attachment to the server or return a broken link when storage fills', async () => {
  const v = vault();
  Object.assign(sync, { vault: v });
  const flush = vi.spyOn(sync as unknown as { flush(): void }, 'flush').mockImplementation(() => {});
  const say = vi.spyOn(sync, 'say').mockImplementation(() => {});
  vi.mocked(sealed.putMany).mockRejectedValueOnce(quota);
  expect(await sync.attach('', [file])).toEqual([]);
  expect(v.upload).not.toHaveBeenCalled();
  expect(flush).not.toHaveBeenCalled();
  expect(say).toHaveBeenCalledWith(expect.stringMatching(/storage|space/));
});

it('never imports an attachment into a different account if a file read was delayed', async () => {
  const other = vault();
  Object.assign(sync, { vault: vault() });
  const adding = sync.addFile('', file);
  Object.assign(sync, { vault: other });
  await expect(adding).rejects.toThrow();
  expect(other.upload).not.toHaveBeenCalled();
});

it('writes both records before offering the file and preserves the name reserved by another tab', async () => {
  const v = vault();
  Object.assign(sync, { vault: v });
  vi.spyOn(sync as unknown as { flush(): void }, 'flush').mockImplementation(() => {});
  const old = ['attachments/report.pdf', 'other'];
  vi.mocked(sealed.get).mockResolvedValue(new TextEncoder().encode(JSON.stringify([old])));
  vi.mocked(sealed.putMany).mockImplementation(async (entries) => {
    expect(v.upload).not.toHaveBeenCalled();
    expect(entries[0]).toEqual(['picture:id', new Uint8Array([4])]);
    expect(entries[1][0]).toBe('uploads');
    expect(JSON.parse(new TextDecoder().decode(entries[1][1]))).toEqual([old, ['attachments/report-2.pdf', 'id']]);
  });
  expect(await sync.addFile('', file)).toBe('attachments/report-2.pdf');
  expect(sealed.putMany).toHaveBeenCalledOnce();
  expect(v.upload).toHaveBeenCalledOnce();
});

it('refuses to overwrite a damaged upload list', async () => {
  Object.assign(sync, { vault: vault() });
  vi.mocked(sealed.get).mockResolvedValue(new TextEncoder().encode('{"broken":1}'));
  await expect(sync.addFile('', file)).rejects.toThrow(/attachment list/);
  expect(sealed.putMany).not.toHaveBeenCalled();
});

it('keeps the offline mapping after server acknowledgement when the vault save fails', async () => {
  Object.assign(sync, { vault: vault() });
  vi.mocked(sealed.get).mockResolvedValue(new TextEncoder().encode('[["attachments/report.pdf","id"]]'));
  const save = vi.spyOn(sync, 'keepNow').mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  sync['said']({ uploaded: 'id' });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(save).toHaveBeenCalledOnce();
  expect(sealed.put).not.toHaveBeenCalled();
  sync['said']({ uploaded: 'id' });
  await new Promise((resolve) => setTimeout(resolve, 0));
  expect(sealed.put).toHaveBeenCalledWith('uploads', new TextEncoder().encode('[]'));
});

it('resumes readable files even when a cleanup write fails during offline startup', async () => {
  const v = { ...vault(), file_id: (path: string) => path === 'lost.pdf' ? 'gone' : undefined };
  Object.assign(sync, { vault: v });
  vi.mocked(sealed.get).mockImplementation(async (key) => {
    if (key === 'uploads') return new TextEncoder().encode('[["lost.pdf","gone"],["report.pdf","id"]]');
    return key === 'picture:id' ? new Uint8Array([4]) : null;
  });
  vi.mocked(sealed.put).mockRejectedValueOnce(quota);
  await sync['resumeUploads']();
  expect(v.upload).toHaveBeenCalledWith('report.pdf', new Uint8Array([4]));
  expect(sync.error).toMatch(/storage/);
});

it('opens offline file bytes without fetching a blob URL blocked by the production page', async () => {
  Object.assign(sync, { vault: vault() });
  const fetch = vi.spyOn(globalThis, 'fetch').mockRejectedValue(new Error('Blocked by content policy'));
  const contents = new Uint8Array([0, 9, 128, 255]);
  vi.mocked(sealed.get).mockResolvedValue(contents);
  const opened = await sync.file('attachments/report.pdf');
  expect(new Uint8Array(await opened.arrayBuffer())).toEqual(contents);
  expect(fetch).not.toHaveBeenCalled();
});

it('never uploads changed bytes or forgets an offline attachment whose bytes vanished', async () => {
  const v = { ...vault(), file_id: () => undefined, upload_id: () => 'different', uploading: () => [] };
  Object.assign(sync, { vault: v });
  vi.mocked(sealed.get).mockImplementation(async (key) => {
    if (key === 'uploads') return new TextEncoder().encode('[["one.pdf","original"],["two.pdf","lost"]]');
    return key === 'picture:original' ? new Uint8Array([4]) : null;
  });
  await sync['resumeUploads']();
  expect(v.upload).not.toHaveBeenCalled();
  expect(sealed.put).not.toHaveBeenCalled();
  expect(sync.error).toMatch(/attachment/i);
});

it('never opens another file from a mismatched offline cache entry', async () => {
  const get_picture = vi.fn(() => undefined);
  Object.assign(sync, { vault: { ...vault(), get_picture, upload_id: () => 'wrong' } });
  vi.mocked(sealed.get).mockResolvedValue(new Uint8Array([9]));
  await expect(sync.file('attachments/report.pdf')).rejects.toThrow();
  expect(get_picture).toHaveBeenCalledWith('attachments/report.pdf');
});

it.each(['network', 'server'])('resumes a closed tab’s queued file after a %s outage', async (outage) => {
  // An acknowledgement could arrive during the scan, before its vault
  // save. Even if nothing is left in flight, keep the queue entry.
  const v = { ...vault(), file_id: () => undefined, uploading: () => [], connected: vi.fn(), disconnected: vi.fn() };
  Object.assign(sync, { vault: v, phase: 'ready' });
  const flush = vi.spyOn(sync as unknown as { flush(): void }, 'flush').mockImplementation(() => {});
  vi.mocked(sealed.get).mockImplementation(async (key) => key === 'uploads'
    ? new TextEncoder().encode('[["attachments/chapter.pdf","id"]]')
    : new Uint8Array([4]));
  vi.stubGlobal('WebSocket', class { static OPEN = 1; });
  vi.stubGlobal('navigator', { onLine: true });
  vi.stubGlobal('location', { protocol: 'https:', host: 'test.invalid' });
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  vi.useFakeTimers();
  try {
    if (outage === 'network') {
      sync['reconnect']();
    } else {
      sync['connect']();
      sync['ws']!.onclose!(new Event('close') as CloseEvent);
      vi.advanceTimersByTime(1000);
    }
    expect(v.upload).not.toHaveBeenCalled();
    sync['ws']!.onopen!(new Event('open'));
    await sync['uploads'].list();
    expect(v.upload).toHaveBeenCalledWith('attachments/chapter.pdf', new Uint8Array([4]));
    expect(flush).toHaveBeenCalled();
    expect(sealed.put).not.toHaveBeenCalled();
  } finally {
    Object.assign(sync, { ws: null });
    vi.useRealTimers();
    vi.unstubAllGlobals();
  }
});
