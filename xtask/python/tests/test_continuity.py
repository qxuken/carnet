"""Recovery continuity when different accounts or rooms change concurrently."""
import json
import os
import unittest
from unittest.mock import patch

from carnet_backup import pg

from . import fixture


class Continuity(unittest.TestCase):
    def setUp(self):
        self.s = fixture.Storage()
        self.addCleanup(self.s.doCleanups)
        self.s.setUp()
        self.pointer = self.s.repo / "last-good"

    def inventory(self):
        return pg._inventory(["docker", "exec", "-i", self.s.pg, "psql", "-U", "postgres"])

    def test_new_room_or_unrelated_deletion_cannot_mask_a_lost_note(self):
        self.s.cli("capture")
        first = self.pointer.read_bytes()
        self.s.sql(r"""DELETE FROM records;
            UPDATE accounts SET seq=2;
            INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
            VALUES ('\x01',2,'other',1,0,1,'new note')""")
        self.s.cli("capture", failure="lost live")
        self.assertEqual(self.pointer.read_bytes(), first)
        self.s.sql(r"""INSERT INTO accounts(id,created) VALUES ('\x03',2);
            INSERT INTO removed VALUES ('\x03','notes',123)""")
        self.s.cli("capture", failure="lost live")
        self.assertEqual(self.pointer.read_bytes(), first)
        self.s.sql(r"INSERT INTO removed VALUES ('\x01','notes',124)")
        self.s.cli("capture")
        second = self.pointer.read_bytes()
        self.assertNotEqual(first, second)
        self.s.sql(r"DELETE FROM removed WHERE account='\x01'")
        self.s.cli("capture", failure="lost.*removal")
        self.assertEqual(self.pointer.read_bytes(), second)

    def test_changes_in_other_rooms_cannot_hide_damage(self):
        before = self.inventory()
        self.s.sql("UPDATE records SET span_end=span_end+1")
        with self.assertRaisesRegex(ValueError, "changed PostgreSQL records"):
            pg.check_continuity(before, self.inventory())
        self.s.sql("UPDATE records SET span_end=span_end-1")
        self.s.sql(r"""UPDATE records SET bytes='bad note';
            INSERT INTO accounts(id,created,seq) VALUES ('\x03',2,1);
            INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
            VALUES ('\x03',1,'notes',1,0,1,'new note')""")
        with self.assertRaisesRegex(ValueError, "changed PostgreSQL records"):
            pg.check_continuity(before, self.inventory())
        self.s.sql(r"""UPDATE accounts SET seq=2 WHERE id='\x01';
            INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
            VALUES ('\x01',2,'other',1,0,1,'new note')""")
        with self.assertRaisesRegex(ValueError, "changed PostgreSQL records"):
            pg.check_continuity(before, self.inventory())
        self.s.sql(r"UPDATE records SET bytes='old note' WHERE account='\x01' AND seq=1")
        pg.check_continuity(before, self.inventory())
        self.s.sql(r"INSERT INTO removed VALUES ('\x01','notes',123)")
        with self.assertRaisesRegex(RuntimeError, "removed"):
            self.inventory()

    def test_live_base_and_records_survive_purge_or_rollback(self):
        self.s.sql(r"""UPDATE accounts SET seq=4;
            UPDATE records SET shelved_by=2;
            INSERT INTO bases(account,seq,room,vv,bytes,made_by,at)
            VALUES ('\x01',2,'notes','version','snapshot','device',1);
            INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
            VALUES ('\x01',3,'notes',1,1,2,'more'), ('\x01',4,'notes',1,2,3,'latest')""")
        before = self.inventory()
        self.s.sql("UPDATE bases SET vv='wrong'")
        with self.assertRaisesRegex(ValueError, "changed PostgreSQL bases"):
            pg.check_continuity(before, self.inventory())
        self.s.sql("UPDATE bases SET vv='version', bytes='wrong'")
        with self.assertRaisesRegex(ValueError, "changed PostgreSQL bases"):
            pg.check_continuity(before, self.inventory())
        self.s.sql("UPDATE bases SET bytes='snapshot', verified=true; UPDATE records SET shelved_by=2 WHERE seq=3")
        with self.assertRaisesRegex(ValueError, "lost live records"):
            pg.check_continuity(before, self.inventory())
        self.s.sql("UPDATE records SET shelved_by=0 WHERE seq=3; DELETE FROM bases")
        with self.assertRaisesRegex(ValueError, "lost live base"):
            pg.check_continuity(before, self.inventory())
        self.s.sql("UPDATE records SET shelved_by=0")
        pg.check_continuity(before, self.inventory())
        self.s.sql(r"""UPDATE records SET shelved_by=2 WHERE seq=1;
            INSERT INTO bases(account,seq,room,vv,bytes,made_by,at)
            VALUES ('\x01',2,'notes','version','snapshot','device',1);
            UPDATE bases SET undoable=false; DELETE FROM records WHERE shelved_by>0""")
        pg.check_continuity(before, self.inventory())

    def test_new_delta_cannot_mask_a_changed_base(self):
        self.s.sql(r"""UPDATE accounts SET seq=2;
            UPDATE records SET shelved_by=2;
            INSERT INTO bases(account,seq,room,vv,bytes,made_by,at)
            VALUES ('\x01',2,'notes','version','snapshot','device',1)""")
        before = self.inventory()
        self.s.sql(r"""UPDATE accounts SET seq=3;
            UPDATE bases SET verified=true;
            INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
            VALUES ('\x01',3,'notes',1,1,2,'more')""")
        pg.check_continuity(before, self.inventory())
        self.s.sql("UPDATE bases SET bytes='wrong'")
        with self.assertRaisesRegex(ValueError, "changed PostgreSQL bases"):
            pg.check_continuity(before, self.inventory())
        self.s.sql(r"""UPDATE accounts SET seq=4;
            INSERT INTO bases(account,seq,room,vv,bytes,made_by,at)
            VALUES ('\x01',4,'notes','version','new snapshot','device',2)""")
        with self.assertRaisesRegex(RuntimeError, "multiple live bases"):
            self.inventory()
        self.s.sql("UPDATE bases SET shelved_by=4, bytes='snapshot' WHERE seq=2")
        pg.check_continuity(before, self.inventory())

    def test_legacy_inventory_still_checks_entire_tables(self):
        self.s.cli("capture")
        archive = self.s.repo / json.loads(self.pointer.read_bytes())["generation"]
        legacy = json.loads((archive / "manifest.json").read_bytes())["postgres"]
        del legacy["room_state"]
        pg.drill(archive, legacy)
        env = {k: os.environ[k] for k in ("HOME", "DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG")
               if k in os.environ}
        with patch.dict(os.environ, {**env, **self.s.source}, clear=True):
            pg.check_source(legacy)
            self.s.sql("UPDATE records SET bytes='bad note'")
            with self.assertRaisesRegex(RuntimeError, "changed during backup"):
                pg.check_source(legacy)
