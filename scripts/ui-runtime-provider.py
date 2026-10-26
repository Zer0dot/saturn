#!/usr/bin/env python3
"""Scripted OpenAI provider for the disposable real-runtime browser regression."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import re
import time


def fixture_tool(body, messages):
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


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        if self.path != '/v1/chat/completions':
            self.send_error(404)
            return
        length = int(self.headers.get('Content-Length', '0'))
        if not 0 < length <= 2 * 1024**2:
            self.send_error(413)
            return
        request = json.loads(self.rfile.read(length))
        messages = request.get('messages', [])
        latest = next((m.get('content', '') for m in reversed(messages)
                       if m.get('role') == 'user'), '')
        if isinstance(latest, list):
            latest = '\n'.join(p.get('text', '') for p in latest if isinstance(p, dict))
        body = next((line.strip() for line in str(latest).splitlines()
                     if line.startswith('UI lifecycle ')), '')
        if not body:
            prior = json.dumps(messages)
            body = next((marker for marker in ['UI lifecycle ordinary callback.',
                        'UI lifecycle protected callback.', 'UI lifecycle sidebar request details.',
                        'UI lifecycle shortcut questions.', 'UI lifecycle shortcut protected.'] if marker in prior), '')
        if not body:
            self.send_error(400, 'Only synthetic lifecycle messages are accepted')
            return
        tool = fixture_tool(body, messages)
        text = 'Runtime reply retained for: ' + body
        if body in ['UI lifecycle long reading transcript.', 'UI lifecycle sidebar fade history.']:
            text += '\n\n' + '\n\n'.join(
                f'### Section-{index:02d}\n\nReading-paragraph-{index:02d}-' + 'durable-reading-' * 8
                for index in range(40))
            text += '\n\n|Name|Value|\n|---|---|\n|Synthetic|Present|\n\n```text\nsynthetic-code-copy\n```'
        if body == 'UI lifecycle scroll handoff.':
            text += '\n\n' + '\n\n'.join(scroll_handoff_paragraphs())
        if body == 'UI lifecycle artifact markers.':
            text += '\n' + '\n'.join(re.findall(r'\[File: [^\]\n]+\]', str(latest)))
        if body == 'UI lifecycle dogfood inline files.':
            markers = canonical_file_markers(str(latest))
            text += '\nBefore ' + ' middle '.join(markers) + ' after'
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
            self.wfile.write(response)
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Cache-Control', 'no-cache')
        self.end_headers()
        try:
            if body in ['UI lifecycle dogfood working delay.', 'UI lifecycle sidebar fade history.']:
                time.sleep(2)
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
                elif body != 'UI lifecycle sidebar fade history.' and not body.startswith('UI lifecycle restoration older Ask '):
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
    args = parser.parse_args()
    ThreadingHTTPServer(('127.0.0.1', args.port), Provider).serve_forever()


if __name__ == '__main__':
    main()
