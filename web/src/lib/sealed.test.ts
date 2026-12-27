import { expect, it, vi } from 'vitest';
import * as db from './db';
import { drop, get, putMany } from './sealed';

vi.mock('./db', () => ({
  get: vi.fn(), set: vi.fn(), setMany: vi.fn(), Newer: class extends Error {},
}));

it('can still open a legacy record when upgrading it runs out of storage', async () => {
  drop();
  const key = await crypto.subtle.generateKey({ name: 'AES-GCM', length: 256 }, false, ['encrypt', 'decrypt']);
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const words = new TextEncoder().encode('Offline diary');
  const sealed = await crypto.subtle.encrypt({ name: 'AES-GCM', iv }, key, words);
  vi.mocked(db.get).mockImplementation(async (name) => name === 'wrap' ? key : { iv, sealed });
  vi.mocked(db.set).mockRejectedValueOnce(new Error('Quota exceeded'));
  expect(await get('state')).toEqual(words);
  vi.mocked(db.set).mockRejectedValueOnce(new db.Newer());
  await expect(get('state')).rejects.toBeInstanceOf(db.Newer);
  await putMany([['upload', words], ['list', words]]);
  expect(db.setMany).toHaveBeenCalledTimes(1);
  expect(db.setMany).toHaveBeenCalledWith([
    ['upload', expect.objectContaining({ bound: 1 })],
    ['list', expect.objectContaining({ bound: 1 })],
  ]);
});
