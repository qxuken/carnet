// Optional --storage phase of cargo xtask test browser. Every service, key,
// account and bucket is disposable. No host mounts or cloud credentials.
const { execFileSync, spawn, spawnSync } = require('node:child_process');
const { createHash, randomBytes } = require('node:crypto');
const { once } = require('node:events');
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const assert = require('node:assert/strict');
const { setTimeout: sleep } = require('node:timers/promises');

const checksum = (bytes) => createHash('sha256').update(bytes).digest('hex');
const docker = (...args) => execFileSync('docker', args, { timeout: 60000 }).toString().trim();
const pgImage = 'postgres:17';
const s3Image = 'rustfs/rustfs:latest';

module.exports = function drill(root, bin, origin) {
  const key = randomBytes(12).toString('hex');
  const secret = randomBytes(24).toString('hex');
  const base = { PATH: process.env.PATH, CARNET_S3_ACCESS_KEY: key, CARNET_S3_SECRET_KEY: secret };
  const containers = new Set();
  let pg, s3, bucket, url;
  function launch(port, ...args) {
    const id = docker('run', '-d', '--pull=never', '-p', '127.0.0.1::' + port, ...args);
    assert.match(id, /^[a-f0-9]{64}$/);
    containers.add(id);
    return id;
  }
  function endpoint(id, port) {
    const addr = docker('port', id, String(port));
    assert.match(addr, /^127\.0\.0\.1:\d+$/);
    return addr;
  }
  async function ready() {
    url = 'postgres://postgres:' + secret + '@' + endpoint(pg, 5432) + '/postgres?sslmode=disable';
    bucket = 'http://' + endpoint(s3, 9000) + '/recovery';
    for (let i = 0; i < 100; i++) {
      const probe = spawnSync('docker', ['exec', pg, 'pg_isready', '-h', '127.0.0.1', '-U', 'postgres'], { timeout: 3000 });
      if (probe.status === 0 && await fetch(new URL('/health', bucket)).then(r => r.ok, () => false)) return;
      await sleep(200);
    }
    throw Error('Disposable PostgreSQL or RustFS did not start');
  }
  async function create() {
    pg = launch(5432, '-e', 'POSTGRES_PASSWORD=' + secret, pgImage);
    s3 = launch(9000, '-e', 'RUSTFS_ACCESS_KEY=' + key, '-e', 'RUSTFS_SECRET_KEY=' + secret, s3Image, '/data');
    await ready();
    object('', 'PUT');
    const cors = Buffer.from('<CORSConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><CORSRule>' +
      '<AllowedOrigin>' + origin + '</AllowedOrigin><AllowedMethod>GET</AllowedMethod><AllowedMethod>PUT</AllowedMethod>' +
      '<AllowedHeader>content-type</AllowedHeader></CORSRule></CORSConfiguration>');
    object('?cors', 'PUT', cors);
  }
  function cleanup() {
    for (const id of containers) {
      docker('rm', '-f', '-v', id);
      containers.delete(id);
    }
  }
  function object(suffix, method = 'GET', input) {
    return execFileSync('curl', ['-q', '--noproxy', '*', '--silent', '--show-error', '--fail', '--max-time', '20',
      '--aws-sigv4', 'aws:amz:us-east-1:s3', '-u', key + ':' + secret, '-X', method,
      ...(input ? ['--data-binary', '@-', '-H', 'Content-Type: application/octet-stream',
        '-H', 'Content-MD5: ' + createHash('md5').update(input).digest('base64')] : []), bucket + suffix],
    { input, maxBuffer: 40 * 1024 * 1024 });
  }
  function inventory() {
    // This small fixture has only Carnet-generated ASCII object keys.
    const xml = object('?list-type=2').toString();
    assert.match(xml, /<IsTruncated>false<\/IsTruncated>/);
    const names = [...xml.matchAll(/<Key>([a-z0-9/-]+)<\/Key>/g)].map(m => m[1]).sort();
    assert.equal(names.length, Number(xml.match(/<KeyCount>(\d+)<\/KeyCount>/)[1]));
    return new Map(names.map(name => [name, checksum(object('/' + name))]));
  }
  function sql(text) {
    return execFileSync('docker', ['exec', '-i', pg, 'psql', '-XqAt', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres'],
      { input: text, maxBuffer: 64 * 1024 * 1024 });
  }
  function records() {
    // Include every column and preserve duplicate rows. Physical ordering
    // and pg_dump's random session prologue may vary after restore.
    return checksum(sql(`SELECT format('SELECT %L, row_to_json(t)::text AS r FROM public.%I t ORDER BY r', tablename, tablename)
      FROM pg_tables WHERE schemaname='public' ORDER BY tablename
      \\gexec`));
  }
  const env = () => ({ ...base, CARNET_PASSWORDS: '1', CARNET_POSTGRES: url, CARNET_S3: bucket });
  async function migrate(data) {
    await create();
    const args = ['migrate', '--from', data, '--to-postgres', url, '--to-s3'];
    // Stop the actual migration on an attachment PUT, after PostgreSQL
    // has committed the notes. Forward other requests without changing Host.
    let interrupted = false, child;
    const proxy = http.createServer((req, res) => {
      if (req.method === 'PUT' && /\/[a-f0-9]{64}\?/.test(req.url)) {
        interrupted = true;
        child.kill('SIGKILL');
        return res.destroy();
      }
      const upstream = http.request(new URL(req.url, bucket), { headers: req.headers, method: req.method }, r => {
        res.writeHead(r.statusCode, r.headers);
        r.pipe(res);
      });
      upstream.on('error', () => res.destroy());
      req.pipe(upstream);
    });
    proxy.listen(0, '127.0.0.1');
    await once(proxy, 'listening');
    try {
      const tunnel = 'http://127.0.0.1:' + proxy.address().port + '/recovery';
      child = spawn(bin, [...args, tunnel], { env: base, stdio: ['ignore', 'ignore', 'inherit'], timeout: 60000 });
      const [, signal] = await once(child, 'exit');
      assert(interrupted && signal === 'SIGKILL', 'did not reach an attachment PUT');
    } finally {
      proxy.close();
      proxy.closeAllConnections();
    }
    const blocked = spawnSync(bin, ['--data', path.join(root, 'partial'), '--listen', '127.0.0.1:0'],
      { env: env(), timeout: 5000, encoding: 'utf8' });
    assert.equal(blocked.status, 1, blocked.stderr);
    assert.match(blocked.stderr, /incomplete.*migration/i);
    for (const flags of [[], ['--verify-only']]) {
      execFileSync(bin, [...args, bucket, ...flags], { env: base, stdio: 'inherit', timeout: 60000 });
    }
    console.log('Killed migration during an attachment PUT. Startup refused the partial copy, retry and verification passed.');
  }
  async function restart() {
    const rows = records(), files = inventory();
    docker('kill', pg, s3);
    docker('start', pg, s3);
    await ready();
    assert.equal(records(), rows, 'a row changed in crash recovery');
    assert.deepEqual(inventory(), files);
    console.log('PostgreSQL and RustFS survived an abrupt stop with every row and object intact.');
  }
  async function gatewayOutage(check) {
    let visits = 0;
    const gateway = http.createServer((req, res) => {
      if (req.url === '/') visits++;
      res.writeHead(503).end('Temporarily unavailable');
    });
    gateway.listen(Number(new URL(origin).port), '127.0.0.1');
    await once(gateway, 'listening');
    try {
      await check();
      assert(visits > 0, 'the browser must try the live page before falling back');
    } finally {
      gateway.closeAllConnections();
      gateway.close();
      await once(gateway, 'close');
    }
  }
  async function restore() {
    const rows = records();
    const files = inventory();
    assert(files.has('served') && files.size >= 4);
    const tools = fs.mkdtempSync(path.join(root, 'tools-'));
    function clients(...names) {
      for (const tool of names) {
        fs.writeFileSync(path.join(tools, tool),
          '#!/bin/sh\nexec docker exec -i ' + pg + ' ' + tool + ' -U postgres "$@"\n', { mode: 0o700 });
      }
    }
    clients('psql', 'pg_dump');
    const repo = path.join(root, 'backups');
    const hosted = path.join(root, 'hosted');
    const final = path.join(root, 'final');
    const keys = ['opaque.key', 'links.key'].map(name => [name, checksum(fs.readFileSync(path.join(hosted, name)))]);
    const vaultUser = randomBytes(12).toString('hex'), vaultSecret = randomBytes(24).toString('hex');
    const vault = launch(9000, '-e', 'RUSTFS_ACCESS_KEY=' + vaultUser, '-e', 'RUSTFS_SECRET_KEY=' + vaultSecret, s3Image, '/data');
    const host = 'http://' + endpoint(vault, 9000);
    for (let n = 0; n < 100; n++) {
      if (await fetch(host + '/health').then(r => r.ok, () => false)) break;
      await sleep(200);
    }
    const password = path.join(root, 'routine-password');
    const escrow = path.join(root, 'escrow');
    for (const file of [password, escrow]) {
      fs.writeFileSync(file, randomBytes(32).toString('hex'), { mode: 0o600, flag: 'wx' });
    }
    // The generated PostgreSQL clients call docker exec. Preserve the same
    // local engine as launch() without importing ambient storage credentials.
    const local = { HOME: process.env.HOME, PATH: tools + path.delimiter + base.PATH };
    for (const name of ['DOCKER_HOST', 'DOCKER_CONTEXT', 'DOCKER_CONFIG']) {
      if (process.env[name] !== undefined) local[name] = process.env[name];
    }
    const remote = { ...local, AWS_ACCESS_KEY_ID: vaultUser, AWS_SECRET_ACCESS_KEY: vaultSecret,
      RESTIC_REPOSITORY: 's3:' + host + '/offsite', RESTIC_PASSWORD_FILE: password };
    const target = () => ({ ...local, ...base, PATH: local.PATH, PGDATABASE: 'postgres', CARNET_S3: bucket });
    const command = (action, ...args) => ['backup', action, repo, ...args];
    function cli(settings, ...args) {
      execFileSync(process.env.CARNET_XTASK, command(...args), { env: settings, stdio: 'inherit', timeout: 180000 });
    }
    // Enroll an independent recovery password before the first capture.
    // Only file paths reach Restic. Keep setup diagnostics out of CI logs.
    for (const args of [['init'], ['key', 'add', '--new-password-file', escrow]]) {
      const setup = spawnSync('restic', args, { env: remote, stdio: 'ignore', timeout: 60000 });
      assert.equal(setup.status, 0, 'Restic ' + args[0] + ' setup failed');
    }
    cli({ ...remote, ...target() }, 'capture', '--offsite', '--server-data', hosted);
    // The archive operator has only public recipients. No live or Restic
    // credentials are passed to the immutable copy or its recovery job.
    const lockedUser = randomBytes(12).toString('hex'), lockedSecret = randomBytes(24).toString('hex');
    const locked = launch(9000, '-e', 'RUSTFS_ACCESS_KEY=' + lockedUser,
      '-e', 'RUSTFS_SECRET_KEY=' + lockedSecret, s3Image, '/data');
    const lockedHost = 'http://' + endpoint(locked, 9000);
    for (let n = 0; n < 100; n++) {
      if (await fetch(lockedHost + '/health').then(r => r.ok, () => false)) break;
      await sleep(200);
    }
    const cold = { ...local, CARNET_VAULT_ACCESS_KEY: lockedUser,
      CARNET_VAULT_SECRET_KEY: lockedSecret, CARNET_VAULT_S3: lockedHost + '/locked' };
    const rule = '<ObjectLockConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">' +
      '<ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule><DefaultRetention><Mode>COMPLIANCE</Mode>' +
      '<Days>90</Days></DefaultRetention></Rule></ObjectLockConfiguration>';
    for (const suffix of ['', '?object-lock']) {
      const put = spawnSync('curl', ['-qfsS', '--noproxy', '*', '--max-time', '20', '--aws-sigv4',
        'aws:amz:us-east-1:s3', '-u', lockedUser + ':' + lockedSecret, '-X', 'PUT', '-H',
        ...(suffix ? ['Content-MD5: ' + createHash('md5').update(rule).digest('base64'), '--data-binary', '@-']
          : ['x-amz-bucket-object-lock-enabled: true']), cold.CARNET_VAULT_S3 + suffix],
      { input: suffix ? rule : '' });
      assert.equal(put.status, 0, 'Cannot set up disposable object lock');
    }
    const receipt = path.join(root, 'receipt.json'), recipients = path.join(root, 'public.txt');
    const identities = ['first', 'second'].map(name => path.join(root, name + '.agekey'));
    for (const identity of identities) {
      execFileSync('age-keygen', ['-o', identity], { stdio: 'ignore' });
      fs.appendFileSync(recipients, execFileSync('age-keygen', ['-y', identity]));
    }
    const trusted = JSON.parse(fs.readFileSync(path.join(repo, 'last-good')));
    cli(cold, 'seal', '--receipt', receipt, '--recipients', recipients, '--days', '60');
    // Lose the original host, its database, bucket, and every local copy.
    for (const id of [pg, s3]) {
      docker('rm', '-f', '-v', id);
      containers.delete(id);
    }
    for (const name of ['backups', 'hosted', 'disconnected', 'restored', 'backup']) {
      fs.rmSync(path.join(root, name), { recursive: true, force: true });
    }
    fs.unlinkSync(password);
    cli({ ...remote, RESTIC_PASSWORD_FILE: escrow }, 'recover');
    console.log('Recovered using the independent Restic credential after losing the routine password.');
    // Lose Restic itself, the recovery staging copy and one custodian.
    docker('rm', '-f', '-v', vault);
    containers.delete(vault);
    fs.rmSync(repo, { recursive: true, force: true });
    for (const file of [identities[0], recipients, escrow]) fs.unlinkSync(file);
    cli(cold, 'unseal', '--receipt', receipt, '--identity', identities[1], '--expect-manifest', trusted.sha256);
    assert.deepEqual(JSON.parse(fs.readFileSync(path.join(repo, 'last-good'))), trusted);
    console.log('Recovered the pinned immutable generation without Restic or the first identity.');
    const dir = path.join(repo, JSON.parse(fs.readFileSync(path.join(repo, 'last-good'))).generation);
    const dump = path.join(dir, 'postgres.dump');
    await create();
    clients('psql', 'pg_restore');
    const archive = fs.readFileSync(dump);
    const restoreArgs = ['exec', '-i', pg, 'pg_restore', '-U', 'postgres', '--single-transaction', '--exit-on-error', '-d', 'postgres'];
    const truncated = spawnSync('docker', restoreArgs, { input: archive.subarray(0, Math.floor(archive.length * 0.8)) });
    assert.equal(truncated.status, 1);
    assert.equal(sql("SELECT count(*) FROM pg_tables WHERE schemaname='public'").toString().trim(), '0');
    cli(target(), 'restore', '--server-data', final, '--expect-manifest', trusted.sha256);
    for (const [name, sum] of keys) assert.equal(checksum(fs.readFileSync(path.join(final, name))), sum);
    const repeat = spawnSync(process.env.CARNET_XTASK, command('restore', '--server-data', path.join(root, 'again')),
      { env: target(), encoding: 'utf8', timeout: 30000 });
    assert.equal(repeat.status, 1, repeat.stderr);
    assert.match(repeat.stderr, /empty PostgreSQL/);
    assert.equal(records(), rows, 'a PostgreSQL row changed');
    assert.deepEqual(inventory(), files);
    console.log('Recovered server keys from encrypted off-site storage. Truncated pg_restore rolled back. Every row and all', files.size, 'S3 objects matched on fresh services.');
  }
  return { migrate, restart, gatewayOutage, restore, env, cleanup };
};
