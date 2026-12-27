"""Retention checks using real manifests in an isolated local repository."""
from hashlib import sha256
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from carnet_backup import offsite as remote, operations
from carnet_backup.retention import plan, rotate
from carnet_backup.operations import read_archive


class Retention(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name)
        self.verified = set()
        self.first = self.archive(1)
        self.second = self.archive(2)
        self.third = self.archive(3)
        self.current = self.archive(20, current=True)

    def archive(self, day, current=False, source="a", serial=1, year=2020):
        name = f"{year}01{day:02d}T000000Z-{serial:032x}"
        root = self.repo / name
        root.mkdir()
        (root / "objects").mkdir()
        (root / "postgres.dump").write_bytes(b"database")
        manifest = {"generation": name, "source": source * 64, "format": 1,
                    "postgres": {"dump_sha256": sha256(b"database").hexdigest(), "accounts": {},
                                 "tables": {"passwords": {"rows": 0}}}, "s3": {}}
        data = json.dumps(manifest).encode()
        (root / "manifest.json").write_bytes(data)
        digest = sha256(data).hexdigest()
        (root / "manifest.sha256").write_text(digest)
        if current:
            (self.repo / "last-good").write_text(json.dumps({"generation": name, "sha256": digest}))
        self.verified.add(name)
        return name

    def prune(self, keep=2, days=7, apply=True):
        return rotate(self.repo, self.verified, keep, days, apply, read_archive)

    def test_preview_and_apply_preserve_current_and_verified_fallback(self):
        entries = set(self.repo.iterdir())
        pointer = (self.repo / "last-good").read_bytes()
        self.assertEqual(self.prune(apply=False), [self.first, self.second])
        self.assertEqual(set(self.repo.iterdir()), entries)
        self.assertEqual(self.prune(), [self.first, self.second])
        self.assertEqual({p.name for p in self.repo.iterdir()}, {"last-good", self.third, self.current})
        self.assertEqual((self.repo / "last-good").read_bytes(), pointer)
        self.assertEqual(self.prune(), [])

    def test_unverified_copies_cannot_be_pruned_or_count_as_fallbacks(self):
        self.verified.remove(self.third)
        self.assertEqual(self.prune(), [self.first])
        self.assertTrue((self.repo / self.third).exists())
        self.assertTrue((self.repo / self.second).exists())
        self.verified.remove(self.second)
        self.assertEqual(self.prune(), [])

    def test_newer_or_same_second_orphans_cannot_retire_a_good_generation(self):
        newer = self.archive(21)
        same = self.archive(20, serial=2)
        self.assertEqual(self.prune(keep=3), [self.first])
        for name in (self.second, self.third, self.current, same, newer):
            read_archive(self.repo, name)

    def test_remote_duplicates_never_count_and_boundary_ties_stay(self):
        tied = self.archive(3, serial=2)
        names = [self.third, self.current, self.first, self.second, self.third,
                 self.archive(25), self.archive(20, serial=3)]
        self.assertEqual(plan(self.current, names, 3, 1), [self.first])
        self.assertEqual(plan(self.current, names + [tied], 2, 1), [self.first, self.second])
        self.assertEqual(plan(self.current, names, 4, 1), [])

    def test_invalid_remote_name_cannot_authorize_deletion(self):
        with self.assertRaises(ValueError):
            plan(self.current, [self.first, self.third, "../" + self.second], 2, 1)

    def test_time_window_is_relative_to_the_last_verified_capture(self):
        self.assertEqual(self.prune(days=18), [self.first, self.second])
        self.archive(18)
        self.archive(19)
        self.assertEqual(self.prune(days=7), [self.third])

    def test_unverified_current_or_corrupt_fallback_blocks_all_deletions(self):
        self.verified.remove(self.current)
        with self.assertRaisesRegex(ValueError, "last-good"):
            self.prune()
        self.verified.add(self.current)
        (self.repo / self.third / "postgres.dump").write_bytes(b"damaged")
        with self.assertRaisesRegex(ValueError, "checksum"):
            self.prune()
        for name in (self.first, self.second, self.current):
            read_archive(self.repo, name)

    def test_second_source_and_damaged_pointer_both_block_deletion(self):
        self.archive(4, source="b")
        with self.assertRaisesRegex(ValueError, "source"):
            self.prune()
        (self.repo / "last-good").write_bytes(b"partial")
        with self.assertRaises(ValueError):
            self.prune()
        for name in (self.first, self.second, self.third, self.current):
            read_archive(self.repo, name)

    def test_a_changed_pointer_during_verification_cannot_retire_its_new_target(self):
        def external_restore(repo, name=None):
            result = read_archive(repo, name)
            if name == self.first:
                digest = (repo / name / "manifest.sha256").read_text()
                (repo / "last-good").write_text(json.dumps({"generation": name, "sha256": digest}))
            return result

        with self.assertRaisesRegex(ValueError, "changed"):
            rotate(self.repo, self.verified, 2, 1, True, external_restore)
        self.assertEqual(read_archive(self.repo)["generation"], self.first)

    def test_recovery_verification_fails_on_manifest_flush_errors(self):
        root = self.repo / self.current
        for name in ("manifest.json", "manifest.sha256"):
            def fail_one(fd):
                if os.path.samestat(os.fstat(fd), (root / name).stat()):
                    raise OSError("flush failed")

            with self.subTest(name=name), patch("os.fsync", fail_one):
                with self.assertRaisesRegex(OSError, "flush failed"):
                    operations.verify(root, self.current, sync=True)

    def test_a_bad_pointer_write_does_not_retire_last_good(self):
        previous = (self.repo / "last-good").read_bytes()
        stage = self.repo / ".partial"
        stage.mkdir()
        with patch.object(operations, "write", lambda path, data: path.write_bytes(data[:5])):
            with self.assertRaisesRegex(ValueError, "pointer"):
                operations.promote(self.repo, stage, "20230510T000000Z-" + "0"*32, "0"*64)
        self.assertEqual((self.repo / "last-good").read_bytes(), previous)

    def test_duplicate_unrelated_tags_do_not_block_an_explicit_recovery(self):
        def snapshot(name):
            return dict(id="a"*64, tree="b"*64, tags=["carnet-ready-v1", name, "c"*64])

        items = [snapshot(self.current), snapshot(self.current), snapshot(self.first)]
        with patch.object(remote, "_run", return_value=json.dumps(items)):
            with self.assertRaisesRegex(ValueError, "Ambiguous"):
                remote.select(None)
            with self.assertRaisesRegex(ValueError, "Ambiguous"):
                remote.select(self.current)
            self.assertEqual(remote.select(self.first).generation, self.first)

    def test_an_impossible_date_cannot_win_offsite_selection(self):
        impossible = "20990231T000000Z-" + "a" * 32
        items = [dict(id="a"*64, tree="b"*64, tags=["carnet-ready-v1", name, "c"*64])
                 for name in [self.first, impossible]]
        with patch.object(remote, "_run", return_value=json.dumps(items)):
            with self.assertRaises(ValueError):
                remote.select(None)
            self.assertEqual(remote.select(self.first).generation, self.first)

    def test_foreign_files_symlinks_and_interrupted_jobs_survive(self):
        foreign = self.repo / "notes"
        foreign.mkdir()
        (foreign / "note").write_bytes(b"keep")
        link = self.repo / ("20191010T121212Z-" + "a" * 32)
        link.symlink_to(foreign)
        partial = self.repo / (".partial-" + self.first)
        partial.mkdir()
        self.verified.update([link.name, foreign.name, partial.name, "../notes"])
        self.assertEqual(self.prune(), [self.first, self.second])
        self.assertTrue(partial.is_dir())
        self.assertTrue(link.is_symlink())
        self.assertEqual((foreign / "note").read_bytes(), b"keep")

    def test_altered_generation_with_nested_symlink_is_never_pruned(self):
        dump = self.repo / self.second / "postgres.dump"
        dump.unlink()
        dump.symlink_to(self.repo / self.current / "postgres.dump")
        with self.assertRaisesRegex(ValueError, "regular file"):
            self.prune()
        self.assertTrue(dump.is_symlink())
        read_archive(self.repo, self.first)

    def test_unsafe_limits_and_future_clock_refuse_to_rotate(self):
        for keep, days in [(1, 2), (2, 0), (-1, -1)]:
            with self.assertRaises(ValueError):
                self.prune(keep=keep, days=days)
        self.archive(3, current=True, year=2999)
        with self.assertRaisesRegex(ValueError, "future"):
            self.prune()
        read_archive(self.repo, self.first)
