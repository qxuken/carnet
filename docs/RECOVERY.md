# Recover Carnet after losing a server

This runbook covers a dedicated PostgreSQL database and an S3 attachment prefix.
Use the [SQLite instructions](../crates/carnet-server/README.md#backup) for local storage.
Commands run from a Carnet checkout on a Linux or macOS backup host.

**Suspected compromise or ransomware?** Use the [immutable backup and incident
recovery procedure](IMMUTABLE-BACKUPS.md) before running a restore. The
ordinary recovery command selects the newest published copy and executes a
database drill. The incident procedure starts with an independently pinned
pre-incident generation and offline inspection.

## Prepare a second site

1. Follow the [verified backup prerequisites](../crates/carnet-server/README.md#verified-postgresql-and-s3-backups).
   Install Restic on the backup and recovery hosts. The drills use 0.20.0.
2. Choose an empty, dedicated S3 bucket in a separate failure domain and account.
   Give this job separate credentials. Keep another independent copy protected
   against deletion by the backup host. Restic needs to manage its locks and
   replace snapshot metadata when publishing. Keep one writer for each repository.
3. Store the Restic password, repository URL and a way to obtain recovery access
   **outside both the original host and the repository**. Use a private,
   absolute password file path. [Enroll a spare recovery credential](IMMUTABLE-BACKUPS.md#prepare-for-key-loss)
   and test it before a loss.
4. Keep the deployment configuration, client origin, hostname, TLS and DNS
   settings, PostgreSQL roles and grants, CORS, bucket policies, external
   encryption keys and access to a paired device or recovery words separately.
   The archive covers live Carnet objects and content metadata. It excludes
   provider version history and bucket configuration.

Supply distinct `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` for the off-site bucket.
Use `CARNET_S3_ACCESS_KEY` and `CARNET_S3_SECRET_KEY` for the live bucket.
Set the libpq settings and `CARNET_S3` for the source as in the prerequisites.
Initialize the remote repository **once**, before scheduling captures.

```bash
export RESTIC_REPOSITORY=s3:https://storage.example.net/carnet-disaster-recovery
export RESTIC_PASSWORD_FILE=/etc/carnet-backup/restic-password
restic init
```

## Capture and monitor

Stop writers and let outstanding signed uploads expire. Leave enough disk space
for the generation, a second downloaded copy and the temporary restore services.
Point `--server-data` at the original server's data directory. It selects only
`links.key` and, when present, `opaque.key`. Password accounts require the
original `opaque.key`. **Local copies include these private keys in plaintext.**
Use a private encrypted volume and restrict access.

```bash
cargo xtask backup capture /srv/backups/carnet --offsite --server-data /srv/carnet/data
```

The job restores the local candidate into disposable services. It compares the
previous remote copy with the local baseline, uploads an encrypted snapshot,
downloads it without a cache and checks every file. Only a matching copy gets
the `carnet-ready-v1` tag. The local `last-good` pointer advances afterwards.
Future backups of this repository require `--offsite`. Incomplete uploads
remain unselected. An interruption between remote publication and local
promotion can leave the two heads different. Recover the verified remote
generation into a fresh local directory before resuming. Preserve both histories
if they disagree.

The [example crontab](../packaging/server/carnet-backup.cron.example) runs
daily capture, a separate daily download and restore drill, and a weekly
retention preview. Adjust the paths, protected environment files and maintenance
window. Cron does not pause writers. Run the independent check on a separate
host with Docker and the same preloaded images. Its working directory can be
empty. It needs only off-site access and scratch space.

```bash
cargo xtask backup check-offsite /srv/carnet-check --max-age-hours 36
```

Set `CARNET_BACKUP_ALERT_URL` for failures and stale or future-dated archives.
Set `CARNET_BACKUP_HEARTBEAT_URL` for successful jobs. Each receives an HTTPS
POST with only `service` (`carnet-backup`), `action`, `status` (`failed`, `stale`
or `ok`) and `time` (Unix seconds). Return HTTP 2xx directly. A failed delivery
exits nonzero. Check the job log before retrying because the underlying operation
may have completed. Use a distinct heartbeat per job and configure the external
monitor to alert on a missed interval plus a grace period. A dead host cannot
send its own failure message. Test notification routing and the missed-run alert.

## Rotate conservatively

Preview local and remote retention independently. Add `--apply` to the chosen
command only after checking the generation names. The example protects more
history off-site than on the backup host.

```bash
cargo xtask backup rotate /srv/backups/carnet --keep 7 --days 30
cargo xtask backup rotate /srv/backups/carnet --remote --keep 30 --days 90
```

Both limits protect copies. The minimum is two generations and one day.
Age is measured from the latest good capture, so a stalled schedule cannot
age out backups. The job downloads and checks the relevant snapshots again.
Budget for that traffic. Missing local or remote verification prevents the
copy from counting toward local retention. The current generation must match
across sites. Remote rotation forgets only selected full snapshot IDs and
leaves unfinished uploads alone. Reclaiming unused Restic packs with `restic
prune` is separate maintenance. Review remaining snapshots and drill a
fallback before reclaiming space. Never apply automatic bucket expiry to
individual Restic objects because multiple generations can share them.

## Rebuild on a clean host

1. Keep Carnet stopped and disable backup writers. Install the same tools and
   matching Carnet version. Restore access to the existing Restic repository
   using the separately held credentials. Do not initialize it again.
2. List published generations and recover into a new empty directory. The
   latest is selected by default. Use `--generation NAME` to select an older
   copy if the latest fails or the data loss predates it. Duplicate tags can
   stop listing or automatic selection. If you have a trusted record, use
   `--generation NAME --expect-manifest SHA256` to recover a unique generation
   even when another generation is ambiguous. The command verifies
   every file and runs the isolated PostgreSQL and S3 restore drill first.

```bash
cargo xtask backup list-offsite
cargo xtask backup recover /srv/recovery/carnet
```

3. Provision a fresh database from `template0` and an empty bucket or prefix
   supporting conditional writes. Configure the replacement libpq connection,
   credentials for the replacement bucket and its CORS. Use a new server data
   path outside the backup repository under an existing private parent.
   Keep these settings separate from the off-site repository credentials.

```bash
export PGHOST=new-db.internal PGDATABASE=carnet_restored PGUSER=carnet_restore
export CARNET_S3=https://new-storage.example.com/notes/restored
cargo xtask backup restore /srv/recovery/carnet --server-data /srv/carnet/rebuilt
```

4. The command checks both targets before writing. It reserves the prefix,
   verifies every restored object and restores PostgreSQL in one transaction.
   It checks rows, counters and installed server keys before releasing the
   bucket for service. It refuses to merge into existing targets.
   On any error keep Carnet stopped,
   preserve the archive and retry with fresh targets. Do not remove a failed
   restore marker. For legacy copies without saved keys, omit `--server-data`.
   This command refuses to restore password accounts without a saved key.
5. Reapply grants and service configuration. Set `CARNET_POSTGRES` for the
   replacement server and point `--data` at the restored keys. Confirm
   ownership and restrict file permissions. Start in isolation. Check password
   sign-in, recovery on an existing device, history, Deleted, and downloads
   of uncached files before switching traffic. Use fresh backup repositories
   when source endpoints change. Keep the original off-site copies.
