# carnet-server

The sync server for [Carnet](../../README.md). It orders, stores and passes on the sealed records of your notes, and never holds a key that opens them: a copy of its data shows only noise and public keys. (The one key it does keep signs its short-lived links to files.) It also serves Carnet's web app.

It is one binary, with SQLite and a folder of files: nothing else to run. [docs/SYNC.md](../../docs/SYNC.md) describes the design, and its §7 what a server can and cannot see.

## Run it

The released images are on Docker Hub as `qxuken/carnet-server` and on GitHub's registry as `ghcr.io/qxuken/carnet-server`, for amd64 and arm64. Each release is tagged with its version (`0.1.1`), its minor version (`0.1`) and `latest`. Between releases, `ghcr.io/qxuken/carnet-server:main` is the server as `main` stands, for amd64 only: the newest, and the least tried.

```bash
docker run -d --name carnet -v carnet:/data -p 8080:8080 -e CARNET_ORIGIN=https://notes.example.com qxuken/carnet-server
```

Or with Docker Compose:

```yaml
services:
  carnet:
    image: qxuken/carnet-server:latest
    restart: unless-stopped
    ports:
      - "127.0.0.1:8080:8080"   # a proxy in front does TLS (below)
    environment:
      CARNET_ORIGIN: https://notes.example.com
      CARNET_TRUSTED_PROXY: 172.16.0.0/12
    volumes:
      - carnet:/data
volumes:
  carnet:
```

The image runs as an unprivileged user, keeps everything in the `/data` volume, listens on port 8080, serves the web app at `/`, and checks its own health (so `docker ps` says `healthy`).

**A folder of your own as `/data`** (a bind mount, as on Unraid or Synology, rather than a Docker volume): the server runs as uid 10001 and keeps its data folder its own alone, so the folder must be that user's, or the server must run as the folder's owner. Either give it the folder:

```bash
chown -R 10001:10001 /path/to/carnet-data
```

or run it as the folder's owner (on Unraid, `--user 99:100` in the template's Extra Parameters). Otherwise it stops at the start and says so.

On a start with no accounts, it prints an invite code for the first account, the owner's:

```
carnet-server: no accounts yet. Invite code for the first account (owner):
    K7QF-2M9D-XW4H-P3TA   (single use, good for 1 day: if it has run out, restart the server for a new one)
```

`docker logs carnet` shows it. It prints a new one on every start until an account exists, and each is good for a day, so a code left in an old log lets no one in: if it has run out, restart the server (`docker restart carnet`) and use the new one. The app says so too when it's given one run out. Once the first account is made, the others are good no more. Type the server's address and this code in Carnet's **Settings → Sync** to make the account.

### Building it yourself

The container, from the repository's root:

```bash
docker build -f packaging/server/Dockerfile -t carnet-server .
```

Or the binary, with [Rust](https://rustup.rs):

```bash
cargo run --release -p carnet-server -- --data ./data --listen 127.0.0.1:8080 --origin https://notes.example.com
```

A binary built this way doesn't include the web app; [The web app](#the-web-app) below says how to build and serve it.

### Options

| flag | variable | default | |
|---|---|---|---|
| `--data DIR` | `CARNET_DATA` | `./data` | where the databases are kept; the container's is `/data` |
| `--listen ADDR` | `CARNET_LISTEN` | `127.0.0.1:8080` | the container's is `0.0.0.0:8080` |
| `--origin URL` | `CARNET_ORIGIN` | `http://` + the listen address | the URL devices use to reach it |
| `--web DIR` | `CARNET_WEB` | none | the web app's build (`web/dist`), served at `/`; the container has it |
| `--metrics ADDR` | `CARNET_METRICS` | none | serve `/metrics` there, a listener of its own (see below) |
| `--trusted-proxy LIST` | `CARNET_TRUSTED_PROXY` | none | the proxies in front (`127.0.0.1`, `172.16.0.0/12`), comma separated, whose word on who a request is from is taken (see below) |
| `--client-header cf\|xff` | `CARNET_CLIENT_HEADER` | `xff` | the header they say it in: `xff`, `X-Forwarded-For` (nginx, Caddy); `cf`, `CF-Connecting-IP`, only when Cloudflare is the proxy named (see below) |
| `--tls-cert FILE`, `--tls-key FILE` | `CARNET_TLS_CERT`, `CARNET_TLS_KEY` | none | TLS on the listener itself, with this certificate (PEM, its chain) and key, when nothing in front ends it (see below) |
| `--tls-client-ca FILE` | `CARNET_TLS_CLIENT_CA` | none | with TLS, only clients showing a certificate this CA signed (Cloudflare's Authenticated Origin Pulls) |
| `--passwords` | `CARNET_PASSWORDS=1` | off | let devices set an email and password, and sign in with them (OPAQUE: the password never reaches the server). Off, codes and the recovery words are the ways in |
| `--compact-after N` | `CARNET_COMPACT_AFTER` | `200` | a note kept as this many records is asked to be compacted into one |
| `--keep-untracked-files` | `CARNET_KEEP_UNTRACKED_FILES=1` | off | start with no accounts beside files of accounts this server has no record of (see [Restoring](#restoring)); the files are kept, unused. The old names, `--keep-untracked-pictures` and `CARNET_KEEP_UNTRACKED_PICTURES=1`, still work |

`carnet-server --help` lists them all, with the commands below.

**The origin matters.** A device signs its login for the server's address, so a server that isn't the one it meant can't pass the login on. Behind a proxy, set the public `https://…` address. A device whose address differs is turned away.

## The web app

Open the server's address in a browser and type a pairing code, or scan the QR code the app shows beside it with a phone's camera: the browser becomes one of your devices. It reads, searches and edits your notes, ticks their checkboxes, shows a note's history, lists and removes devices, and keeps working offline (install it from the browser's menu, or Share → Add to Home Screen on an iPhone). It decrypts in the browser, like the app. The container serves it. To build it yourself, with Node, the `brotli` command, Rust's `wasm32-unknown-unknown` target and `wasm-bindgen-cli` 0.2.129:

```bash
cd web && npm ci && npm run build
```

```bash
cargo run --release -p carnet-server -- --web web/dist
```

## What it keeps

```
data/carnet.db                the directory: accounts, invites
data/accounts/<account>.db    one account's devices and sealed records
data/blobs/<account>/<id>     one account's files, sealed, one apiece
data/blobs/<account>/<id>.drop  a file no note shows: when it was said (gone 30 days on)
data/blobs/gone/<account>     an account removed: when (its files, and any put after, go)
data/spool/                   files coming in, until whole (emptied on start)
data/links.key                what signs the links to files (never leaves)
data/opaque.key               with --passwords: the server's OPAQUE key (never leaves; keep it in backups)
```

Accounts never meet, so neither do their files. A query in one account's database can't reach another's. One account's writes never wait on another's. Deleting an account deletes its file, and moving one copies its file.

All of it is readable by the server's own user alone: the folders `700`, the files `600`. A data folder from an older server that others could read is closed when it starts, and the log says so once.

## Invites, pairing, recovery

An invite makes a new account, a person with their own notes. Adding a device to an account is pairing, done from a device that's already in: it shows a code like `47-381095`, and the new device types it. The server relays the two sides' messages, and can't read or change what passes between them. When no device is left, the account's 12-word recovery code lets a new one in.

The first account is the owner's: its devices make more invites, in Settings → Sync (or Settings in the browser) → **Invite someone**. The owner sees the invites not used yet, and can take one back, and sees the other accounts, and can remove one with everything it keeps here. From the shell, for an owner who has lost every device:

```bash
carnet-server invite --data ./data
```

```bash
docker exec carnet carnet-server invite
```

Each is single-use and good for a week (`carnet-server invite` with no account yet makes the owner's, good for a day, as the one printed at the start). One run out is said so when it's used, in the app too. Only its hash is kept: an invite made in the app never reaches the server at all, only its hash does. The app keeps the code in the account's own end-to-end-encrypted vault, so the owner's devices can show it again; the server can't read it there.

## TLS: a proxy in front

The server speaks plain HTTP; the proxy does TLS. The sync socket is `/v1/sync`, a WebSocket.

**nginx + certbot:**

```nginx
server {
    server_name notes.example.com;
    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header CF-Connecting-IP "";  # a client's own, not passed on
        proxy_read_timeout 120s;
        client_max_body_size 40m;  # a file, put at its link
    }
    listen 443 ssl; # managed by certbot
}
```

**Cloudflare:** a proxied DNS record to the server, or a Tunnel (`cloudflared tunnel --url http://localhost:8080`) for a machine with no open port. Cloudflare ends TLS, which is harmless here: all it sees is sealed records. It caps WebSocket messages, and the server's frames stay under 1 MiB; a file, at most 32 MiB, is well under its upload limit.

**Caddy:**

```
notes.example.com {
    reverse_proxy 127.0.0.1:8080 {
        header_up -CF-Connecting-IP  # a client's own, not passed on
    }
}
```

**Cloudflare proxied, with an Origin certificate.** With the DNS record proxied by Cloudflare (the orange cloud) to the server's own address and nothing else on the machine, the server can end TLS itself: Cloudflare connects to it over HTTPS, checking a certificate from Cloudflare's Origin CA (SSL/TLS → Origin Server → Create certificate), and the encryption mode set to **Full (strict)**.

```bash
carnet-server --listen 0.0.0.0:443 --origin https://notes.example.com \
    --tls-cert origin.pem --tls-key origin.key \
    --tls-client-ca origin-pull-ca.pem \
    --trusted-proxy 173.245.48.0/20,103.21.244.0/22,… --client-header cf
```

- **Only Cloudflare.** Turn on Authenticated Origin Pulls (SSL/TLS → Origin Server), and give the server Cloudflare's origin-pull CA (`--tls-client-ca`, [from Cloudflare's docs](https://developers.cloudflare.com/ssl/origin-configuration/authenticated-origin-pull/set-up/zone-level/)): Cloudflare then shows a certificate that CA signed on every connection, and the server refuses a connection that shows none, or another's, in the handshake, before any of it is read. So nobody reaches it by its address around Cloudflare, and with a firewall open to Cloudflare's addresses alone, nobody gets that far either.
- **Who a request is for**: Cloudflare's addresses (https://www.cloudflare.com/ips/) as the proxies named, and `--client-header cf`.
- **WebSockets** on in Cloudflare's Network settings (they are by default), for `/v1/sync`.
- **Health.** The public listener asks every client for Cloudflare's certificate, so a check on the machine can't ask it there: `/v1/health` is answered on the metrics address too, in plain HTTP, and `carnet-server health` asks it there when TLS is on (`--metrics` needed).

It speaks HTTP/1.1 (ALPN `http/1.1`), as without TLS; each connection's handshake has the same 30 seconds as a request's head. rustls with ring, as the rest of Carnet's TLS: no OpenSSL. The certificate is read at start: restart the server after replacing it (an Origin certificate lasts up to 15 years).

**Tell it which proxy is yours.** The server limits how much one address (an IPv6 address's whole /64) may ask of it: sockets opened (30 at once, then one every 2 seconds, at most 64 open), and tries that guess at something or cost it work (a login that fails, an invite used, a pairing joined, a recovery: 10 at once, then one every 6 seconds). A login that succeeds is never counted, so your own devices are never shut out. Behind a proxy, every request comes from the proxy's address, so name it, and the server counts by the address it says each request is for: `X-Forwarded-For`, read from the right past the proxies named. It believes it from the proxies named, and nobody else:

```bash
carnet-server --trusted-proxy 127.0.0.1          # nginx or Caddy on the same machine
carnet-server --trusted-proxy 172.16.0.0/12      # a proxy in another container
```

Straight behind Cloudflare (a Tunnel, or Cloudflare's own addresses as the proxies named), say so, and the server reads Cloudflare's `CF-Connecting-IP` instead, and only it:

```bash
carnet-server --trusted-proxy 127.0.0.1 --client-header cf   # cloudflared on the same machine
```

Only then: nginx and Caddy pass on whatever `CF-Connecting-IP` a client sends, so behind them it would let one machine be any address it likes. The examples above drop it anyway.

One machine with many addresses (IPv6 hands out whole networks) can still ask as many of them: each limit keeps 100,000 addresses at most, and while it's full of ones still counting, a new address is refused as if over its limit, and the ones it knows keep theirs.

A socket past the limit is refused with `429`; a try past it, with "too many tries from this address". `carnet_limited_total` in `/metrics` counts both.

Password sign-ins (with `--passwords`) are also counted by the email they name, from whatever address: twenty, then one every three minutes. So guessing at one password goes no faster from many addresses, and someone spending an email's tries keeps its owner out of password sign-in for a few minutes at a time, never for good; the account's devices, already in, don't notice. Past it: "too many sign-ins with this email lately". An email no password signs in as isn't counted.

**Time limits.** A request's headers must come within 30 seconds, and a connection idle between requests is closed after as long. A request is answered within 30 seconds or gets `408`; a file's upload or download by its link has 10 minutes. A socket, once open, keeps its own limits (30 seconds to sign in, 5 minutes with nothing heard). So a proxy's own timeouts can be generous (`proxy_read_timeout` above).

**Only its own pages open a socket.** A browser says which page opens a socket (`Origin`), and the server refuses one from another site's page (`403`): the web app is at `--origin`, and the apps send none. So set `--origin` to the address the browser shows. On your own machine (`--origin http://127.0.0.1:…`), a page at `localhost` on any port is taken too, as for the web app's development server.

## Is it well?

`GET /v1/health` answers `200 {"ok":true}` while the server's hub does, and `503` if it doesn't within five seconds: for an uptime monitor, or a load balancer. The container checks it itself (`HEALTHCHECK`, so `docker ps` says `healthy`), through `carnet-server health`, which asks the server on this machine and exits 0 or 1. The metrics address answers `/v1/health` too, and with TLS on, `health` asks it there.

For more, give it a metrics address. `/metrics` is served there in Prometheus' text format, on a listener of its own, so it stays off the public address: keep it on `127.0.0.1`, or a private network, and point Prometheus (or Grafana Alloy, or anything that reads the format) at it.

```bash
carnet-server --data ./data --metrics 127.0.0.1:9090
```

```bash
docker run -d --name carnet -v carnet:/data -p 8080:8080 -p 127.0.0.1:9090:9090 -e CARNET_METRICS=0.0.0.0:9090 qxuken/carnet-server
```

They're counts, never what anything held: the server has nothing else to give.

| | |
|---|---|
| `carnet_storage_failures_total` | writes to the databases that failed: the one to alert on (a full disk, a broken file) |
| `carnet_limited_total{what}` | sockets refused (`sockets`) and sockets turned away (`tries`) for asking too much from one address |
| `carnet_sockets_closed_total{reason}` | sockets the server closed for its limits: too much waiting for one that isn't reading (`budget`), too long to sign in (`login_timeout`), nothing heard for 5 minutes (`idle`) |
| `carnet_hub_queue_seconds` | how long the scrape waited for the hub, which takes every socket's frames in turn: its lag |
| `carnet_hub_handle_seconds` | a histogram of how long the hub took over each frame |
| `carnet_sockets`, `carnet_sockets_logged_in` | sockets open, and of them devices logged in |
| `carnet_sockets_by_protocol{protocol}` | devices logged in, by the protocol their app speaks: whether an old one can be let go (docs/SYNC.md §14) |
| `carnet_sockets_by_app{app,version}`, `carnet_logins_by_app_total{app,version}` | devices logged in now, and logins since start, by the app (`desktop-macos`, `web`, `web-installed`…) and its version, as the app says in its address; 64 of them at most, the rest `app="other"` |
| `carnet_logins_total{result}`, `carnet_denied_total` | logins let in or refused, and sockets turned away for any reason |
| `carnet_enrollments_total{result}` | invites redeemed or refused |
| `carnet_records_total`, `carnet_record_bytes_total`, `carnet_batches_refused_total` | sealed records kept, and batches refused |
| `carnet_blobs_total`, `carnet_blob_bytes_total` | sealed files kept |
| `carnet_blob_links_total`, `carnet_blob_requests_total{way}` | links given to put or fetch a file, and files fetched and put by them |
| `carnet_blobs_dropped_total{step}` | files no note shows any more: `marked` when a device says so, `gone` 30 days on |
| `carnet_snapshots_total` | notes compacted into one record |
| `carnet_frames_received_total`, `carnet_frames_sent_total`, `carnet_received_bytes_total`, `carnet_sent_bytes_total` | traffic |
| `carnet_accounts`, `carnet_data_bytes` | accounts, and what the databases take on disk |
| `carnet_pairings_open`, `carnet_pairings_total`, `carnet_recoveries_total` | pairings |
| `carnet_build_info{version}`, `process_start_time_seconds` | the version, and when it started |

The disk's free space isn't among them: the machine's own exporter (`node_exporter`) has it.

A Grafana dashboard for them, alert rules, and Prometheus and Alloy (the server's lines to Loki) set up to feed them are in [`packaging/monitoring`](../../packaging/monitoring/README.md), step by step for a home server.

## Backup

```bash
carnet-server backup ./carnet-backup --data ./data
carnet-server verify-backup ./carnet-backup
```

Choose an existing SQLite data folder and a new or empty destination outside it. The command copies the catalog, each account database and the local files. It can run while serving. Each database has its own consistent snapshot (`VACUUM INTO`). Stop the server first if the records and files must all reflect the same instant.

The backup command runs SQLite's `quick_check`, checks the catalog against the account files, records SHA-256 checksums in `backup-checks/` and reads back every copied file before reporting success. Both backup and verification check the tables and columns required by each database's schema version. From schema 4 onward they check that records set aside during compaction have a corresponding snapshot or a newer permanent one. For schema 9 they also check the sequence, room counters and counter trigger definitions. Local attachments saved by this version have a checksum beside them. A changed attachment or a checksum whose attachment is missing stops verification.

A failed or interrupted copy can leave an `INCOMPLETE-BACKUP` marker. Carnet refuses to start, migrate or back up a marked folder. Keep your last good backup and retry in a fresh destination. Never remove the marker to force a restore.

**Run `verify-backup` again after moving the backup and before restoring it.** It works without the original server, makes no changes and exits with a nonzero status if verification fails. Include it in your backup job before retiring any older copy. Keep the entire backup together. Opening a verified working copy as live SQLite data renames `backup-checks/` to `restored-checks/` so normal edits are allowed. Always keep the untouched archive separately.

The checks detect accidental changes relative to the saved bytes. They cannot prove a legacy source was complete, recover an attachment lost along with its checksum, or detect every previous error inside encrypted notes. Older backups without a manifest can still be opened, but `verify-backup` refuses to certify them. An archive with its entire checks directory missing can look like older data. Test recovery on a separate copy and compare important notes and files with another device.

Keep the backup private. Carnet creates folders with mode `0700` and files with mode `0600`. Notes and files are sealed, but account details, usage and sign-in email addresses are sensitive too.

The keys are not copied. The link key doesn't matter: a restored server makes a new one, and links last minutes anyway. But with `--passwords`, every password depends on `data/opaque.key`: copy it beside the backup yourself, and keep that copy as safe as the server.

With a bucket (`--s3`), the command copies and verifies the databases only. Configure the matching restored bucket before starting. See [PostgreSQL and S3 recovery](#postgresql-and-s3-recovery-drill) for separate object verification.

With Docker, back up inside the container and copy the result out:

```bash
docker exec carnet carnet-server backup /tmp/carnet-backup
docker cp carnet:/tmp/carnet-backup ./carnet-backup
carnet-server verify-backup ./carnet-backup
docker exec carnet rm -rf /tmp/carnet-backup
```

### Restoring

Test a working copy in isolation first, including a separate copy of any bucket. With a paired client, check past versions and open attachments that the client hasn't cached. SQLite checks alone can't verify the contents of sealed files.

Stop the server and preserve the current data separately. Restore the full copy where `--data` points (or restore the Postgres database and its files). With passwords enabled, put the matching `opaque.key` back before starting. Keep the original backup untouched.

The hourly sweep starts when the server starts. It deletes files a device dropped at least 30 days ago and those of accounts removed on this server. The server records removals beside the files (`blobs/gone/<account>`, or `gone/<account>` in the bucket) so it can clean up later uploads too. Restoring records from before some accounts were made leaves those accounts' files in place. Their devices can't sign in to the restored server, and those files stay until removed by hand.

A server with **no accounts** (a new data folder, an empty database) beside files of accounts it has no record of won't start: the records were likely not put back, and a new first account would be made beside another server's files. It says so and stops, before making anything:

```text
carnet-server: The bucket holds files of 12 accounts, and there are no accounts here: their records are missing. Put the records back first (the data folder, or the Postgres database, from a backup), or start on another bucket (or another folder in it). To start anyway, with those files kept and unused, give --keep-untracked-files (CARNET_KEEP_UNTRACKED_FILES=1)
```

Put the records back, or point it at another bucket (or folder of one), or another data folder. `--keep-untracked-files` starts it anyway: nothing is deleted, the files stay there unused, and the flag matters no more once an account is made.

## Upgrading

Back up, then start the new version on the same data: `docker pull qxuken/carnet-server` and recreate the container, or replace the binary and restart it. A newer server brings an older data folder (or Postgres database) up to date on its first start; an older server refuses data a newer one has written, so going back means restoring the backup.

Carnet 0.1.0 took a file for one of a removed account whenever the records didn't have its account, and deleted it: started on records older than its files, it deleted the newer accounts' files. Later servers delete only those of accounts they removed themselves (see [Restoring](#restoring)). Don't restore older records under 0.1.0 beside newer files: upgrade first. Files put by a link after their account was removed under 0.1.0 aren't recorded so, and are kept.

Devices keep what they write while the server is down and send it once it answers again. Apps and servers of different versions tell each other which protocol they speak, and `GET /v1/info` says which apps a server still takes ([docs/SYNC.md](../../docs/SYNC.md) §14).

## Postgres and a bucket, for a big server

A server of one's own needs neither: SQLite and files carry thousands of accounts on one machine. Past that, the server can keep its records in Postgres and its files in an S3-compatible bucket (AWS S3, Cloudflare R2, Hetzner, MinIO). Both are built in only when asked, and the released images are built without them:

```bash
cargo build --release -p carnet-server --features postgres,s3
```

| flag | variable | |
|---|---|---|
| `--postgres URL` | `CARNET_POSTGRES` | the records in Postgres: `postgres://user:password@host/db`. Add `?sslmode=require` for a database elsewhere (TLS with the web's roots); `sslmode=disable` for one on the same machine or a private network |
| `--s3 URL` | `CARNET_S3` | the files in a bucket: `https://host/bucket`, or `https://host/bucket/folder` to keep to a folder of it |
| `--s3-region R` | `CARNET_S3_REGION` | the bucket's region (`us-east-1` by default; R2's is `auto`) |
| `--s3-virtual-host` | `CARNET_S3_VIRTUAL_HOST=1` | the bucket as the host's first name (`bucket.host`), not the path's |
| `--s3-ca FILE` | `CARNET_S3_CA` | the CA (PEM) the bucket's certificate is signed by, trusted for the server's own calls to it instead of the web's roots: a bucket of one's own with a private CA (devices must trust it too) |
| | `CARNET_S3_ACCESS_KEY`, `CARNET_S3_SECRET_KEY` | the bucket's keys (or AWS's own `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`): only from the environment, never a flag |

- **Postgres.** Every account in one schema, each row naming its account, gone with it. The tables are made on the first start and brought up to date on later ones; a database from a newer server is refused. The server keeps one connection, and makes it again if it drops. The URL holds a password: give it by the variable, not the flag, so `ps` doesn't show it.
- **The bucket.** A device puts and fetches a file straight to and from the bucket, by a link signed here for five minutes: the bytes never pass through the server, and `/v1/blobs/…` serves nothing. A file no note shows is marked by an object beside it (`drop/<account>/<id>`), and swept 30 days on, as on disk.
  - **CORS** must let the web app `PUT` and `GET` from the server's origin. For AWS (`aws s3api put-bucket-cors --bucket B --cors-configuration file://cors.json`):
    ```json
    {"CORSRules": [{"AllowedOrigins": ["https://notes.example.com"], "AllowedMethods": ["GET", "PUT"], "AllowedHeaders": ["content-type"], "MaxAgeSeconds": 3600}]}
    ```
  - **A put's size.** A device says how long each file is, sealed, when it offers it, and its `PUT` link is signed with that `Content-Length`: the bucket refuses a put of any other length, so nothing past 32 MiB, or past what was offered, gets in. Within its five minutes a link may put its file again, over the first: harmless (only the account's own device has the link, and a file that isn't the one its id names opens on no device), so a conditional put isn't asked for, and CORS needs no more headers. The link is signed with `Content-Type: application/octet-stream` too, which both apps send, so nothing of another type (a page, a script) is kept on the bucket's origin; CORS lets `content-type` through, as above.
- **What stays in the data folder:** `opaque.key` (every password depends on it) and `links.key`. Keep `--data` pointing at the folder, and keep it in backups. Postgres holds no secret.
- **Backup.** For PostgreSQL with S3, use the [verified backup job](#verified-postgresql-and-s3-backups) alongside your provider's snapshots and bucket versioning. `carnet-server backup` copies SQLite files only. With records in SQLite and files in a bucket, back up the bucket separately.
- **Restoring** either, or starting on a bucket that has files already: a server deletes only the files of accounts it removed itself, recorded under `gone/` in the bucket, never those of an account its records just don't have; one with no accounts at all refuses to start beside such files ([Restoring](#restoring)). A bucket (or folder of one) is one server's: two servers on one folder would each take the other's accounts for ones they don't know, and the files of an account one removes go for both.

### Verified PostgreSQL and S3 backups

For ransomware protection, use a [separate immutable vault](../../docs/IMMUTABLE-BACKUPS.md).
Keep the archive credentials, trusted receipts and recovery identities off the live server.

For encrypted copies in a separate S3 bucket, failure alerts, retention and a clean server rebuild, follow the [off-site backup and disaster recovery runbook](../../docs/RECOVERY.md). The [sample schedule](../../packaging/server/carnet-backup.cron.example) includes an independent freshness check.

Run [`cargo xtask backup`](../../xtask/README.md) from the root of a trusted checkout on the backup host. Each run takes a full copy and restores it into disposable PostgreSQL 17 and RustFS containers. The job never writes to the source bucket or restores into the source database. Use a dedicated Carnet database with the current schema (version 3) in `public` and its matching S3 prefix.

You need stable Rust to build the runner, Python 3.10+ for the storage library, a local POSIX filesystem with directory locking and atomic rename, Docker on the same host, curl with `--aws-sigv4`, and compatible `pg_dump` and `psql` clients. Preload the images. Use a private repository on a separate volume with enough free space for another full generation, plus temporary Docker storage.

Stop writers and allow uploads and signed links to finish before capture. Inventory checks detect changes during copying, but there is no transaction across the two stores. Set the normal libpq environment including a plain `PGDATABASE` name and a protected password file. The backup task uses these settings independently of `CARNET_POSTGRES`. Provide the server's S3 settings with read-only credentials that can list the prefix and read its objects.

```bash
docker pull postgres:17
docker pull rustfs/rustfs:latest
export PGHOST=db.internal PGDATABASE=carnet PGUSER=carnet_backup
export CARNET_S3=https://storage.example.com/notes/production
# Supply CARNET_S3_ACCESS_KEY and CARNET_S3_SECRET_KEY through the job environment.
cargo xtask backup capture /srv/backups/carnet
```

The job checks the schema, triggers and room counters, compares both inventories again after capture, and checks the restored rows, sequences, object keys, bytes and content metadata. It re-reads the files after the drill. Only then does it atomically update `last-good`. Each UTC timestamped directory stands alone. Capture retains old generations. Rotation requires a separate command and verified off-site copies.

Even on the first capture, the job checks that records set aside during compaction have a corresponding snapshot or a newer permanent one in the same room. Attachment paths must match a PostgreSQL account or a recorded account removal in the bucket. A late upload for a removed account is preserved. Later captures stop if the previous archive fails verification, the source settings change, an account disappears, a sequence regresses or an existing attachment changes or disappears.

New manifests track live records, snapshots and deletions by account and room. A lost room needs a matching deletion. Edits elsewhere cannot hide changes to a quiet room's sealed bytes or sync metadata. Once a manifest records a permanent snapshot, a later backup must retain it or a newer permanent snapshot, unless the room was deleted. The job compares that snapshot's sealed bytes and sync metadata even while a newer, reversible snapshot is live. For a simple append, the job compares the existing record bytes and sync metadata before the first new edit. When a wider edit replaces earlier records under the same snapshot, the operation ranges for each writer must still be covered. The manifest identifies each writer by a room-specific hash. Older manifests still verify against their full table digests. Per-room comparisons begin once both captures have this inventory. These checks cannot prove that all earlier edits survived a rewrite or compaction within the same room.

A legitimate account deletion or attachment cleanup can stop promotion. Investigate the change, preserve the previous repository and use a new empty repository to establish a new baseline after confirming the deletion. Never edit the manifest or pointer to force a backup through.

**Schedule checks on your backup host.** Build once from the trusted checkout with `cargo build --release --locked --manifest-path xtask/Cargo.toml`. Keep that checkout in place for the Python library and rebuild after updating. The examples assume `/opt/carnet` and the default Cargo target directory. Cron runs the prebuilt binary directly. Neither command below needs source credentials. `verify` reads the entire archive and checks its SHA-256 inventory. `drill` also restores it to disposable services and reads the archive again. Both exit nonzero on failure. For a daily backup, these example user crontab entries check freshness daily and rehearse the restore weekly. Adjust paths and timing around the backup job, and alert on failures or missed runs.

```cron
15 6 * * * /opt/carnet/xtask/target/release/xtask backup verify /srv/backups/carnet --max-age-hours 36
43 7 * * 2 /opt/carnet/xtask/target/release/xtask backup drill /srv/backups/carnet --max-age-hours 36
```

If `last-good` is missing or damaged, use `drill /srv/backups/carnet --generation NAME` with the full directory name of an older copy. A hard stop can leave hidden partial directories or unselected generations. The job never selects one automatically. Check for leftover disposable containers after a hard stop.

For recovery, use the verified generation's `postgres.dump` and `manifest.json`. Each `s3` entry maps a prefix-relative key to its size, SHA-256 and headers. Its bytes are in `objects/<lowercase SHA-256 of the UTF-8 key>`. Restore the original key names and headers to a fresh prefix. Uploading the hashed filenames directly breaks attachment links.

The local command above omits server keys. For password accounts the backup requires `--server-data /path/to/data` to capture `links.key` and the matching `opaque.key`. Protect the local archive like the original keys. Keep roles and grants, bucket configuration, tags, historical object versions and encryption keys separately. The drill skips PostgreSQL ownership and ACLs. Checksums detect accidental damage relative to the captured bytes. They cannot establish that the first source was complete or validate the meaning of sealed notes. Keep testing with a paired client.

### PostgreSQL and S3 recovery drill

Use a fresh database and bucket for a restore. Keep the current system and a previous good backup intact until the restored copy passes these checks.

1. Stop writers, including the server and any migration jobs. Allow outstanding uploads to finish and signed upload links to expire. A database snapshot and an independent bucket copy can otherwise represent different times.
2. Use a dedicated database and the normal PostgreSQL connection settings for the backup. Run `pg_dump --format=custom --file=carnet.dump carnet` in a new private backup folder. Check the exit status. Save the matching `opaque.key` separately if password sign-in is enabled. Starting with passwords enabled and existing password records now requires that key.
3. Back up the entire bucket prefix, including `served`, `gone/` and `drop/` when present. Keep an independent inventory of object keys, lengths and checksums. Preserve object metadata, bucket settings, version IDs where available and any encryption keys required for recovery. A replica that mirrors deletions needs separate retained versions.
4. Restore into an empty test database. For example, use `createdb -T template0 carnet_restore` and then `pg_restore --single-transaction --exit-on-error --dbname=carnet_restore carnet.dump` with the required database roles available. If the restore fails, investigate before starting Carnet. Restore all objects to a separate bucket or prefix and configure its CORS for the test origin.
5. **Before starting**, compare the database rows and the complete object inventory against the backup. Startup can run the cleanup sweep. Keep test devices isolated from production. Verify login, older revisions, deleted notes and downloads from a client without cached copies. Reload browser tabs after changing bucket endpoints to refresh their connection policy. Test a fresh upload from one device and download it on another.

The server checks required tables and counter triggers. These checks cannot discover every missing row or object. The [local recovery test](../../CONTRIBUTING.md#postgresql-and-s3-recovery) exercises the procedure on disposable data.

## Moving to Postgres and a bucket

`carnet-server migrate` copies everything in the data folder to Postgres and the bucket: accounts, devices, the keys sealed to them, records and bases (those set aside too), the log, invites, recovery codes, passwords, passkeys, rooms removed, files (also any still in an account's database) and their marks. It:

- runs only with the server stopped: the databases are locked while it reads them, and a folder a server has open is refused. The files, most of the bytes, can go first while it still runs (`--files-first`; `--pictures-first`, its old name, still works), so the stop lasts only as long as the records take;
- never writes to the folder, so going back is starting the old server on it;
- can be run again: it skips what's copied (an account the same on both sides, a file the bucket has with the same size and MD5), copies an account again if it changed, and finishes what a run cut short. Each account goes in one transaction, whole or not at all;
- checks everything after: each account read back from both sides and compared row by row (SHA-256 over its rows), the invites, each file's size and MD5, the marks. Any difference fails it;
- never copies over a database or bucket a server has run on: from then on they hold what the folder doesn't.

Run only one migration against a destination at a time. The bucket must support conditional writes with `If-None-Match: *`. An interrupted copy leaves a migration marker in PostgreSQL and/or S3. Startup refuses an unfinished target. Every `--files-first` pass requires a final stopped migration, even if all files were already present. Retry the same stopped command against the same source and destinations. A successful run verifies both before releasing the markers. `--verify-only` leaves them in place. Never clear a marker by hand.

The stopped run compares the file contents when an object's ETag cannot confirm its MD5. This can require downloading the objects. For a PostgreSQL-only move, extract any old attachments still embedded in SQLite by starting and stopping the SQLite server once first. Alternatively migrate both records and files together.

### The switch, step by step

1. **Get ready, while the old server runs.** Build with `--features postgres,s3`. Make an empty Postgres database and a user for it, and the bucket with its CORS (above). Put the URL and keys in the environment:
   ```bash
   TARGET_POSTGRES='postgres://carnet:…@db.internal/carnet?sslmode=require'
   export CARNET_S3_ACCESS_KEY=… CARNET_S3_SECRET_KEY=…
   ```
2. **Back up.** `env -u CARNET_POSTGRES -u CARNET_S3 carnet-server backup ./carnet-backup-$(date +%F) --data ./data`, and copy `data/opaque.key` beside it (the backup leaves the keys out).
3. **The files first, while it runs.** On the server's machine (it reads the folder):
   ```bash
   carnet-server migrate --files-first --from ./data --to-s3 https://s3.eu-central-1.amazonaws.com/carnet-pictures
   ```
   It takes no lock and writes nothing in the folder, copies no records, and needs no database. It puts each file the bucket lacks, skips one there already, and says how many of each and their bytes. A file still coming in is left for the run after the stop; one dropped meanwhile may be copied anyway, and that run takes it from the bucket again. Run it again to catch up just before the stop. It refuses a bucket a server has run on, as `migrate` does.
4. **Stop the server** (`docker stop carnet`, `systemctl stop carnet-server`). Devices keep what they write and send it once a server answers again.
5. **Migrate.** The records, the files since step 3 (the rest are there already: it says so), the marks; then what it checked:
   ```bash
   carnet-server migrate --from ./data --to-postgres "$TARGET_POSTGRES" --to-s3 https://s3.eu-central-1.amazonaws.com/carnet-pictures
   ```
   Cut short (a network, a full disk)? Run it again: it goes on.
6. **Check again**, any time before the start: `carnet-server migrate … --verify-only` compares, and copies nothing.
7. **Start on them**, with the same `--data` (for its keys) and `--origin` as before:
   ```bash
   CARNET_POSTGRES="$TARGET_POSTGRES" carnet-server --data ./data --origin https://notes.example.com --s3 https://s3.eu-central-1.amazonaws.com/carnet-pictures
   ```
   Then check: `/v1/health` is 200, a device syncs, a file opens in the browser (CORS), `carnet_storage_failures_total` stays at 0.
8. **Going back.** Stop the new server and start the old command on the folder: it has everything as of step 4. What was written since is only in Postgres and the bucket: notes come back from the devices that hold them, as after any outage, but accounts, passwords and files added since don't. So go back soon, or not at all. To migrate again later, empty the database and the bucket's folder first: `migrate` won't copy over a server's work.

## What it serves

| | |
|---|---|
| `GET /` | what this is |
| `GET /v1/info` | `{"server", "version", "origin", "signup", "passwords", "password_email", "protocol", "oldest", "deprecated", "features"}`: which apps it takes and what it can do (docs/SYNC.md §14); not how many use it (that's `carnet_accounts` in `/metrics`) |
| `GET /v1/health` | `{"ok": true}` while the hub answers; `503` if not |
| `GET /v1/sync` | the WebSocket: Carnet's frames (log in, use an invite, pair, what changed) and the Loro Protocol's rooms, one per note |
| `GET /v1/blobs/<link>` | a sealed file, by a link the socket gave: one file, for minutes |
| `PUT /v1/blobs/<link>` | one put the same way, its `Content-Length` said: the length the device offered the file as, at most 32 MiB |
| `GET /metrics` | on the metrics address only: Prometheus' text format |

## Tests

```bash
cargo test -p carnet-server
```

With Postgres and a bucket to test against, the storage tests (and the simulation, every third seed) run on Postgres too, each in a schema of its own, and the bucket's and the migration's tests run:

```bash
docker run -d --name carnet-pg -e POSTGRES_PASSWORD=carnet -p 127.0.0.1:5432:5432 postgres:17
docker run -d --name carnet-s3 -e RUSTFS_ACCESS_KEY=carnet -e RUSTFS_SECRET_KEY=carnetsecret -p 127.0.0.1:9000:9000 rustfs/rustfs
CARNET_TEST_POSTGRES='postgres://postgres:carnet@127.0.0.1/postgres?sslmode=disable' \
CARNET_TEST_S3=http://127.0.0.1:9000/carnet-test CARNET_S3_ACCESS_KEY=carnet CARNET_S3_SECRET_KEY=carnetsecret \
cargo test -p carnet-server --features postgres,s3
```

- `tests/sim.rs` simulates devices, the server and a faulty network from a seed, on memory and on SQLite alike (and Postgres, given one).
- `tests/migrate.rs` moves a folder to Postgres and a bucket and compares every answer; refuses a folder in use and a database served; copies the files first beside a running server, a file half put meanwhile, then the rest after the stop; and end to end, fills a server on SQLite through its sockets, moves it, starts it on Postgres and the bucket, and its devices carry on (notes, a file by the bucket's link, a password, a note deleted for good). `tests/s3.rs` puts and fetches by the bucket's links (a put of another length or type refused), marks and sweeps. `tests/old_files.rs` starts a new data folder, then an empty and an older Postgres database, on a bucket with files: refused with no accounts unless told, the newer accounts' files kept, a removed account's late file gone.
- `tests/server.rs` runs the binary's own path end to end: HTTP, WebSockets, SQLite, a restart, what health and metrics say, and the limits behind a trusted proxy; the data folder's permissions, a deleted account's links and files, the sweep taking only removed accounts' files, a new data folder beside old files refused, and sockets from other sites' pages.
- `tests/auth.rs` sends what an attacker would, frame by frame: everything but a login before one, logins signed with the wrong key, for another nonce or server or account, false invites and recoveries, another account's rooms, devices and files, writes and snapshots out of turn, the owner's frames from someone else, and too many tries from one address.
