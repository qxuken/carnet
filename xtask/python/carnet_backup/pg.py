"""Capture and independently restore Carnet's dedicated PostgreSQL database."""

from bisect import bisect_left
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import time


# Keep in step with postgres.rs. Refuse to certify an unknown layout: a
# successful pg_restore alone won't notice tables missing from the source.
_TABLES = (
    "accounts", "bases", "carnet_schema", "devices", "invites", "log",
    "opened", "passkeys", "passwords", "records", "recovery", "rekeys",
    "removed", "rooms",
)
# A room name can recur under different accounts. Keep names out of the
# manifest and use the same account-scoped identity for deletion records.
_ROOM = "encode(sha256(convert_to(json_build_array(t.account, t.room)::text, 'UTF8')), 'hex')"

_INVENTORY = f"""
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL search_path = pg_catalog, public;
SET LOCAL bytea_output = 'hex';
SET LOCAL row_security = off;
DO $$
BEGIN
    IF (SELECT version FROM carnet_schema WHERE one = 1) IS DISTINCT FROM 3
        OR NOT EXISTS (SELECT FROM opened WHERE what = 'server')
        OR EXISTS (SELECT FROM opened WHERE what = 'migrating') THEN
        RAISE EXCEPTION 'Unknown Carnet schema, unused target or unfinished migration';
    END IF;
    IF (SELECT COUNT(*) FROM pg_trigger WHERE tgenabled IN ('O','A') AND (
        (tgrelid = 'records'::regclass AND tgname IN ('records_in','records_out','records_moved')) OR
        (tgrelid = 'bases'::regclass AND tgname IN ('bases_in','bases_out','bases_moved')) OR
        (tgrelid = 'rooms'::regclass AND tgname = 'rooms_kept'))) <> 7 THEN
        RAISE EXCEPTION 'Missing or disabled Carnet counters';
    END IF;
    IF EXISTS (
        WITH counts AS (
            SELECT account, room, sum(n) AS records, sum(size) AS bytes, sum(b) AS bases
            FROM (
                SELECT account, room, 1 AS n, length(bytes) AS size, 0 AS b
                    FROM records WHERE shelved_by = 0
                UNION ALL
                SELECT account, room, 0, 0, 1 FROM bases WHERE shelved_by = 0
            ) live GROUP BY account, room
        )
        SELECT FROM rooms r FULL JOIN counts c USING (account, room)
        WHERE r.records IS DISTINCT FROM coalesce(c.records, 0)
           OR r.bytes IS DISTINCT FROM coalesce(c.bytes, 0)
           OR r.bases IS DISTINCT FROM coalesce(c.bases, 0)
    ) OR EXISTS (
        SELECT FROM accounts a WHERE a.rooms <> (
            SELECT count(*) FROM rooms r WHERE r.account = a.id AND (r.records > 0 OR r.bases > 0))
        OR a.seq < 0
        OR a.seq < (SELECT max(seq) FROM records WHERE account = a.id)
        OR a.seq < (SELECT max(seq) FROM bases WHERE account = a.id)
    ) THEN
        RAISE EXCEPTION 'Inconsistent Carnet room or account counters';
    END IF;
    IF EXISTS (SELECT FROM log, log_n_seq WHERE n > last_value OR (n = last_value AND NOT is_called))
       OR EXISTS (SELECT FROM passkeys, passkeys_n_seq WHERE n > last_value OR (n = last_value AND NOT is_called)) THEN
        RAISE EXCEPTION 'Carnet sequence behind existing rows';
    END IF;
    -- Each set-aside row points forward to its snapshot. After a clock
    -- correction purge can expire an intermediate snapshot first, but
    -- only after making its successor permanent.
    IF EXISTS (
        SELECT FROM (
            SELECT account, room, seq, shelved_by FROM records WHERE shelved_by <> 0
            UNION ALL SELECT account, room, seq, shelved_by FROM bases WHERE shelved_by <> 0
        ) s
        WHERE s.shelved_by <= s.seq OR (
            NOT EXISTS (SELECT FROM bases b WHERE b.account = s.account AND b.room = s.room AND b.seq = s.shelved_by)
            AND NOT EXISTS (SELECT FROM bases b WHERE b.account = s.account AND b.room = s.room
                            AND b.seq > s.shelved_by AND NOT b.undoable))
    ) THEN
        RAISE EXCEPTION 'Missing snapshot for shelved Carnet history';
    END IF;
END $$;
SELECT json_build_object(
    'schema', (SELECT version FROM carnet_schema WHERE one = 1),
    'names', (SELECT json_agg(tablename) FROM pg_tables
              WHERE schemaname !~ '^pg_' AND schemaname <> 'information_schema'),
    'accounts', (SELECT coalesce(json_object_agg(encode(id, 'hex'), seq), '{{}}'::json) FROM accounts),
    'live_rooms', (SELECT count(*) FROM rooms WHERE records > 0 OR bases > 0),
    'live', (SELECT json_build_object('records', coalesce(sum(records), 0),
                                      'bases', coalesce(sum(bases), 0)) FROM rooms),
    'log_seq', (SELECT json_build_array(last_value, is_called) FROM log_n_seq),
    'passkeys_seq', (SELECT json_build_array(last_value, is_called) FROM passkeys_n_seq));
"""

# Sort fixed-width digests rather than sealed notes. COPY streams the
# multiset, including duplicate rows, irrespective of physical row order.
for _table in _TABLES:
    # Verification and shelving can change even when encrypted bytes must
    # stay identical. Hash the latter in primary-key order independently.
    _payload = _table in ("records", "bases")
    # Keep the original payload column for legacy archives. Per-room
    # checks also cover the immutable fields used to select sync deltas.
    _metadata = "t.peer, t.span_start, t.span_end" if _table == "records" else "t.vv, t.made_by, t.at"
    _tracked = "t.shelved_by = 0 OR NOT t.undoable" if _table == "bases" else "t.shelved_by = 0"
    _extra = f"""
        , encode(sha256(convert_to(json_build_array(t.account, t.seq, t.room, t.bytes)::text,
                                    'UTF8')), 'hex')
        , CASE WHEN t.shelved_by = 0 THEN encode(t.account, 'hex') || ':' || {_ROOM} || ':' || t.seq::text
               ELSE '' END
        , CASE WHEN {_tracked} THEN
            encode(sha256(convert_to(json_build_array({_metadata})::text, 'UTF8')), 'hex')
               ELSE '' END""" if _payload else ""
    if _table == "bases":
        # Even a shelved permanent snapshot can become live again on rollback.
        _extra += f", CASE WHEN NOT t.undoable THEN {_ROOM} || ':' || t.seq::text ELSE '' END"
    if _table == "records":
        _extra += """, CASE WHEN t.shelved_by = 0 THEN
            t.peer::text || ':' || t.span_start::text || ':' || t.span_end::text ELSE '' END"""
    if _table == "removed":
        _extra = f", {_ROOM}"
    _INVENTORY += f"""
SELECT '#{_table}';
COPY (SELECT encode(sha256(convert_to(row_to_json(t)::text, 'UTF8')), 'hex') COLLATE "C" AS h {_extra}
      FROM public.{_table} t ORDER BY {"t.account, t.seq" if _payload else "h"}) TO STDOUT;
"""
_INVENTORY += "COMMIT; SELECT '#done';"


def _live_row(active, table, location, payload):
    account, room, seq = location.decode("ascii").split(":")
    if not re.fullmatch("[0-9a-f]{64}", room):
        raise RuntimeError("Invalid PostgreSQL room identity")
    if room not in active:
        active[room] = {"account": account, "records": 0, "bases": 0, "latest": 0}
    entry = active[room]
    seq = int(seq)
    entry["latest"] = max(entry["latest"], seq)
    if not entry[table]:
        entry[table + "_hash"] = hashlib.sha256()
    entry[table] += 1
    entry[table + "_hash"].update(payload)
    if table == "bases":
        if entry["bases"] > 1:
            raise RuntimeError("PostgreSQL room has multiple live bases")
        entry["base_seq"] = seq


def _track_edits(spans, active, previous, location, span):
    # The stream is in account/sequence order. At the first appended delta
    # we still have the digest of exactly the old rows, unless the server
    # replaced some with a wider delta or a new snapshot.
    account, room, seq = location.decode("ascii").split(":")
    before = previous.get("room_state", {}).get("active", {}).get(room)
    seen = active.get(room)
    if before and seen and before["records"] and seen["records"] == before["records"]:
        watermark = previous["accounts"][account]
        if (seen["latest"] <= watermark < int(seq) and before.get("base_seq") == seen.get("base_seq")
                and seen["records_hash"].hexdigest() != before["records_hash"]):
            raise ValueError("changed PostgreSQL records before an appended edit")

    # A covering delta may replace several records, but it must cover
    # the same operations of the same peer. Keep contiguous ranges compact.
    peer, start, end = span.split(b":")
    writer = hashlib.sha256(room.encode("ascii") + peer).hexdigest()
    ranges = spans.setdefault(room, {}).setdefault(writer, [])
    start, end = int(start), int(end)
    i = bisect_left(ranges, [start])
    if i and ranges[i - 1][1] >= start:
        i -= 1
    j = i
    while j < len(ranges) and ranges[j][0] <= end:
        start, end = min(start, ranges[j][0]), max(end, ranges[j][1])
        j += 1
    ranges[i:j] = [[start, end]]


def _check_edits(before, after):
    for peer, spans in before.items():
        current = iter(after.get(peer, []))
        covering = next(current, None)
        for start, end in spans:
            while covering and covering[1] < end:
                covering = next(current, None)
            if not covering or covering[0] > start:
                raise ValueError("lost PostgreSQL edit without a new snapshot")


def _inventory(psql: list[str], previous=None) -> dict:
    command = [*psql, "-XqAtw", "-v", "ON_ERROR_STOP=1", "-c", _INVENTORY]
    with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE) as proc:
        try:
            header = proc.stdout.readline()
            if not header:
                raise RuntimeError("PostgreSQL inventory failed. Check the source and its counters")
            report = json.loads(header)
            live = report.pop("live")
            if sorted(report.pop("names")) != sorted(_TABLES):
                raise RuntimeError("Expected a dedicated Carnet database in the public schema")
            report["tables"] = {}
            report["base_floors"], report["base_hashes"] = {}, {}
            report["record_spans"] = {}
            active, removed = {}, []
            line = proc.stdout.readline()
            for table in _TABLES:
                if line != f"#{table}\n".encode():
                    raise RuntimeError(f"Missing PostgreSQL inventory for {table}")
                digest = hashlib.sha256()
                payloads = hashlib.sha256() if table in ("records", "bases") else None
                width = {"bases": 5, "records": 5, "removed": 2}.get(table, 1)
                count = 0
                for line in proc.stdout:
                    if line.startswith(b"#"):
                        break
                    fields = line.removesuffix(b"\n").split(b"\t")
                    if len(fields) != width or len(fields[0]) != 64:
                        raise RuntimeError(f"Invalid PostgreSQL inventory for {table}")
                    digest.update(fields[0])
                    if payloads:
                        if len(fields[1]) != 64:
                            raise RuntimeError("Invalid PostgreSQL payload digest")
                        payloads.update(fields[1])
                        permanent = table == "bases" and fields[4]
                        if (fields[2] or permanent) and len(fields[3]) != 64:
                            raise RuntimeError("Invalid PostgreSQL sync metadata digest")
                        if permanent:
                            room, seq = permanent.decode("ascii").split(":")
                            if int(seq) > report["base_floors"].get(room, -1):
                                report["base_floors"][room] = int(seq)
                                report["base_hashes"][room] = hashlib.sha256(fields[1] + fields[3]).hexdigest()
                        if fields[2]:
                            if table == "records":
                                _track_edits(report["record_spans"], active, previous or {}, fields[2], fields[4])
                            _live_row(active, table, fields[2], fields[1] + fields[3])
                    elif table == "removed":
                        removed.append(fields[1].decode("ascii"))
                    count += 1
                report["tables"][table] = {"rows": count, "sha256": digest.hexdigest()}
                if payloads:
                    report["tables"][table]["payloads"] = payloads.hexdigest()
                    report["tables"][table]["live"] = live[table]
            if line != b"#done\n" or proc.stdout.readline() or proc.wait() != 0:
                raise RuntimeError("Incomplete PostgreSQL inventory")
            if len(active) != report["live_rooms"] or any(
                    sum(entry[k] for entry in active.values()) != live[k] for k in ("records", "bases")):
                raise RuntimeError("Incomplete PostgreSQL room inventory")
            if not active.keys().isdisjoint(removed):
                raise RuntimeError("PostgreSQL has live data in a removed room")
            if any(active.get(room, {}).get("base_seq", 0) < seq
                   for room, seq in report["base_floors"].items()):
                raise RuntimeError("PostgreSQL lost a live base above a permanent snapshot")
            for entry in active.values():
                for k in ("records_hash", "bases_hash"):
                    if k in entry:
                        entry[k] = entry[k].hexdigest()
            report["room_state"] = {"active": active, "removed": removed}
            return report
        finally:
            if proc.poll() is None:
                proc.kill()


def _source(previous=None) -> dict:
    if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,62}", os.getenv("PGDATABASE", "")):
        raise RuntimeError("Set PGDATABASE to the dedicated Carnet database")
    return _inventory(["psql"], previous)


def check_source(expected: dict) -> None:
    if not matches(_source(), expected):
        raise RuntimeError("PostgreSQL changed during backup. Stop writers and retry")


def matches(actual: dict, expected: dict) -> bool:
    # An older archive can still be checked against its full table digests.
    for key in ("room_state", "base_floors", "base_hashes", "record_spans"):
        if key not in expected:
            actual = {k: v for k, v in actual.items() if k != key}
    return actual == _rows(expected)


def check_continuity(old: dict, current: dict) -> None:
    # setval(n, false) returns n on the next call, setval(n, true)
    # returns n + 1. Deleted rows need not appear in either inventory.
    for sequence in ("log_seq", "passkeys_seq"):
        last, called = old[sequence]
        value, used = current[sequence]
        if value + int(used) < last + int(called):
            raise ValueError(f"PostgreSQL sequence rollback for {sequence}")
    if "room_state" not in old:
        return
    previous, now = old["room_state"], current["room_state"]
    removed = set(now["removed"])
    if not removed.issuperset(previous["removed"]):
        raise ValueError("lost PostgreSQL room removal since last-good")
    for room, before in previous["active"].items():
        after = now["active"].get(room)
        if after is None:
            if room not in removed:
                raise ValueError("lost live room without a matching recorded deletion")
            continue
        watermark = old["accounts"][before["account"]]
        # Purge makes a snapshot permanent before deleting its predecessors.
        # Even if later edits arrive or a newer snapshot can be rolled back,
        # this room must retain that snapshot or a newer permanent one.
        floor = old.get("base_floors", {}).get(room, 0)
        retained = current["base_floors"].get(room, 0)
        if retained < floor:
            raise ValueError("lost permanent base since last-good")
        if retained == floor and room in old.get("base_hashes", {}):
            if current["base_hashes"][room] != old["base_hashes"][room]:
                raise ValueError("changed permanent base since last-good")
        # A new delta does not replace the base. A replacement must be
        # newer than the last backup or a rollback to an earlier base.
        if (after["bases"] and before.get("base_seq", 0) <= after["base_seq"] <= watermark
                and after["bases_hash"] != before.get("bases_hash")):
            raise ValueError("changed PostgreSQL bases without a new base sequence")
        # Only a write to this room can legitimately compact its records.
        # A later sequence in another room is insufficient evidence.
        if after["latest"] > watermark:
            if before.get("base_seq") == after.get("base_seq"):
                _check_edits(old.get("record_spans", {}).get(room, {}), current["record_spans"].get(room, {}))
            continue
        # Rolling back an undoable base can bring earlier records or a base back.
        if after["records"] < before["records"]:
            raise ValueError("lost live records without a new room write")
        if after["records"] == before["records"] and after.get("records_hash") != before.get("records_hash"):
            raise ValueError("changed PostgreSQL records without a new room write")
        if after["bases"] < before["bases"] and after["records"] == before["records"]:
            raise ValueError("lost live base without a new room write")


def _rows(expected: dict) -> dict:
    return {key: value for key, value in expected.items() if key != "dump_sha256"}


def capture(root: Path, previous=None) -> dict:
    """Call check_source after the bucket copy for the second inventory."""
    expected = _source(previous)
    digest = hashlib.sha256()
    with (root / "postgres.dump").open("xb") as dump:
        os.fchmod(dump.fileno(), 0o600)
        with subprocess.Popen(["pg_dump", "-w", "--format=custom"], stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE) as proc:
            try:
                while chunk := proc.stdout.read(1024 * 1024):
                    digest.update(chunk)
                    dump.write(chunk)
                if proc.wait() != 0:
                    raise RuntimeError("pg_dump failed")
            finally:
                if proc.poll() is None:
                    proc.kill()
        dump.flush()
        os.fsync(dump.fileno())
    expected["dump_sha256"] = digest.hexdigest()
    return expected


def drill(root: Path, expected: dict) -> None:
    # No published ports, mounts, source credentials or connection options.
    # Wait for TCP inside the container: initdb's temporary server only
    # listens on the Unix socket and can shut down in the middle of a restore.
    container = subprocess.check_output([
        "docker", "run", "--pull=never", "-d", "--network", "none",
        "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "postgres:17",
    ], text=True).strip()
    try:
        run = ["docker", "exec", "-i", container]
        for _ in range(120):
            if subprocess.run([*run, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"],
                              stdin=subprocess.DEVNULL).returncode == 0:
                break
            time.sleep(0.25)
        else:
            raise RuntimeError("Isolated PostgreSQL did not start")
        user = ["-U", "postgres", "-d", "postgres"]
        with (root / "postgres.dump").open("rb") as dump:
            # COPY errors can include row contents in the diagnostic.
            restored = subprocess.run([*run, "pg_restore", *user, "--single-transaction", "--exit-on-error",
                                       "--no-owner", "--no-acl"], stdin=dump, stderr=subprocess.DEVNULL)
            if restored.returncode:
                raise RuntimeError("pg_restore failed in isolated PostgreSQL")
        if not matches(_inventory([*run, "psql", *user]), expected):
            raise RuntimeError("Restored PostgreSQL inventory differs from the backup")
    finally:
        subprocess.run(["docker", "rm", "-f", "-v", container], check=True, stdout=subprocess.DEVNULL)
