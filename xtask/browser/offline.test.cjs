// Production PWA, three clean Chromium profiles (four with --storage), and an isolated local server.
// Run cargo xtask test browser from the repository root after building web/dist.
// Requires Playwright with Chromium. No personal profile or vault is opened.
const { chromium } = require('playwright');
const { spawn, spawnSync, execFileSync } = require('node:child_process');
const { randomBytes } = require('node:crypto');
const { once } = require('node:events');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const net = require('node:net');
const assert = require('node:assert/strict');
const { setTimeout: sleep } = require('node:timers/promises');

const serverBin = process.env.CARNET_TEST_BINARY;
assert.ok(serverBin && path.isAbsolute(serverBin), 'Run cargo xtask test browser to select the built server');
const click = (p, name) => p.getByRole('button', { name, exact: true }).click();
const visible = (p, text) => p.locator('article').getByText(text).first().waitFor();
const synced = (p) => p.locator('footer .status.ok[data-pending="0"]').waitFor({ timeout: 60_000 });
const waiting = (p) => p.locator('footer .status').filter({ hasText: /Waiting to send/ }).waitFor();
const offline = (p, value) => p.context().setOffline(value);

async function dropMeetings(page, count) {
  await offline(page, true);
  await page.evaluate((count) => {
    const files = new DataTransfer();
    for (let i = 0; i < count; i++) {
      const title = 'Project meeting ' + String(i).padStart(4, '0');
      const body = 'Check the train times and confirm the delivery. '.repeat(20);
      const text = '# ' + title + '\n\n' + body + '\n\n- [ ] Contact branch ' + i + '\n- [x] File receipts\n';
      files.items.add(new File([text], title + '.md', { type: 'text/markdown' }));
    }
    window.tasks = [];
    new PerformanceObserver((list) => {
      for (const e of list.getEntries()) window.tasks.push(Math.round(e.duration));
    }).observe({ type: 'longtask' });
    window.started = performance.now();
    window.dispatchEvent(new DragEvent('drop', { dataTransfer: files }));
  }, count);
  await visible(page, 'Project meeting 0000');
  const timing = await page.evaluate(() => ({
    importMs: Math.round(performance.now() - window.started), longTasksMs: window.tasks,
  }));
  // Deliberately don't wait for the periodic save after import.
  const start = performance.now();
  await page.reload();
  await visible(page, 'Project meeting 0000');
  console.log({ count, ...timing, offlineReloadMs: Math.round(performance.now() - start) });
  await waiting(page);
}

async function run() {
  const probe = net.createServer().listen(0, '127.0.0.1');
  await once(probe, 'listening');
  const address = '127.0.0.1:' + probe.address().port;
  probe.close();
  await once(probe, 'close');
  const url = 'http://' + address;
  const env = { PATH: process.env.PATH };
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'carnet-offline-'));
  const storage = process.env.CARNET_TEST_STORAGE === '1' && require('./storage.cjs')(root, serverBin, url);
  const data = path.join(root, 'data');
  let server, browser;
  const errors = [];
  async function join(type, code) {
    const context = await browser.newContext({ viewport: { width: 1160, height: 820 } });
    const page = await context.newPage();
    page.on('pageerror', (e) => errors.push(e.message));
    await page.goto(url + '/#' + type + '=' + code);
    await click(page, 'Connect');
    await synced(page);
    await page.waitForFunction(() => !!navigator.serviceWorker.controller);
    return page;
  }
  async function startServer(folder, serviceEnv = env) {
    server = spawn(serverBin, ['--listen', address, '--data', folder, '--web', 'web/dist'],
      { env: serviceEnv, stdio: ['ignore', 'ignore', 'inherit'] });
    for (let i = 0; i < 100; i++) {
      if (server.exitCode !== null) throw new Error('Local Carnet server stopped');
      if (await fetch(url).then((res) => res.ok, () => false)) return;
      await sleep(50);
    }
    throw new Error('Local server did not start');
  }
  try {
    const code = execFileSync(serverBin, ['invite', '--data', data], { env, encoding: 'utf8' }).trim();
    await startServer(data);
    browser = await chromium.launch({ executablePath: process.env.CHROMIUM });
    let a = await join('invite', code);
    // This profile stays disconnected until only the backup is online.
    await click(a, 'Settings');
    await click(a, 'Show a code');
    const recovery = await join('pair', await a.getByLabel('Pairing code', { exact: true }).innerText());
    await offline(recovery, true);
    await recovery.locator('footer .status').filter({ hasText: /Offline/ }).waitFor();
    // An older worker cached both the host's landing page and the editor
    // under /. This HTML may also name asset hashes from a previous build.
    await recovery.evaluate(async () => {
      const old = await caches.open('carnet-page');
      await old.put('/', new Response('<h1>Hosted landing page</h1>', {
        headers: { 'Content-Type': 'text/html' },
      }));
    });
    await recovery.goto(url + '/index.html');
    assert.equal(await recovery.getByText('Hosted landing page').count(), 0,
      'Offline navigation served an unrelated page from a previous worker');
    await recovery.locator('footer .status').filter({ hasText: /Offline/ }).waitFor();
    await click(a, 'New note');
    await a.locator('.cm-content').first().waitFor();
    await a.keyboard.insertText('Train to Exeter');
    await a.keyboard.press('Enter');
    await a.keyboard.insertText('Platform two');
    await click(a, 'Done');
    await visible(a, 'Platform two');
    const note = a.url();
    await click(a, 'Settings');
    await click(a, 'Show a code');
    const b = await join('pair', await a.getByLabel('Pairing code', { exact: true }).innerText());
    await b.getByText('Train to Exeter', { exact: true }).first().waitFor();
    for (const p of [a, b]) {
      await p.goto(note);
      await visible(p, 'Platform two');
      await offline(p, true);
      await click(p, 'Edit');
      await p.locator('.cm-content').first().waitFor();
    }
    const profile = a.context();
    const tab = async () => {
      const p = await profile.newPage();
      p.on('pageerror', (e) => errors.push(e.message));
      await p.goto(note);
      await visible(p, /Platform two/);
      return p;
    };
    const sibling = await tab();
    await click(sibling, 'Edit');
    await sibling.locator('.cm-content').first().waitFor();
    await sibling.keyboard.press('Home');
    await sibling.keyboard.insertText('Departure: ');
    await a.keyboard.insertText(' by the cafe');
    await b.keyboard.press('Enter');
    await b.keyboard.insertText('Save the tickets');
    await Promise.all([a, b, sibling].map(async (p) => {
      await click(p, 'Done');
      await waiting(p);
    }));
    await Promise.all([visible(a, /Departure: /), visible(sibling, /by the cafe/)]);
    await Promise.all([a.close(), sibling.close()]);
    a = await tab();
    const reopened = await a.locator('article').innerText();
    assert.match(reopened, /by the cafe/);
    assert.match(reopened, /Departure: /);
    console.log('Both tabs survived an offline restart.');
    await waiting(a);
    // A renderer crash skips pagehide and the editor's normal flush.
    // Wait only for the small journal transaction, not the full save.
    const crash = async (page, text, atStart) => {
      const cdp = await profile.newCDPSession(page);
      await click(page, 'Edit');
      await page.locator('.cm-content').first().waitFor();
      await page.evaluate(() => {
        const put = IDBObjectStore.prototype.put;
        IDBObjectStore.prototype.put = function (value, key) {
          if (key.startsWith('pending:')) this.transaction.addEventListener('complete', () => { window.journaled = true; });
          if (key === 'state') window.snapshotted = true;
          return put.call(this, value, key);
        };
      });
      if (atStart) await page.keyboard.press('Home');
      await page.keyboard.insertText(text);
      await page.waitForFunction(() => window.journaled);
      assert(!await page.evaluate(() => window.snapshotted));
      const crashed = page.waitForEvent('crash');
      void cdp.send('Page.crash').catch(() => {});
      await crashed;
      await page.close();
    };
    const other = await tab();
    await Promise.all([crash(a, ' — Keep the receipt', false), crash(other, 'Monday. ', true)]);
    const [first, second] = await Promise.all([tab(), tab()]);
    a = first;
    for (const p of [first, second]) {
      await visible(p, /Keep the receipt/);
      await visible(p, /Monday/);
    }
    await second.close();
    console.log('Recovered both journals after simultaneous renderer crashes before autosave.');
    // Let the journal commit, but refuse the larger snapshot. A new
    // page must leave the live draft alone, and freeing storage must
    // be enough to finish the save without typing anything more.
    await click(a, 'Edit');
    await a.locator('.cm-content').first().waitFor();
    await a.evaluate(() => {
      const put = IDBObjectStore.prototype.put;
      window.full = true;
      IDBObjectStore.prototype.put = function (value, key) {
        if (key === 'state' && window.full) throw new DOMException('Disk full', 'QuotaExceededError');
        return put.call(this, value, key);
      };
    });
    await a.keyboard.insertText(' for expenses');
    await click(a, 'Done');
    const warning = a.getByText(/couldn’t save your latest changes/).first();
    await warning.waitFor();
    const observer = await tab();
    assert.doesNotMatch(await observer.locator('article').innerText(), /for expenses/);
    await a.evaluate(() => { window.full = false; });
    await warning.waitFor({ state: 'hidden' });
    await visible(observer, /for expenses/);
    await observer.close();
    console.log('An open draft survived a failed snapshot and synced to another tab after space returned.');
    await offline(b, false);
    await synced(b);
    for (const state of [false, true, false, true, false]) await offline(a, state);
    await visible(b, /for expenses/);
    await visible(a, /Save the tickets/);
    const read = (p) => p.locator('article').innerText();
    const text = await read(a);
    assert.equal(await read(b), text);
    for (const word of ['Platform two', 'by the cafe', 'Save the tickets', 'Departure: ', 'Monday', 'Keep the receipt', 'for expenses']) assert.equal(text.split(word).length, 2);
    console.log('All offline edits converged exactly once after reconnecting.');
    // A confirmation refers to the exact version previewed. Inserting a
    // new history row from another device must not change the target.
    await click(a, 'History');
    const rows = a.locator('.history button.row');
    await rows.nth(1).waitFor({ timeout: 5000 });
    const count = await rows.count();
    assert(count > 1);
    await rows.last().click();
    const preview = a.locator('.history .note');
    const earlier = await preview.innerText();
    await click(a, 'Restore');
    await b.reload();
    await synced(b);
    await click(b, 'Edit');
    await b.locator('.cm-content').first().waitFor();
    await b.keyboard.insertText(' — later correction');
    await click(b, 'Done');
    await rows.nth(count).waitFor({ timeout: 8000 });
    assert.equal(await preview.innerText(), earlier);
    assert.equal(await a.getByText('Yes, restore', { exact: true }).count(), 0);
    await click(a, 'Restore');
    await click(a, 'Yes, restore');
    await visible(a, /Platform two/);
    await visible(b, /Platform two/);
    await b.getByText(/later correction/).first().waitFor({ state: 'hidden' });
    await click(a, 'History');
    await rows.nth(1).click();
    await preview.getByText(/later correction/).first().waitFor();
    await click(a, 'Restore');
    await click(a, 'Yes, restore');
    await visible(b, /later correction/);
    await visible(a, /later correction/);
    console.log('The history preview stayed on the selected version, and the restore could be undone.');

    await click(a, 'Move to Deleted');
    await click(b, 'Delete forever');
    await a.goto(note);
    await click(a, 'Restore');
    await b.getByRole('button', { name: 'Move to Deleted' }).waitFor();
    await click(a, 'Move to Deleted');
    await b.getByRole('region', { name: 'Deleted note' }).waitFor();
    assert.equal(await b.getByText('Yes, delete forever', { exact: true }).count(), 0);
    await click(b, 'Restore');
    await a.goto(note);
    await visible(a, /later correction/);
    console.log('A second trip to Deleted required a fresh confirmation.');
    await dropMeetings(a, 1000);
    const start = performance.now();
    await offline(a, false);
    await b.locator('li[aria-setsize="1001"]').first().waitFor({ timeout: 60_000 });
    await synced(a);
    console.log('All 1,001 notes reached the second device in', Math.round(performance.now() - start), 'ms');
    const receipt = Buffer.from(Array.from({ length: 4097 }, (_, i) => i % 251));
    const invoice = Buffer.alloc(131073, 71);
    await a.evaluate(({ bytes, invoice }) => {
      const files = new DataTransfer();
      files.items.add(new File(['# Expense sheet\n\n[Download receipt](receipt.dat)\n\n[Download invoice](invoice.dat)'], 'Expense sheet.md'));
      files.items.add(new File([new Uint8Array(bytes)], 'receipt.dat'));
      files.items.add(new File([new Uint8Array(invoice)], 'invoice.dat'));
      window.dispatchEvent(new DragEvent('drop', { dataTransfer: files }));
    }, { bytes: [...receipt], invoice: [...invoice] });
    await visible(a, /Download receipt/);
    const sheet = a.url();
    const checkFile = async (p) => {
      await p.goto(sheet);
      await visible(p, /Download receipt/);
      for (const [label, bytes] of [['Download receipt', receipt], ['Download invoice', invoice]]) {
        const received = p.waitForEvent('download', { timeout: 10000 });
        await p.locator('article a').filter({ hasText: label }).first().click();
        const download = await received;
        assert(fs.readFileSync(await download.path()).equals(bytes), label + ' bytes changed');
      }
    };
    // Pinning changes the same vault document as the file map. Seeing
    // this later change on B confirms it also has the attachment names.
    const waitForFiles = async (address) => {
      await synced(a);
      await click(a, 'Pin to top');
      await b.goto(address);
      await b.locator('article button[title="Unpin"]').waitFor();
      await click(a, 'Unpin');
    };
    await waitForFiles(sheet);
    await checkFile(b);
    const backup = path.join(root, 'backup');
    execFileSync(serverBin, ['backup', backup, '--data', data], { env });
    if (storage) await Promise.all([offline(a, true), offline(b, true)]);
    else await Promise.all([a.context().close(), b.context().close()]);
    if (server.kill()) await once(server, 'exit');
    fs.renameSync(data, path.join(root, 'disconnected'));
    const restored = path.join(root, 'restored');
    fs.cpSync(backup, restored, { recursive: true });
    execFileSync(serverBin, ['verify-backup', backup], { env });
    // Corrupt one sealed byte in the restore, leaving the archive untouched.
    const blobs = path.join(restored, 'blobs');
    const entry = fs.readdirSync(blobs, { recursive: true }).find(name => /^[a-f0-9]{64}$/.test(path.basename(name)));
    assert(entry, 'a real attachment is required');
    const payload = path.join(blobs, entry);
    const changed = fs.readFileSync(payload);
    changed[changed.length - 1] ^= 1;
    fs.writeFileSync(payload, changed);
    const refused = spawnSync(serverBin, ['verify-backup', restored], { env, encoding: 'utf8' });
    assert.equal(refused.status, 1);
    assert.match(refused.stderr, /checksum mismatch/);
    fs.copyFileSync(path.join(backup, 'blobs', entry), payload);
    execFileSync(serverBin, ['verify-backup', restored], { env });
    const newFile = Buffer.alloc(65537, 93);
    let shipment;
    const checkShipment = async (p) => {
      await p.goto(shipment);
      await visible(p, /Packing list/);
      const received = p.waitForEvent('download', { timeout: 10000 });
      await p.locator('article a').filter({ hasText: 'Packing list' }).first().click();
      assert(fs.readFileSync(await (await received).path()).equals(newFile));
    };
    if (storage) {
      const email = 'recovery@example.invalid';
      const password = randomBytes(24).toString('hex');
      await storage.migrate(restored);
      const hosted = path.join(root, 'hosted');
      await startServer(hosted, storage.env());
      await offline(a, false);
      await a.reload();
      await synced(a);
      await a.goto(note);
      await visible(a, /later correction/);
      if (server.kill('SIGKILL')) await once(server, 'exit');
      await click(a, 'Edit');
      await a.locator('.cm-content').first().waitFor();
      await a.keyboard.insertText(' saved during outage');
      await click(a, 'Done');
      await waiting(a);
      // The browser is online, but the server is still down.
      await a.reload();
      await visible(a, /saved during outage/);
      await storage.gatewayOutage(async () => {
        await a.reload();
        await visible(a, /saved during outage/);
      });
      await storage.restart();
      await startServer(hosted, storage.env());
      for (const p of [a, b]) {
        await offline(p, false);
        await p.reload();
        await synced(p);
      }
      await b.goto(note);
      await visible(b, /saved during outage/);
      // Delay only this upload so the note reaches B before its file.
      await a.evaluate((bytes) => {
        const request = window.fetch;
        const held = new Promise(resolve => { window.releaseUpload = resolve; });
        window.fetch = async (...args) => {
          if (args[1]?.method === 'PUT') {
            window.fetch = request;
            await held;
          }
          return request(...args);
        };
        const files = new DataTransfer();
        files.items.add(new File(['# Shipping\n\n[Packing list](packing.dat)'], 'Shipping.md'));
        files.items.add(new File([new Uint8Array(bytes)], 'packing.dat'));
        window.dispatchEvent(new DragEvent('drop', { dataTransfer: files }));
      }, [...newFile]);
      await visible(a, /Packing list/);
      shipment = a.url();
      await waiting(a);
      await b.locator('li[aria-setsize="1003"]').first().waitFor();
      await b.goto(shipment);
      await b.locator('article a').filter({ hasText: 'Packing list' }).first().click();
      await b.getByText(/This attachment isn’t available yet/).first().waitFor();
      assert.equal(b.url(), shipment);
      await a.evaluate(() => window.releaseUpload());
      await waitForFiles(shipment);
      await checkShipment(b);
      console.log('An early attachment click stayed in the note. The completed upload downloaded byte for byte.');
      await click(a, 'Settings');
      await click(a, 'Set one');
      const form = a.locator('form.password');
      await form.getByLabel('Email', { exact: true }).fill(email);
      await form.getByLabel('New password', { exact: true }).fill(password);
      await click(form, 'Save');
      await a.getByText(email, { exact: true }).waitFor();
      await Promise.all([a.context().close(), b.context().close()]);
      if (server.kill()) await once(server, 'exit');
      await storage.restore();
      await startServer(path.join(root, 'final'), storage.env());

      // No pairing state or cached vault. A password record alone cannot
      // sign in without the original server's matching opaque.key.
      const fresh = await browser.newContext({ viewport: { width: 1160, height: 820 } });
      const login = await fresh.newPage();
      login.on('pageerror', (e) => errors.push(e.message));
      await login.goto(url);
      await click(login, 'Email and password');
      await login.getByLabel('Email', { exact: true }).fill(email);
      await login.getByLabel('Password', { exact: true }).fill(password);
      await click(login, 'Sign in');
      await synced(login);
      await login.locator('li[aria-setsize="1003"]').first().waitFor({ timeout: 60_000 });
      await login.goto(note);
      await visible(login, /saved during outage/);
      await checkShipment(login);
      await fresh.close();
      console.log('A new browser signed in with the original password and recovered notes and an attachment.');
    } else {
      await startServer(restored);
    }
    await offline(recovery, false);
    if (storage) await recovery.reload();
    await synced(recovery);
    const total = storage ? 1003 : 1002;
    await recovery.locator('li[aria-setsize="' + total + '"]').first().waitFor({ timeout: 60_000 });
    await recovery.goto(note);
    await visible(recovery, /later correction/);
    if (storage) {
      await visible(recovery, /saved during outage/);
      assert.equal((await read(recovery)).split('saved during outage').length, 2);
    }
    await click(recovery, 'History');
    await recovery.locator('.history button.row').nth(2).waitFor();
    await checkFile(recovery);
    if (storage) await checkShipment(recovery);
    console.log('Restored', total, 'notes, history and the exact bytes of every attachment.');
    assert.deepEqual(errors, []);
  } finally {
    await browser?.close();
    if (server?.kill()) await once(server, 'exit');
    if (storage) storage.cleanup();
    fs.rmSync(root, { recursive: true, force: true });
  }
}

require('node:test')('offline edits and full recovery', run);
