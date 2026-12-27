# Recover Carnet after a server compromise

Use this alongside the [PostgreSQL and S3 recovery procedure](RECOVERY.md).
Each seal is a complete, independently encrypted copy of a verified generation.
It has no dependency on Restic packs, repository passwords or earlier generations.

**Keep control of the archive outside the application server.** A server can
damage its live database, stop new backups or supply bad data. Previous locked
versions remain recoverable only while the storage provider enforces retention
and the custodians still hold their recovery material. Choose a retention
period longer than the time it might take to discover and investigate a loss.

## Separate access before the first backup

- **Application host.** Grant access only to the live database and live
  bucket. Give it no backup share, backup account access, recovery identities,
  control over the scheduler, or permission to change the recovery host.
- **Backup host.** Pull data on a separate trusted machine. Keep the task runner,
  its Python library and their dependencies there. Use read-only source credentials and a
  protected copy of the server keys. Never run the jobs from a checkout
  writable by the application server. Use separate Restic and vault jobs,
  environments and storage accounts. Keep local copies on encrypted storage.
- **Archive administrator.** In an independent account create a dedicated,
  versioned S3 bucket with Object Lock and a default **COMPLIANCE** retention
  rule, for example 90 days. Test in a disposable account before enabling
  retention on real data. Locked versions consume storage for the retention
  period. Keep the account, billing, bucket policy and any provider encryption
  keys outside the control of both servers.
- **Vault writer.** Adapt the [sample IAM identity policy](../packaging/server/vault-writer-policy.json)
  to your bucket and prefix. It allows uploading and checking individual
  versions. Check the effective permissions, including other roles and bucket
  policies. Use another read-only principal for recovery and verification.
  The application must have neither identity. See [S3 permissions](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-with-s3-policy-actions.html).
- **Custodians.** Protect the receipts, independent manifest checksums,
  identity files and access to a clean recovery machine. Keep redundant
  copies away from the writing hosts. Use a different administrative domain
  for alerts and missed-run monitoring.

[Object Lock applies to versions](https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html).
A later upload or delete marker can hide a locked version. The receipt pins the
index by key, version ID and SHA-256. The index pins the same details for every
16 MiB part. Neither recovery nor verification depends on listing current keys.
The regular rotation commands never delete sealed generations. Check expiry
and renew protection before it lapses. A compromised writer can also create
unwanted data, so monitor storage spend and upload volume externally.

## Prepare for key loss

Install [age](https://github.com/FiloSottile/age) on the archive and recovery
hosts. The drills use 1.3.1. Each of two custodians runs the following **on
their own trusted machine**, using a new private path.

```bash
umask 077
age-keygen -o /private/carnet.agekey
age-keygen -y /private/carnet.agekey
```

Give the writer only the two distinct public `age1…` lines in a file called
`recipients`. Verify those public keys with their owners. Protect this file
from replacement. Either private key can recover the entire archive. Test both
independently and keep the private keys off the writer. Replacing a recipient
only protects future seals. Retain the old identities for earlier copies.

Protect ordinary Restic backups independently. Before a loss, enroll a separate
recovery password from a trusted machine with working repository access.

```bash
restic key add --new-password-file /private/independent-restic-password
```

Keep this file out of scheduled jobs. Test a recovery using it as
`RESTIC_PASSWORD_FILE`. A [second Restic key](https://restic.readthedocs.io/en/stable/070_encryption.html)
opens the same repository. Losing that repository or all its keys requires
an independent copy. If every applicable age identity is also lost, Carnet
cannot decrypt those seals. Recovery of account contents still requires a
valid sign-in method, recovery words or an enrolled device.

## Make and check a seal

Run a [verified backup](RECOVERY.md#capture-and-monitor) with `--server-data`
first. Use the following settings only in the trusted vault job. Supply
`CARNET_VAULT_ACCESS_KEY` and `CARNET_VAULT_SECRET_KEY` from its protected
environment. Optional settings include `CARNET_VAULT_REGION`,
`CARNET_VAULT_VIRTUAL_HOST=1` and `CARNET_VAULT_CA`.

```bash
export CARNET_VAULT_S3=https://s3.example.net/example-carnet-archive/carnet
receipt="/srv/custody/$(date -u +%Y%m%dT%H%M%SZ).json"
cargo xtask backup seal /srv/backups/carnet \
  --recipients /etc/carnet-backup/recipients --receipt "$receipt" \
  --days 60 --max-age-hours 36
```

Use a new receipt path in a protected directory outside the repository.
The directory must support POSIX hard links. The writer reads back a
private staging file and links it into place without overwriting a receipt.
Preserve the receipt and the printed generation and manifest SHA-256 in a
separate trusted record. The writer checks the exact bytes as it encrypts
and reads each stored version back. It requires COMPLIANCE and checks the
actual expiry on each version before issuing a receipt. Set the bucket
default above the requested minimum. A failed job can leave locked partial
uploads. Investigate failures and avoid blind retries.

Run an independent ciphertext check with read-only access. The example
requires at least 30 days of remaining retention. A check cannot prove
that a custodian still holds a usable key. Schedule actual restores too.
See the [sample crontab](../packaging/server/carnet-backup.cron.example).

```bash
cargo xtask backup check-seal /srv/check \
  --receipt "$receipt" --expect-manifest "$trusted_sha256" --days 30
```

## Rebuild from a trusted point

1. Isolate affected hosts, stop replication and rotation, and preserve
   evidence. Revoke exposed access, replace affected credentials and use a
   clean machine with trusted binaries. Keep restored devices away from the
   compromised endpoints. Choose a receipt and checksum recorded **before**
   the suspected incident. Never select a copy solely because it is newest.
2. Use read-only vault access and a custodian's identity. Set `receipt` and
   `trusted_sha256` from the independent record. Use a private encrypted volume
   with room for the ciphertext, temporary decrypted archive and restored
   files. A hard stop may leave private temporary files.

```bash
cargo xtask backup unseal /srv/rescue \
  --receipt "$receipt" --identity /private/carnet.agekey \
  --expect-manifest "$trusted_sha256"
```

3. Unsealing verifies the archive without executing SQL or touching a database.
   It can also rescue still-readable versions after retention expires.
   Checksums establish agreement with the recorded bytes. They cannot tell
   whether the source was already compromised. If the original database
   administrators might have been compromised, inspect the dump offline
   before any drill or restore. Use `pg_restore --file=review.sql` with the
   recovered generation's `postgres.dump` on an isolated machine.
   [PostgreSQL warns that restores can execute source-controlled code](https://www.postgresql.org/docs/current/app-pgrestore.html).
4. After review, use a separate working copy. Run `drill` and then
   `restore` with `--expect-manifest "$trusted_sha256"` following the
   [clean server procedure](RECOVERY.md#rebuild-on-a-clean-host). Keep
   the original recovered generation untouched. Reissue short-lived link
   credentials by setting the working copy's `links.key` aside before
   startup. Keep the matching `opaque.key` for password sign-in. Treat any
   exposed authentication material as compromised and review devices,
   access and account recovery before reopening the service.
5. Compare history, recent changes, Deleted and uncached attachments with an
   independent device. Preserve any later clean edits separately before
   reconnecting. Re-establish fresh backup infrastructure and rehearse
   another restore.
