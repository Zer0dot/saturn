#!/usr/bin/env python3
"""Cheap leaf proof for the disposable stored-Scout-artifact fixture."""
import contextlib
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('ui_configuration_seed', ROOT / 'scripts/seed-ui-configuration-fixtures.py')
SEED = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SEED)


class ConfigurationFixtureTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='saturn-ui-seed-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.database = self.root / 'state' / 'saturn.db'
        self.database.parent.mkdir()
        self.skills = self.root / 'skills'
        with sqlite3.connect(self.database) as db:
            for migration in sorted((ROOT / 'saturn/migrations').glob('*.sql')):
                db.executescript(migration.read_text())

    def seed(self, skills=None):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            SEED.seed(self.database, skills)
        return json.loads(output.getvalue())

    def test_canonical_stored_scout_artifact_and_original_fixtures(self):
        receipt = self.seed(self.skills)
        with sqlite3.connect(self.database) as db:
            row = db.execute('SELECT name,description,source_dir,created_by_agent_id,created_at,updated_at FROM skills').fetchone()
            self.assertEqual(row[:4], (SEED.SCOUT_SKILL, 'UI314 generated rewrite fixture', SEED.SCOUT_SKILL, SEED.SCOUT_OWNER))
            attachment = db.execute('SELECT agent_id,skill_name,attached_by,use_count FROM agent_skills').fetchone()
            self.assertEqual(attachment, (SEED.SCOUT_PARENT, SEED.SCOUT_SKILL, 'scout', 0))
            owner = db.execute('SELECT ephemeral_parent_id,is_skill_scout,status,auto_terminate_after_callback FROM agents WHERE id=?', (SEED.SCOUT_OWNER,)).fetchone()
            self.assertEqual(owner, (SEED.SCOUT_PARENT, 1, 'idle', 1))
            self.assertEqual(db.execute('PRAGMA foreign_key_check').fetchall(), [])
            self.assertEqual(db.execute('SELECT count(*) FROM agents').fetchone()[0], 40)
            self.assertEqual(db.execute('SELECT count(*) FROM integrations').fetchone()[0], 6)
            self.assertEqual(db.execute('SELECT count(*) FROM agent_integrations').fetchone()[0], 6)
            for kind in ['schedule', 'watcher']:
                config = json.loads(db.execute('SELECT config FROM integrations WHERE id=?', (f'ui-{kind}-fixture',)).fetchone()[0])
                self.assertIs(config['enabled'], False)
            self.assertEqual(db.execute('SELECT count(*) FROM messages').fetchone()[0], 0)
        fixture = receipt['skill_fixture']
        self.assertEqual(fixture['name'], SEED.SCOUT_SKILL)
        self.assertEqual(fixture['created_by_agent_id'], SEED.SCOUT_OWNER)
        self.assertEqual(fixture['attached_by'], 'scout')
        directory = self.skills / SEED.SCOUT_SKILL
        document = (directory / 'SKILL.md').read_text()
        self.assertIn(SEED.SCOUT_BODY, document)
        # No description/name heuristic can substitute for the real association.
        self.assertNotIn('scout', document.lower())
        sidecar = (directory / '_saturn.yaml').read_text()
        self.assertEqual(sidecar, f'created_by_agent_id: {SEED.SCOUT_OWNER}\ncreated_at: {row[4]}\nupdated_at: {row[5]}\n')
        for name, digest in fixture['files'].items():
            self.assertEqual(hashlib.sha256((directory / name).read_bytes()).hexdigest(), digest)

    def test_default_directory_and_idempotence_preserve_exact_bytes(self):
        first = self.seed()
        files = {p.name: p.read_bytes() for p in (self.skills / SEED.SCOUT_SKILL).iterdir()}
        second = self.seed()
        self.assertEqual(first['skill_fixture'], second['skill_fixture'])
        self.assertEqual(files, {p.name: p.read_bytes() for p in (self.skills / SEED.SCOUT_SKILL).iterdir()})

    def test_refuses_foreign_agents_before_filesystem_writes(self):
        with sqlite3.connect(self.database) as db:
            db.execute("INSERT INTO agents(id,title,last_activity,created_at) VALUES('foreign','Foreign',1,1)")
        with self.assertRaisesRegex(AssertionError, 'fixture-only'):
            self.seed(self.skills)
        self.assertFalse(self.skills.exists())

    def test_never_overwrites_existing_skill_body_or_publishes_partial_sidecar(self):
        directory = self.skills / SEED.SCOUT_SKILL
        directory.mkdir(parents=True)
        document = directory / 'SKILL.md'
        document.write_text('Existing human body; do not overwrite.\n')
        with self.assertRaisesRegex(AssertionError, 'overwrite'):
            self.seed(self.skills)
        self.assertEqual(document.read_text(), 'Existing human body; do not overwrite.\n')
        self.assertFalse((directory / '_saturn.yaml').exists())
        with sqlite3.connect(self.database) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM agents').fetchone()[0], 0)
            self.assertEqual(db.execute('SELECT count(*) FROM skills').fetchone()[0], 0)

    def test_rejects_changed_ownership_without_touching_files(self):
        self.seed(self.skills)
        directory = self.skills / SEED.SCOUT_SKILL
        files = {p.name: p.read_bytes() for p in directory.iterdir()}
        with sqlite3.connect(self.database) as db:
            db.execute('UPDATE skills SET created_by_agent_id=? WHERE name=?', ('ui-fixture-terminated', SEED.SCOUT_SKILL))
        with self.assertRaisesRegex(AssertionError, 'collision'):
            self.seed(self.skills)
        self.assertEqual(files, {p.name: p.read_bytes() for p in directory.iterdir()})

    def test_refuses_symlink_outside_the_owned_skill_directory(self):
        elsewhere = self.root / 'unrelated'
        elsewhere.mkdir()
        self.skills.mkdir()
        (self.skills / SEED.SCOUT_SKILL).symlink_to(elsewhere, target_is_directory=True)
        with self.assertRaisesRegex(AssertionError, 'symlink'):
            self.seed(self.skills)
        self.assertEqual(list(elsewhere.iterdir()), [])


if __name__ == '__main__':
    unittest.main()
