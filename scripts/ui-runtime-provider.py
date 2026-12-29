#!/usr/bin/env python3
"""Scripted OpenAI provider for the disposable real-runtime browser regression."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import re
import time
import threading


UUID_PATTERN = r'[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}'
NEXT16_PENDING_SCHEDULE_TARGET = re.compile(
    rf'UI lifecycle next16 pending schedule target:({UUID_PATTERN})\.')
NEXT16_PEER = re.compile(
    rf'UI lifecycle next16 peer (normal|priority) (target|delivered):({UUID_PATTERN})\.')


NEXT16_SLOW = 'UI lifecycle next16 priorityslow.'
NEXT16_FOLLOWUP = 'UI lifecycle next16 priorityfollowup.'

ASK_RECEIVER = 'UI lifecycle asks receiver.'
ASK_PUBLIC = 'Ask snapshot public sentinel.'
ASK_LATER = 'Receiver text published after the Ask snapshot.'
ASK_RELEASE = threading.Event()

CONTROLS_MARKER = 'UI lifecycle controls labels.'
CONTROLS_LABELS = ('Inspect active request controls', 'Check restored request state')


def controls_tool(messages):
    seen = {call.get('id') for message in messages if message.get('role') == 'assistant'
            for call in message.get('tool_calls', [])}
    steps = [
        ('prompt', 'ask_user', {'questions': [
            {'question': 'Choose a color', 'options': ['Amber', 'Blue']},
            {'question': 'Add a note'}], 'target_user': 'UI lifecycle tester'}),
        # Credential-bearing input intentionally uses the generic, unlabeled fallback.
        ('redaction', 'bash', {'command': "printf 'api_key=synthetic-controls-hidden\\n'"}),
        ('inspect', 'bash', {'command': "sleep 3; printf 'controls output\\n'",
                             '_task_description': CONTROLS_LABELS[0]}),
        ('check', 'bash', {'command': "sleep 3; printf 'controls restored output\\n'",
                           '_task_description': CONTROLS_LABELS[1]}),
        ('fallback', 'search_agents', {'query': 'synthetic-controls-labels'}),
    ]
    for suffix, name, arguments in steps:
        call_id = 'controls-' + suffix
        if call_id not in seen:
            return {'id': call_id, 'type': 'function', 'function': {
                'name': name, 'arguments': json.dumps(arguments)}}
    return None


# Initial failure plus the runtime's three automatic retries, then manual recovery.
FAILURE_ATTEMPTS = 4
MANAGEMENT_RETRY_NOTICE = ('[Provider error: LLM error: Provider connection failed. '
                           'Retrying — the partial reply was discarded.]')
MANAGEMENT_TERMINAL_NOTICE = ('[Provider error: Provider connection failed. '
                              'The turn could not be completed.]')


def next16_priority_handoff_body(latest):
    """Only the real adjacent Human slow/priority envelopes may change marker selection."""
    stamp = r'\[(?:[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}|unknown time)\]\n'
    first = (stamp + r'From: (?P<sender>[^\n]+ \(human user(?::[^)\n]+)?\))\nType: Standard\n'
             + r'(?:\*\*\* PRIORITY MESSAGE \*\*\*\n)?\n' + re.escape(NEXT16_SLOW))
    second = (stamp + r'From: (?P=sender)\nType: Standard\n'
              + r'\*\*\* PRIORITY MESSAGE \*\*\*\n\n' + re.escape(NEXT16_FOLLOWUP))
    return NEXT16_FOLLOWUP if re.fullmatch(first + r'\s+' + second + r'\s*', latest) else None


def fixture_tool(body, messages):
    if body == CONTROLS_MARKER:
        return controls_tool(messages)
    ask = re.fullmatch(rf'UI lifecycle asks a2a target:({UUID_PATTERN})\.', body)
    if ask:
        if any(call.get('id') == 'asks-a2a' for message in messages
               for call in message.get('tool_calls', [])):
            return None
        return {'id': 'asks-a2a', 'type': 'function', 'function': {
            'name': 'ask_agent', 'arguments': json.dumps({
                'target_agent': 'UI Ask active agent receiver',
                'question': 'UI lifecycle asks a2a question.',
                'expected_wait_secs': 30})}}
    pending_schedule = NEXT16_PENDING_SCHEDULE_TARGET.fullmatch(body)
    if pending_schedule:
        if any(call.get('id') == 'next16-pending-schedule' for message in messages
               for call in message.get('tool_calls', [])):
            return None
        return {'id': 'next16-pending-schedule', 'type': 'function', 'function': {
            'name': 'create_schedule', 'arguments': json.dumps({
                'name': 'Synthetic next16 pending schedule',
                'target_agent_id': pending_schedule.group(1), 'fire_at': int(time.time()) + 5,
                'ephemeral': False, 'message': 'UI lifecycle next16 pending schedule delivered.'})}}
    peer = NEXT16_PEER.fullmatch(body)
    if peer and peer.group(2) == 'target':
        mode, _, target = peer.groups()
        call_id = f'next16-peer-{mode}-{target}'
        if any(call.get('id') == call_id for message in messages
               for call in message.get('tool_calls', [])):
            return None
        return {'id': call_id, 'type': 'function', 'function': {
            'name': 'send_message', 'arguments': json.dumps({
                'to_agent': target, 'payload': f'UI lifecycle next16 peer {mode} delivered:{target}.',
                'priority': mode == 'priority'})}}
    if body == 'UI lifecycle next16 cap100.':
        previous = [int(match.group(1)) for message in messages
                    if message.get('role') == 'assistant'
                    for call in message.get('tool_calls', [])
                    if (match := re.fullmatch(r'next16-cap-([0-9]+)-[01]', call.get('id', '')))]
        round_number = max(previous, default=0) + 1
        return [{'id': f'next16-cap-{round_number}-{index}', 'type': 'function', 'function': {
            'name': 'search_agents', 'arguments': json.dumps({
                'query': 'synthetic-next16-cap', '_task_description': 'Inspect active agents'})}}
                for index in range(2)]
    if body == 'UI lifecycle next16 trigger.':
        if any(call.get('id') == 'next16-schedule' for message in messages
               for call in message.get('tool_calls', [])):
            return None
        return {'id': 'next16-schedule', 'type': 'function', 'function': {
            'name': 'create_schedule', 'arguments': json.dumps({
                'name': 'Synthetic next16 one-shot', 'fire_at': int(time.time()) + 2,
                'message': 'UI lifecycle next16 trigger.', 'ephemeral': False})}}
    if body.startswith('UI lifecycle next16 labels'):
        if any(call.get('id', '').startswith('next16-label-') for message in messages
               for call in message.get('tool_calls', [])):
            return None
        descriptions = {
            'UI lifecycle next16 labels.': ['Inspect configuration', 'Inspect ' + 'synthetic fixture details ' * 12, 'Check active agents', None, None],
            'UI lifecycle next16 labels simple.': ['Inspect synthetic files'],
            'UI lifecycle next16 labels missing.': [None],
            'UI lifecycle next16 labels long.': ['Inspect ' + 'synthetic file details ' * 30],
            'UI lifecycle next16 labels grouped.': ['Inspect configuration', 'Read active agents', 'Check fixture paths', None],
            'UI lifecycle next16 labels sensitive.': ['Inspect api_key=synthetic-next16-hidden-value authorization=Bearer-secret'],
            'UI lifecycle next16 labels nested.': ['Use synthetic-nested-hidden to inspect data'],
            'UI lifecycle next16 labels nested-private.': ['Use synthetic-private-hidden to inspect data'],
        }
        if body not in descriptions:
            return None
        queries = {
            'UI lifecycle next16 labels nested.': {
                'purpose': 'mcp_credential', 'value': 'synthetic-nested-hidden'},
            'UI lifecycle next16 labels nested-private.': {
                'response_mode': 'private_artifact', 'body': 'synthetic-private-hidden'},
        }
        calls = []
        for index, description in enumerate(descriptions[body]):
            arguments = {'query': json.dumps(queries[body]) if body in queries else 'synthetic-next16-labels'}
            if description is not None:
                arguments['_task_description'] = description
            calls.append({'id': f'next16-label-{index}', 'type': 'function', 'function': {
                'name': 'search_agents', 'arguments': json.dumps(arguments)}})
        return calls
    fixtures = {
        'UI lifecycle sidebar ask target.': ('sidebar-ask-target', 'ask_agent', {
            'target_agent': 'UI sidebar Ask fork target',
            'question': 'UI lifecycle sidebar ask waiting.', 'expected_wait_secs': 30}),
        'UI lifecycle dogfood tool-only.': ('dogfood-tool', 'bash', {'command': "sleep 1; printf 'synthetic tool-only work'"}),
        'UI lifecycle sidebar request details.': ('sidebar-request-details', 'ask_user', {
            'questions': [{'question': 'A deliberately long human request preview that must fade beside its request count'}], 'target_user': 'UI lifecycle tester'}),
        'UI lifecycle ordinary callback.': ('lifecycle-callback', 'ask_user', {
            'questions': [{'question': 'Choose a color', 'options': ['Amber', 'Blue']},
                          {'question': 'Add a note'}], 'target_user': 'UI lifecycle tester'}),
        'UI lifecycle tool inspection.': ('lifecycle-inspection', 'bash', {
            'command': "printf 'ordinary synthetic tool stdout\\napi_key=synthetic-hidden-value\\n'; printf 'synthetic tool warning\\n' >&2; exit 3"}),
        'UI lifecycle shortcut protected.': ('shortcut-protected', 'create_http_integration', {
            'name': 'Synthetic UI shortcut credential fixture', 'url': 'https://example.com/',
            'method': 'GET', 'body_schema': {}, 'auth_kind': 'bearer',
            'tool_name': 'synthetic_ui_shortcut_fixture',
            'tool_description': 'Disposable shortcut definition only; never called.'}),
        'UI lifecycle protected callback.': ('lifecycle-protected', 'create_http_integration', {
            'name': 'Synthetic UI credential fixture', 'url': 'https://example.com/',
            'method': 'GET', 'body_schema': {}, 'auth_kind': 'bearer',
            'tool_name': 'synthetic_ui_credential_fixture',
            'tool_description': 'Disposable definition only; never called.'}),
    }
    if body in ['UI lifecycle daily single tool.', 'UI lifecycle daily grouped tools.']:
        if any(call.get('id', '').startswith('daily-tool-') for message in messages
               for call in message.get('tool_calls', [])):
            return None
        calls = [{'id': 'daily-tool-success', 'type': 'function', 'function': {
            'name': 'bash', 'arguments': json.dumps({'command': "sleep 3; printf 'daily synthetic success'"})}}]
        if body == 'UI lifecycle daily grouped tools.':
            calls.append({'id': 'daily-tool-failure', 'type': 'function', 'function': {
                'name': 'bash', 'arguments': json.dumps({'command': "sleep 5; printf 'daily synthetic failure'", 'timeout_ms': 4000})}})
        return calls
    if body == 'UI lifecycle shortcut questions.':
        if any(call.get('id', '').startswith('shortcut-') for message in messages
               for call in message.get('tool_calls', [])):
            return None
        return [{'id': call_id, 'type': 'function', 'function': {'name': 'ask_user',
                 'arguments': json.dumps({'questions': questions,
                                          'target_user': 'UI lifecycle tester'})}}
                for call_id, questions in [
                    ('shortcut-first', [{'question': 'Shortcut color', 'options': ['Amber', 'Blue']},
                                        {'question': 'Shortcut note'}]),
                    ('shortcut-second', [{'question': 'Other shortcut answer'}])]]
    match = re.fullmatch(r'UI lifecycle queued pair:([a-zA-Z0-9_-]+)\.', body)
    if match:
        if any(call.get('id', '').startswith('lifecycle-queue-') for message in messages
               for call in message.get('tool_calls', [])):
            return None
        return [{'id': 'lifecycle-queue-' + str(index), 'type': 'function',
                 'function': {'name': 'send_message', 'arguments': json.dumps({
                     'to_agent': match.group(1), 'payload': payload,
                     'request_callback': callback})}}
                for index, (payload, callback) in enumerate([
                    ('UI lifecycle per-item standard queued.', False),
                    ('UI lifecycle per-item callback queued.', True)])]
    fixture = fixtures.get(body)
    if not fixture:
        return None
    call_id, name, arguments = fixture
    if any(call.get('id') == call_id for message in messages
           for call in message.get('tool_calls', [])):
        return None
    return {'id': call_id, 'type': 'function',
            'function': {'name': name, 'arguments': json.dumps(arguments)}}


def canonical_file_markers(text):
    return [f'[File: {name} ({mime})]' for name, mime in
            re.findall(r'\[File: ([^\]\n]+?) \(([^()\]\n]+)\)', text)]


def tool_frames(tool, model):
    calls = tool if isinstance(tool, list) else [tool]
    for index, call in enumerate(calls):
        yield {'id': 'lifecycle-reply', 'object': 'chat.completion.chunk',
               'created': 0, 'model': model, 'choices': [{'index': 0,
               'delta': {'tool_calls': [{'index': index, **call}]}, 'finish_reason': None}]}
    yield {'id': 'lifecycle-reply', 'object': 'chat.completion.chunk',
           'created': 0, 'model': model, 'choices': [{'index': 0,
           'delta': {}, 'finish_reason': 'tool_calls'}]}


def scroll_handoff_paragraphs():
    return [f'Scroll-reading-{index:02d}. ' + 'Durable response context with stable wrapping. ' * 8
            for index in range(70)]


NEXT16_CAP_NOTICE = 'Tool call limit reached (100 rounds). Stopping tool use. Summarize your progress so far.'


def next16_cap_continuation_body(messages):
    def text(message):
        content = message.get('content', '')
        if isinstance(content, list):
            return '\n'.join(part.get('text', '') for part in content
                             if isinstance(part, dict) and part.get('type') == 'text')
        return content if isinstance(content, str) else ''
    if len(messages) < 2 or messages[-1].get('role') != 'user':
        return ''
    prior = messages[:-1]
    if text(messages[-1]) != NEXT16_CAP_NOTICE:
        continuation = '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'
        explicit = 'UI lifecycle next16 cap summary.' in text(messages[-1]).splitlines()
        if ((text(messages[-1]) != continuation and not explicit)
                or prior[-1].get('role') != 'assistant' or text(prior[-1]) != NEXT16_CAP_NOTICE):
            return ''
        prior = prior[:-1]
    marker = 'UI lifecycle next16 cap100.'
    return 'UI lifecycle next16 cap summary.' if any(
        message.get('role') == 'user' and marker in text(message).splitlines()
        for message in prior) else ''


def daily_retry_continuation_body(messages):
    # executor/utilities.rs::ensure_trailing_user appends this request-only
    # user turn after the persisted System provider-error row. Do not mistake
    # that canonical continuation for a new, non-synthetic user task.
    continuation = '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'
    if not messages or messages[-1].get('role') != 'user':
        return ''
    users = [message.get('content', '') for message in messages
             if message.get('role') == 'user']
    def text(content):
        if isinstance(content, list):
            return '\n'.join(part.get('text', '') for part in content
                             if isinstance(part, dict) and part.get('type') == 'text')
        return content if isinstance(content, str) else ''
    if len(users) < 2 or text(users[-1]) != continuation:
        return ''
    return next((line.strip() for line in text(users[-2]).splitlines()
                 if re.fullmatch(r'UI lifecycle daily retry:[a-zA-Z0-9_-]+\.', line.strip())), '')


def daily_retry_rejected(body, attempts):
    if not re.fullmatch(r'UI lifecycle daily retry:[a-zA-Z0-9_-]+\.', body):
        return False
    attempts[body] = attempts.get(body, 0) + 1
    return attempts[body] <= FAILURE_ATTEMPTS


def management_marker(body):
    marker = body.removeprefix('UI lifecycle ')
    if marker.startswith('next16 management ') and ':' not in marker:
        return marker.removesuffix('.')
    return marker


def management_retry_continuation_body(messages):
    def text(content):
        if isinstance(content, str):
            return content
        if (isinstance(content, list) and content
                and all(isinstance(part, dict) and set(part) == {'type', 'text'}
                        and part['type'] == 'text' and isinstance(part['text'], str)
                        for part in content)):
            return '\n'.join(part['text'] for part in content)
        return None
    if not messages:
        return ''
    context = messages[1:] if messages[0].get('role') == 'system' else messages
    if not context:
        return ''
    continuation = '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'
    stamp = r'\[(?:[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}|unknown time)\]\n'
    failure = r'(?:UI lifecycle )?next16 management failed:[a-zA-Z0-9_-]+\.'
    human = (stamp + r'From: UI lifecycle tester \(human user(?::[^)\n]+)?\)\nType: Standard\n'
             + r'(?:\*\*\* PRIORITY MESSAGE \*\*\*\n)?\n')
    first = text(context[0].get('content')) or ''
    candidate = (re.match(r'(?:' + human + r')?(?:UI lifecycle )?next16 management failed:', first)
                 or (len(context) > 2
                     and text(context[1].get('content')) == MANAGEMENT_RETRY_NOTICE
                     and text(context[2].get('content')) == MANAGEMENT_TERMINAL_NOTICE))
    if not candidate:
        return ''
    last = text(context[-1].get('content'))
    if last != continuation:
        return None if last is None or last.startswith('[The previous turn ended') else ''
    if (any(text(message.get('content')) is None for message in messages)
            or any(key in message for message in messages
                   for key in ('tool_calls', 'tool_call_id', 'function_call'))):
        return None
    roles = [message.get('role') for message in context]
    if (roles[1:3] != ['system', 'system']
            or text(context[1].get('content')) != MANAGEMENT_RETRY_NOTICE
            or text(context[2].get('content')) != MANAGEMENT_TERMINAL_NOTICE):
        return None
    if roles == ['user', 'system', 'system', 'user']:
        # This native notice pair also belongs to the daily-retry fixture.
        # Keep its exact owned-human continuation in that fixture's namespace.
        if re.fullmatch(human + r'UI lifecycle daily retry:[a-zA-Z0-9_-]+\.', first):
            return ''
        match = re.fullmatch(r'(?:' + human + r')?(' + failure + ')', first)
        return match.group(1) if match else None
    if roles != ['user', 'system', 'system', 'user', 'assistant', 'user']:
        return None
    match = re.fullmatch(human + '(' + failure + ')', first)
    delivery = 'UI lifecycle next16 pending schedule delivered.'
    native = (stamp + r'From: SYSTEM\nType: System\n\*\*\* PRIORITY MESSAGE \*\*\*\n\n'
              + rf'\[trigger:schedule:{UUID_PATTERN}\]\n' + re.escape(delivery))
    delivered = text(context[3].get('content'))
    if not re.fullmatch(native, delivered):
        delivery = None
        for mode in ['normal', 'priority']:
            banner = r'\*\*\* PRIORITY MESSAGE \*\*\*\n' if mode == 'priority' else ''
            peer = (stamp + rf'From: UI next16 peer {mode} source \(agent:{UUID_PATTERN}\)\n'
                    + r'Type: Standard\n' + banner + r'\n'
                    + rf'(UI lifecycle next16 peer {mode} delivered:{UUID_PATTERN}\.)')
            peer_match = re.fullmatch(peer, delivered)
            if peer_match:
                delivery = peer_match.group(1)
                break
    if (not match or delivery is None
            or text(context[4].get('content')) != 'Runtime reply retained for: ' + delivery + ' '):
        return None
    return match.group(1)


def management_retry_rejected(body, attempts):
    body = management_marker(body)
    if body == 'next16 management failed':
        return True
    if not re.fullmatch(r'next16 management failed:[a-zA-Z0-9_-]+\.', body):
        return False
    attempts[body] = attempts.get(body, 0) + 1
    return attempts[body] <= FAILURE_ATTEMPTS


def management_reconnect_rejected(body, attempts):
    body = management_marker(body)
    if body != 'next16 management reconnecting':
        return False
    attempts[body] = attempts.get(body, 0) + 1
    return attempts[body] == 1


MANAGEMENT_RETRY_ATTEMPTS = {}

DAILY_RETRY_ATTEMPTS = {}
DAILY_RETRY_LOCK = threading.Lock()

class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def record_priority_admission(self, body, request):
        if (body in (NEXT16_SLOW, NEXT16_FOLLOWUP) or 'UI lifecycle next16 reset seed 2.' in json.dumps(request)) and getattr(self.server, 'request_log', None):
            with DAILY_RETRY_LOCK:
                with open(self.server.request_log, 'a', encoding='utf-8') as log:
                    log.write(json.dumps({'phase': 'accepted', 'marker': body, 'request': request}) + '\n')

    def do_POST(self):
        if self.path == '/__asks/release':
            ASK_RELEASE.set()
            self.send_response(204)
            self.end_headers()
            return
        if self.path != '/v1/chat/completions':
            self.send_error(404)
            return
        length = int(self.headers.get('Content-Length', '0'))
        if not 0 < length <= 2 * 1024**2:
            self.send_error(413)
            return
        request = json.loads(self.rfile.read(length))
        messages = request.get('messages', [])
        management_continuation = management_retry_continuation_body(messages)
        if management_continuation is None:
            self.send_error(400, 'Only synthetic lifecycle messages are accepted')
            return
        compaction = any(m.get('role') == 'system' and
                         'You are a context compaction system.' in str(m.get('content', ''))
                         for m in messages)
        latest = next((m.get('content', '') for m in reversed(messages)
                       if m.get('role') == 'user'), '')
        if isinstance(latest, list):
            latest = '\n'.join(p.get('text', '') for p in latest if isinstance(p, dict))
        cap_continuation = next16_cap_continuation_body(messages)
        tail = messages[-1].get('content', '') if messages else ''
        if isinstance(tail, list):
            tail = '\n'.join(part.get('text', '') for part in tail if isinstance(part, dict))
        invalid_cap_request = (isinstance(tail, str)
                               and 'UI lifecycle next16 cap summary.' in tail.splitlines()
                               and not cap_continuation)
        body = next((line.strip() for line in str(latest).splitlines()
                     if line.startswith(('UI lifecycle ', 'next16 management '))), '')
        body = next16_priority_handoff_body(str(latest)) or body
        if not body:
            body = cap_continuation
        if not body:
            body = daily_retry_continuation_body(messages)
        if not body:
            body = management_continuation
        if (not body and 'Type: CallbackResponse' in str(latest)
                and 'Runtime reply retained for: UI lifecycle asks a2a question.' in str(latest)
                and any(call.get('id') == 'asks-a2a' for message in messages
                        for call in message.get('tool_calls', []))):
            body = 'UI lifecycle asks a2a callback received.'
        if not body:
            prior = json.dumps(messages)
            body = next((marker for marker in ['UI lifecycle ordinary callback.',
                        'UI lifecycle protected callback.', 'UI lifecycle sidebar request details.',
                        'UI lifecycle shortcut questions.', 'UI lifecycle shortcut protected.',
                        CONTROLS_MARKER] if marker in prior), '')
        if not body and any(message.get('role') == 'system'
                            and '[SKILL EXECUTION: ui-next16-generated]' in str(message.get('content', ''))
                            and 'UI-REWRITTEN-BODY.' in str(message.get('content', ''))
                            for message in messages):
            body = 'UI lifecycle next16 rewritten skill.'
        if compaction:
            body = 'UI lifecycle next16 compaction summary.'
        invalid_pending_schedule = (body.startswith('UI lifecycle next16 pending schedule')
                                    and body != 'UI lifecycle next16 pending schedule delivered.'
                                    and not NEXT16_PENDING_SCHEDULE_TARGET.fullmatch(body))
        invalid_peer = body.startswith('UI lifecycle next16 peer') and not NEXT16_PEER.fullmatch(body)
        if (not body or invalid_cap_request or invalid_pending_schedule or invalid_peer
                or (body == 'UI lifecycle next16 cap summary.' and not cap_continuation)):
            self.send_error(400, 'Only synthetic lifecycle messages are accepted')
            return
        if getattr(self.server, 'request_log', None):
            with DAILY_RETRY_LOCK:
                with open(self.server.request_log, 'a', encoding='utf-8') as log:
                    log.write(json.dumps({'marker': body, 'request': request}) + '\n')
        with DAILY_RETRY_LOCK:
            management_reject = management_retry_rejected(body, MANAGEMENT_RETRY_ATTEMPTS)
        if management_reject:
            self.send_error(401, 'Synthetic next16 management fatal error')
            return
        with DAILY_RETRY_LOCK:
            reconnect_reject = management_reconnect_rejected(body, MANAGEMENT_RETRY_ATTEMPTS)
        if reconnect_reject:
            self.send_error(503, 'Synthetic next16 management reconnecting')
            return
        with DAILY_RETRY_LOCK:
            reject = daily_retry_rejected(body, DAILY_RETRY_ATTEMPTS)
        if reject:
            self.send_error(400, 'Synthetic daily-driver retry rejection')
            return
        tool = fixture_tool(body, messages)
        text = 'Runtime reply retained for: ' + body
        if management_marker(body).startswith('next16 management failed:'):
            text = 'next16 management recovered'
        if body == 'UI lifecycle next16 cap summary.':
            text = 'Completed 100 tool rounds and 200 agent inspections. No tool work remains.'
        if compaction:
            text = 'Compaction summary fixture.'
        elif body in ['UI lifecycle next16 compact.', 'UI lifecycle next16 compaction.']:
            text += '\n\n' + ('Synthetic retained conversation context. ' * 400)

        link = re.fullmatch(r'UI lifecycle next16 link ([0-9a-fA-F-]{36})\.', body)
        if link:
            text = f'Target link: [Open target](#saturn/chat/{link.group(1)})'

        if body in ['UI lifecycle long reading transcript.', 'UI lifecycle sidebar fade history.']:
            text += '\n\n' + '\n\n'.join(
                f'### Section-{index:02d}\n\nReading-paragraph-{index:02d}-' + 'durable-reading-' * 8
                for index in range(40))
            text += '\n\n|Name|Value|\n|---|---|\n|Synthetic|Present|\n\n```text\nsynthetic-code-copy\n```'
        if body == 'UI lifecycle scroll handoff.':
            text += '\n\n' + '\n\n'.join(scroll_handoff_paragraphs())
        scroll = re.fullmatch(r'UI lifecycle next16 scroll ([0-9]{1,2})\.', body)
        if scroll:
            text += '\n\n' + '\n\n'.join(
                f'Next16 scroll {scroll.group(1)} paragraph {index:02d}. '
                + f'Synthetic reading anchor {scroll.group(1)}:{index:02d}. ' * 10
                for index in range(12))
        if body == 'UI lifecycle daily working.':
            text += '\n\nSaturn keeps each agent focused on the work that matters, with **clear results** and `inline_code`.'
            text += '\n\n```rust\nfn main() {\n    println!("Ready for the next task");\n}\n```'
            text += '\n\n| Activity | State |\n| --- | --- |\n| Inspect source | Complete |\n| Run regression suite | Pending |'

        if body == 'UI lifecycle artifact markers.':
            text += '\n' + '\n'.join(re.findall(r'\[File: [^\]\n]+\]', str(latest)))
        if body == 'UI lifecycle dogfood inline files.':
            markers = canonical_file_markers(str(latest))
            text += '\nBefore ' + ' middle '.join(markers) + ' after'
        if management_marker(body) in ['next16 management running', 'next16 management reconnecting']:
            time.sleep(25)
        if body == CONTROLS_MARKER and not tool:
            time.sleep(4)
        if body == 'UI lifecycle sidebar ask waiting.':
            time.sleep(8)  # Only the scripted model is held; the actual fork is observable.
        model = request.get('model', 'mock')
        if not request.get('stream'):
            response = json.dumps({'id': 'lifecycle-reply', 'object': 'chat.completion',
                'created': 0, 'model': model,
                'choices': [{'index': 0, 'message': {'role': 'assistant', 'content': None, 'tool_calls': tool if isinstance(tool, list) else [tool]} if tool else {'role': 'assistant', 'content': text},
                             'finish_reason': 'tool_calls' if tool else 'stop'}],
                'usage': {'prompt_tokens': 1, 'completion_tokens': 1, 'total_tokens': 2}}).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(response)))
            self.end_headers()
            self.record_priority_admission(body, request)
            self.wfile.write(response)
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Cache-Control', 'no-cache')
        self.end_headers()
        self.record_priority_admission(body, request)
        try:
            if body == ASK_RECEIVER:
                ASK_RELEASE.clear()
                for content in (ASK_PUBLIC, ASK_LATER):
                    # Publish four real deltas before holding: the runtime batches
                    # four chunks (or 80 bytes) before forwarding to the browser.
                    for piece in content.split(' '):
                        frame = {'id': 'asks-receiver', 'object': 'chat.completion.chunk',
                                 'created': 0, 'model': model, 'choices': [{'index': 0,
                                 'delta': {'content': piece + ' '}, 'finish_reason': None}]}
                        self.wfile.write(('data: ' + json.dumps(frame) + '\n\n').encode())
                        self.wfile.flush()
                    if content == ASK_PUBLIC and not ASK_RELEASE.wait(60):
                        raise TimeoutError('Ask fixture receiver was not explicitly released')
                self.wfile.write(b'data: [DONE]\n\n')
                self.wfile.flush()
                return
            if body == 'UI lifecycle next16 priorityslow.':
                time.sleep(8)
            if body in ['UI lifecycle dogfood working delay.', 'UI lifecycle sidebar fade history.', 'UI lifecycle daily working.']:
                time.sleep(6 if body == 'UI lifecycle daily working.' else 2)
            if tool:
                if body.startswith('UI lifecycle queued pair:'):
                    time.sleep(2)
                for frame in tool_frames(tool, model):
                    self.wfile.write(('data: ' + json.dumps(frame) + '\n\n').encode())
                self.wfile.write(b'data: [DONE]\n\n')
                self.wfile.flush()
                return
            # Leave time to inspect real queued messages while dispatch is paused.
            if body.startswith('UI lifecycle queued pair:'):
                time.sleep(3)
            pieces = (text.split('\n\n') if body == 'UI lifecycle scroll handoff.' else text.split(' '))
            for piece in pieces:
                frame = {'id': 'lifecycle-reply', 'object': 'chat.completion.chunk',
                    'created': 0, 'model': model,
                    'choices': [{'index': 0, 'delta': {'content': piece + ('\n\n' if body == 'UI lifecycle scroll handoff.' else ' ')},
                                 'finish_reason': None}]}
                self.wfile.write(('data: ' + json.dumps(frame) + '\n\n').encode())
                self.wfile.flush()
                if body == 'UI lifecycle scroll handoff.':
                    time.sleep(0.04)
                elif (not body.startswith('UI lifecycle next16 ') or body == 'UI lifecycle next16 priorityfollowup.') and body != 'UI lifecycle sidebar fade history.' and not body.startswith('UI lifecycle restoration older Ask '):
                    time.sleep(0.15)
            if body == 'UI lifecycle scroll handoff.':
                time.sleep(3)
            self.wfile.write(('data: ' + json.dumps({'id': 'lifecycle-reply',
                'object': 'chat.completion.chunk', 'created': 0, 'model': model,
                'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}]})
                + '\n\ndata: [DONE]\n\n').encode())
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--port', required=True, type=int)
    parser.add_argument('--request-log', help='Optional synthetic-provider request JSONL, for disposable local runtime proof')
    args = parser.parse_args()
    server = ThreadingHTTPServer(('127.0.0.1', args.port), Provider)
    server.request_log = args.request_log
    server.serve_forever()


if __name__ == '__main__':
    main()
