#!/usr/bin/env python3
"""Seed ONLY an empty disposable UI-regression DB after migrations, before browser.

The caller owns container isolation. Refuses any pre-existing nonfixture agents or
integrations; all triggers are disabled and the MCP server must never spawn.
"""
import argparse
import hashlib
import json
from pathlib import Path
import sqlite3
import time


SCOUT_SKILL = 'ui-next16-generated'
SCOUT_PARENT = 'ui-fixture-active'
SCOUT_OWNER = 'ui-next16-scout'
SCOUT_BODY = 'Original generated instructions. Replace this entire body in the UI.\n'
CANVAS = 'default'


def seed_scout_skill(db, skills_dir, now):
    """Synthetic legacy Scout-owned artifact, matching skills_api.rs coverage.

    The live ephemeral Scout owns the sidecar/index; the parent has a scout
    attachment. This is NOT proof that the Scout ran. The runtime still performs
    the human edit, persistence/readback and subsequent invocation. Current
    create_skill attributes new Scout output to its parent; this fixture covers
    the legacy Scout-owned artifact that must remain human-editable too.
    """
    # The skills catalog lives in the host user store (attached as `us`); the
    # attachment stays in this canvas's database.
    assert db.execute("SELECT 1 FROM us.sqlite_master WHERE type='table' AND name='skills'").fetchone(), \
        'the user store has no skills catalog'
    row = db.execute('SELECT source_dir,created_by_agent_id,created_at,updated_at FROM us.skills WHERE name=?',
                     (SCOUT_SKILL,)).fetchone()
    if row:
        assert row[:2] == (SCOUT_SKILL, SCOUT_OWNER), 'refuse a nonfixture skill collision'
        created, updated = row[2:]
    else:
        created = updated = now
    attachment = db.execute('SELECT attached_by FROM agent_skills WHERE agent_id=? AND skill_name=?',
                            (SCOUT_PARENT, SCOUT_SKILL)).fetchone()
    assert attachment is None or attachment == ('scout',), 'refuse a nonfixture skill attachment'
    assert not skills_dir.is_symlink(), 'fixture skills root must not be a symlink'
    directory = skills_dir / SCOUT_SKILL
    assert not directory.is_symlink(), 'fixture skill must not be a symlink'
    document = ('---\nname: ' + SCOUT_SKILL + '\ndescription: UI314 generated rewrite fixture\n---\n\n' + SCOUT_BODY)
    sidecar = f'created_by_agent_id: {SCOUT_OWNER}\ncreated_at: {created}\nupdated_at: {updated}\n'
    files = {'SKILL.md': document, '_saturn.yaml': sidecar}
    # Validate every existing path before publishing either file. Never overwrite
    # a pre-existing skill (including a human rewrite from a previous run).
    for name, text in files.items():
        target = directory / name
        assert not target.is_symlink(), 'fixture skill file must not be a symlink'
        assert not target.exists() or target.read_text() == text, 'refuse to overwrite a nonfixture skill file'
    directory.mkdir(parents=True, exist_ok=True)
    for name, text in files.items():
        target = directory / name
        if not target.exists():
            with target.open('x') as stream:
                stream.write(text)
    db.execute('INSERT OR IGNORE INTO us.skills(name,description,source_dir,created_by_agent_id,created_at,updated_at,created_by_canvas) VALUES(?,?,?,?,?,?,?)',
               (SCOUT_SKILL, 'UI314 generated rewrite fixture', SCOUT_SKILL, SCOUT_OWNER, created, updated, CANVAS))
    db.execute('INSERT OR IGNORE INTO agent_skills(agent_id,skill_name,attached_at,attached_by,use_count) VALUES(?,?,?,?,0)',
               (SCOUT_PARENT, SCOUT_SKILL, created, 'scout'))
    return {'name': SCOUT_SKILL, 'created_by_agent_id': SCOUT_OWNER, 'attached_by': 'scout',
            'skills_dir': str(skills_dir),
            'files': {name: hashlib.sha256((directory / name).read_bytes()).hexdigest() for name in files}}


def seed(db_path, skills_dir=None, user_store=None):
    user_store = user_store or db_path.parent / 'user.db'
    assert db_path.is_file(), 'migrated disposable DB required'
    assert user_store.is_file(), 'the runtime\'s user store required'
    with sqlite3.connect(db_path) as db:
        db.execute('PRAGMA foreign_keys=ON')
        db.execute('ATTACH DATABASE ? AS us', (str(user_store),))
        db.execute('BEGIN IMMEDIATE')
        agents = {row[0] for row in db.execute('SELECT id FROM agents')}
        integrations = {row[0] for row in db.execute('SELECT id FROM integrations')}
        sidebar = {'ui-sidebar-parent'} | {f'ui-sidebar-{kind}-{index}' for kind in ['child', 'root'] for index in range(18)}
        expected_agents = {'ui-fixture-active', 'ui-fixture-terminated', SCOUT_OWNER} | sidebar
        expected_integrations = {f'ui-{kind}-fixture' for kind in ['http', 'mcp', 'schedule', 'watcher', 'webhook', 'orphan']}
        assert agents <= expected_agents and integrations <= expected_integrations, 'not an empty/fixture-only disposable DB'
        assert db.execute('SELECT count(*) FROM messages').fetchone()[0] == 0, 'browser/dispatcher work already started'
        now = int(time.time())
        for agent, title, status in [('ui-fixture-active', 'UI fixture agent', 'idle'), ('ui-fixture-terminated', 'UI terminated fixture agent', 'terminated')]:
            db.execute('INSERT OR IGNORE INTO agents(id,title,status,last_activity,created_at) VALUES(?,?,?,?,?)', (agent, title, status, now, now))
        db.execute('INSERT OR IGNORE INTO agents(id,title,status,model,last_activity,created_at) VALUES(?,?,?,?,?,?)',
                   ('ui-sidebar-parent', '00 Sidebar parent', 'idle', 'mock', now, now))
        for index in range(18):
            for kind, title, parent in [('child', f'Sidebar child {index:02}', 'ui-sidebar-parent'),
                                        ('root', f'ZZ Sidebar root {index:02}', None)]:
                db.execute('INSERT OR IGNORE INTO agents(id,title,status,model,parent_id,last_activity,created_at) VALUES(?,?,?,?,?,?,?)',
                           (f'ui-sidebar-{kind}-{index}', title, 'idle', 'mock', parent, now, now))
        http = {'url':'http://127.0.0.1:8080/health', 'method':'GET', 'headers':{}, 'body_schema':{}, 'auth_kind':'none', 'credential_status':'n_a', 'tool_name':'ui_fixture_http', 'tool_description':'Read a harmless fixture', 'response_mode':'inline', 'max_response_bytes':2097152}
        configs = {
            'http':http,
            'mcp':{'server_target':'ui-regression-never-spawn', 'credential_status':'n_a', 'server_kind':'stdio', 'command':'ui-regression-never-spawn', 'args':['--api-key', 'MCP_ARGUMENT_SENTINEL'], 'env':{'API_KEY':'MCP_ENV_SENTINEL'}, 'env_var_names':[], 'available_tools':['inspect_fixture'], 'status':'error'},
            'schedule':{'cron':'0 0 0 * * *', 'fire_at':None, 'message':'UI schedule message', 'enabled':False, 'ephemeral':True, 'oneshot':False},
            'watcher':{'poll_command':'echo harmless-fixture', 'interval_seconds':60, 'on_fire_message':'UI watcher message', 'timeout_seconds':30, 'enabled':False, 'persistent':False, 'credential_refs':[], 'last_errors_version':1, 'last_errors':['Authorization: Bearer WATCHER_ERROR_SENTINEL'], 'last_poll_output':'Authorization: Bearer WATCHER_OUTPUT_SENTINEL', 'last_poll_outcome':'no_fire', 'last_poll_duration_ms':12, 'consecutive_errors':0},
            'webhook':{'url':'/webhooks/WEBHOOK_URL_SENTINEL', 'context_prefix':'UI webhook context', 'fire_count':2, 'last_received_at':now},
            'orphan':dict(http, tool_name='ui_fixture_orphan', auth_kind='bot', credential_status='missing'),
        }
        for label, config in configs.items():
            identifier = f'ui-{label}-fixture'
            kind = 'http' if label == 'orphan' else label
            title = f'UI {label.upper() if label in ("http", "mcp") else label} fixture'
            db.execute('INSERT OR IGNORE INTO integrations(id,kind,node_type,title,config,scope,created_by_kind,created_by_id,webhook_token,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)', (identifier, kind, kind, title, json.dumps(config), 'shared', 'agent', 'ui-fixture-active', 'WEBHOOK_URL_SENTINEL' if kind == 'webhook' else None, now, now))
            if label != 'orphan':
                targets = ['ui-fixture-active', 'ui-fixture-terminated'] if label == 'http' else ['ui-fixture-active']
                for target in targets:
                    db.execute('INSERT OR IGNORE INTO agent_integrations(id,agent_id,integration_id,created_at) VALUES(?,?,?,?)', (f'{identifier}-{target}', target, identifier, now))
        db.execute('INSERT OR IGNORE INTO agents(id,title,status,model,last_activity,created_at,ephemeral_parent_id,is_skill_scout,auto_terminate_after_callback,idle_timeout_secs) VALUES(?,?,?,?,?,?,?,?,?,?)',
                   (SCOUT_OWNER, 'UI generated skill owner', 'idle', 'mock', now, now, SCOUT_PARENT, 1, 1, 0))
        owner = db.execute('SELECT ephemeral_parent_id,is_skill_scout,status,auto_terminate_after_callback FROM agents WHERE id=?', (SCOUT_OWNER,)).fetchone()
        assert owner == (SCOUT_PARENT, 1, 'idle', 1), 'refuse a nonfixture Scout owner'
        skill_fixture = seed_scout_skill(db, skills_dir or db_path.parent.parent / 'skills', now)
        db.commit()
    print(json.dumps({'configuration_fixture_ids':sorted(expected_integrations), 'active_agent':'ui-fixture-active', 'terminated_agent':'ui-fixture-terminated', 'all_triggers_disabled':True, 'sidebar_agents':sorted(sidebar), 'skill_fixture':skill_fixture}))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--disposable-ui-fixture', action='store_true', required=True)
    parser.add_argument('--skills-root', '--skills-dir', dest='skills_root', type=Path, help='isolated runtime skills directory; defaults to DB sibling ../skills')
    parser.add_argument('--user-store', type=Path, help='host user store holding the skills catalog; defaults to DB sibling user.db')
    parser.add_argument('database', type=Path)
    args = parser.parse_args()
    seed(args.database, args.skills_root, args.user_store)
