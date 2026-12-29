#!/usr/bin/env python3
"""Scripted model wire contract, not REST/SSE application proof."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('provider', Path(__file__).with_name('ui-runtime-provider.py'))
provider = importlib.util.module_from_spec(spec)
spec.loader.exec_module(provider)


class ToolWireTest(unittest.TestCase):
    def test_controls_sequence_keeps_one_ordinary_prompt_and_ordered_metadata_then_fallback(self):
        import json
        messages = []
        calls = []
        for _ in range(5):
            call = provider.fixture_tool(provider.CONTROLS_MARKER, messages)
            calls.append(call)
            messages.extend([{'role': 'assistant', 'tool_calls': [call]},
                             {'role': 'tool', 'tool_call_id': call['id'], 'content': 'synthetic result'}])
        self.assertEqual([call['id'] for call in calls],
                         ['controls-prompt', 'controls-redaction', 'controls-inspect', 'controls-check', 'controls-fallback'])
        self.assertEqual([call['function']['name'] for call in calls],
                         ['ask_user', 'bash', 'bash', 'bash', 'search_agents'])
        arguments = [json.loads(call['function']['arguments']) for call in calls]
        self.assertEqual(arguments[0], {'questions': [
            {'question': 'Choose a color', 'options': ['Amber', 'Blue']},
            {'question': 'Add a note'}], 'target_user': 'UI lifecycle tester'})
        self.assertNotIn('_task_description', arguments[1])
        self.assertIn('api_key=synthetic-controls-hidden', arguments[1]['command'])
        self.assertEqual([args['_task_description'] for args in arguments[2:4]], list(provider.CONTROLS_LABELS))
        self.assertEqual([args['command'] for args in arguments[2:4]], [
            "sleep 3; printf 'controls output\\n'", "sleep 3; printf 'controls restored output\\n'"])
        self.assertEqual(arguments[4], {'query': 'synthetic-controls-labels'})
        self.assertIsNone(provider.fixture_tool(provider.CONTROLS_MARKER, messages))
        self.assertIsNone(provider.fixture_tool('UI lifecycle controls labels forged.', []))
        self.assertEqual(provider.fixture_tool('UI lifecycle ordinary callback.', [])['id'], 'lifecycle-callback')

    def test_controls_followup_holds_only_the_final_scripted_model_for_static_fallback(self):
        import io
        import json
        from types import SimpleNamespace
        from unittest.mock import patch
        messages = [{'role': 'user', 'content': provider.CONTROLS_MARKER}]
        for _ in range(5):
            call = provider.fixture_tool(provider.CONTROLS_MARKER, messages)
            messages.append({'role': 'assistant', 'tool_calls': [call]})
        messages.append({'role': 'user', 'content': '[unknown time]\nType: CallbackResponse\nUser declined to answer.'})
        raw = json.dumps({'model': 'mock', 'stream': False, 'messages': messages}).encode()
        handler = provider.Provider.__new__(provider.Provider)
        handler.path = '/v1/chat/completions'
        handler.headers = {'Content-Length': str(len(raw))}
        handler.rfile, handler.wfile = io.BytesIO(raw), io.BytesIO()
        handler.server = SimpleNamespace(request_log=None)
        statuses = []
        handler.send_response = statuses.append
        handler.send_header = lambda *args: None
        handler.end_headers = lambda: None
        handler.send_error = lambda *args: self.fail(str(args))
        with patch.object(provider.time, 'sleep') as sleep:
            handler.do_POST()
        self.assertEqual(statuses, [200])
        sleep.assert_called_once_with(4)
        self.assertIn(provider.CONTROLS_MARKER, handler.wfile.getvalue().decode())

    def test_ask_fixture_uses_one_real_tool_call_and_holds_only_model_stream(self):
        import io
        import json
        from types import SimpleNamespace
        from unittest.mock import patch
        target = '11111111-2222-4333-8444-555555555555'
        tool = provider.fixture_tool('UI lifecycle asks a2a target:' + target + '.', [])
        self.assertEqual(tool['function']['name'], 'ask_agent')
        # ask_agent resolves an exact title, unlike the REST endpoints' IDs.
        self.assertEqual(json.loads(tool['function']['arguments'])['target_agent'],
                         'UI Ask active agent receiver')
        driver = Path(__file__).with_name('ui-production-asks-runtime.cjs').read_text()
        self.assertIn("create('UI Ask active agent receiver')", driver)
        self.assertNotEqual(json.loads(tool['function']['arguments'])['target_agent'], target)
        self.assertIsNone(provider.fixture_tool('UI lifecycle asks a2a target:' + target + '.',
                                              [{'role': 'assistant', 'tool_calls': [tool]}]))
        request = json.dumps({'model': 'mock', 'stream': True, 'messages': [
            {'role': 'user', 'content': provider.ASK_RECEIVER}]}).encode()
        handler = provider.Provider.__new__(provider.Provider)
        handler.path = '/v1/chat/completions'
        handler.headers = {'Content-Length': str(len(request))}
        handler.rfile, handler.wfile = io.BytesIO(request), io.BytesIO()
        handler.server = SimpleNamespace(request_log=None)
        statuses = []
        handler.send_response = statuses.append
        handler.send_header = lambda *args: None
        handler.end_headers = lambda: None
        handler.send_error = lambda *args: self.fail(str(args))
        def while_held(timeout):
            self.assertEqual(timeout, 60)
            visible = handler.wfile.getvalue().decode()
            frames = [json.loads(line.removeprefix('data: '))
                      for line in visible.splitlines() if line.startswith('data: ')]
            # One short delta is buffered by the real executor, so merely finding
            # a raw sentinel in the wire is not evidence of browser publication.
            self.assertGreaterEqual(len(frames), 4)
            text = ''.join(frame['choices'][0]['delta']['content'] for frame in frames)
            self.assertEqual(text.strip(), provider.ASK_PUBLIC)
            self.assertNotIn(provider.ASK_LATER, text)
            return True
        with patch.object(provider.ASK_RELEASE, 'clear') as clear, \
             patch.object(provider.ASK_RELEASE, 'wait', side_effect=while_held) as wait:
            handler.do_POST()
        clear.assert_called_once()
        wait.assert_called_once()
        self.assertEqual(statuses, [200])
        final_frames = [json.loads(line.removeprefix('data: '))
                        for line in handler.wfile.getvalue().decode().splitlines()
                        if line.startswith('data: ') and line != 'data: [DONE]']
        text = ''.join(frame['choices'][0]['delta']['content'] for frame in final_frames)
        self.assertEqual(text.strip(), provider.ASK_PUBLIC + ' ' + provider.ASK_LATER)
        handler.path = '/__asks/release'
        with patch.object(provider.ASK_RELEASE, 'set') as release:
            handler.do_POST()
        release.assert_called_once()
        self.assertEqual(statuses, [200, 204])

    def test_agent_ask_callback_resumes_only_after_its_scripted_tool_call(self):
        import io
        import json
        from types import SimpleNamespace
        for called in [False, True]:
            with self.subTest(called=called):
                messages = ([{'role': 'assistant', 'tool_calls': [{'id': 'asks-a2a'}]}] if called else [])
                messages.append({'role': 'user', 'content':
                    '[unknown time]\nFrom: fixture (agent:fork)\nType: CallbackResponse\n'
                    '(Response to callback: fixture)\n\n'
                    'Runtime reply retained for: UI lifecycle asks a2a question. '})
                raw = json.dumps({'model': 'mock', 'stream': False, 'messages': messages}).encode()
                handler = provider.Provider.__new__(provider.Provider)
                handler.path = '/v1/chat/completions'
                handler.headers = {'Content-Length': str(len(raw))}
                handler.rfile, handler.wfile = io.BytesIO(raw), io.BytesIO()
                handler.server = SimpleNamespace(request_log=None)
                statuses = []
                handler.send_response = statuses.append
                handler.send_header = lambda *args: None
                handler.end_headers = lambda: None
                handler.send_error = lambda status, *_: statuses.append(status)
                handler.do_POST()
                self.assertEqual(statuses, [200 if called else 400])
                if called:
                    self.assertIn('asks a2a callback received', handler.wfile.getvalue().decode())

    def test_priority_handoff_only_recognizes_exact_adjacent_owned_human_envelopes(self):
        header = '[2026-01-01 01:02:03]\nFrom: UI fixture (human user:1a2b3c4d)\nType: Standard\n'
        slow = header + '\n' + provider.NEXT16_SLOW
        followup = header + '*** PRIORITY MESSAGE ***\n\n' + provider.NEXT16_FOLLOWUP
        captured = slow + '\n' + followup
        self.assertEqual(provider.next16_priority_handoff_body(captured), provider.NEXT16_FOLLOWUP)
        self.assertEqual(provider.next16_priority_handoff_body(captured + '\n'), provider.NEXT16_FOLLOWUP)
        for value in [slow, followup, followup + '\n' + slow,
                      captured + '\nUI lifecycle unrelated.', slow + '\nextra\n' + followup,
                      captured.replace('From: UI fixture (human user:1a2b3c4d)', 'From: OTHER (human user:1a2b3c4d)', 1),
                      captured.replace('*** PRIORITY MESSAGE ***\n', ''),
                      captured.replace(provider.NEXT16_SLOW, 'UI lifecycle next16 labels simple.'),
                      captured.replace('(human user:1a2b3c4d)', '(agent:synthetic)')]:
            self.assertIsNone(provider.next16_priority_handoff_body(value), value)

    def test_captured_priority_wire_uses_real_handler_with_injected_transport_and_clock(self):
        import io
        import json
        from types import SimpleNamespace
        from unittest.mock import patch
        header = '[2026-01-01 01:02:03]\nFrom: UI fixture (human user:1a2b3c4d)\nType: Standard\n'
        slow = header + '\n' + provider.NEXT16_SLOW
        followup = header + '*** PRIORITY MESSAGE ***\n\n' + provider.NEXT16_FOLLOWUP
        for content, expected in [(slow, provider.NEXT16_SLOW), (followup, provider.NEXT16_FOLLOWUP),
                                  (header + '\nUI lifecycle next16 reset seed 2.', 'UI lifecycle next16 reset seed 2.'),
                                  (slow + '\n' + followup, provider.NEXT16_FOLLOWUP),
                                  ([{'type': 'text', 'text': slow}, {'type': 'text', 'text': followup}], provider.NEXT16_FOLLOWUP),
                                  (followup + '\n' + slow, provider.NEXT16_FOLLOWUP),
                                  (header + '\nUI lifecycle next16 labels simple.', 'Inspect synthetic files')]:
            request = json.dumps({'model': 'mock', 'stream': False,
                                  'messages': [{'role': 'user', 'content': content}]}).encode()
            handler = provider.Provider.__new__(provider.Provider)
            handler.path = '/v1/chat/completions'
            handler.headers = {'Content-Length': str(len(request))}
            handler.rfile, handler.wfile = io.BytesIO(request), io.BytesIO()
            handler.server = SimpleNamespace(request_log=None)
            statuses = []
            handler.send_response = statuses.append
            handler.send_header = lambda *args: None
            handler.end_headers = lambda: None
            handler.send_error = lambda status, message: self.fail(str((status, message)))
            with patch.object(provider.time, 'sleep', side_effect=AssertionError('no real delay')):
                handler.do_POST()
            self.assertEqual(statuses, [200])
            message = json.loads(handler.wfile.getvalue())['choices'][0]['message']
            if 'tool_calls' in message:
                self.assertEqual(json.loads(message['tool_calls'][0]['function']['arguments'])['_task_description'], expected)
            else:
                self.assertEqual(message['content'], 'Runtime reply retained for: ' + expected)

    def test_legacy_composition_requires_lifecycle_marker_and_preserves_newline_on_wire(self):
        import io
        import json
        import tempfile
        from types import SimpleNamespace
        from unittest.mock import patch
        header = ('[2026-01-01 01:02:03]\nFrom: UI fixture (human user)\n'
                  'Type: Standard\n*** PRIORITY MESSAGE ***\n\n')
        marker = 'UI lifecycle Synthetic composition fixture'
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / 'requests.jsonl'
            for content, status in [(marker + '\nx', 200), ('Synthetic composition fixture\nx', 400)]:
                with self.subTest(content=content):
                    request = {'model': 'mock', 'stream': True,
                               'messages': [{'role': 'user', 'content': header + content}]}
                    raw = json.dumps(request).encode()
                    handler = provider.Provider.__new__(provider.Provider)
                    handler.path = '/v1/chat/completions'
                    handler.headers = {'Content-Length': str(len(raw))}
                    handler.rfile, handler.wfile = io.BytesIO(raw), io.BytesIO()
                    handler.server = SimpleNamespace(request_log=str(log))
                    statuses = []
                    handler.send_response = statuses.append
                    handler.send_header = lambda *args: None
                    handler.end_headers = lambda: None
                    handler.send_error = lambda code, message: statuses.append(code)
                    with patch.object(provider.time, 'sleep', return_value=None):
                        handler.do_POST()
                    self.assertEqual(statuses, [status])
                    output = handler.wfile.getvalue().decode()
                    if status == 200:
                        frames = [json.loads(line.removeprefix('data: ')) for line in output.splitlines()
                                  if line.startswith('data: ') and line != 'data: [DONE]']
                        text = ''.join(frame['choices'][0]['delta'].get('content', '') for frame in frames)
                        self.assertEqual(text.strip(), 'Runtime reply retained for: ' + marker)
                        self.assertEqual(frames[-1]['choices'][0]['finish_reason'], 'stop')
                        self.assertTrue(output.rstrip().endswith('data: [DONE]'))
                    else:
                        self.assertEqual(output, '')
                    self.assertEqual([json.loads(line) for line in log.read_text().splitlines()],
                                     [{'marker': marker, 'request': {'model': 'mock', 'stream': True,
                                       'messages': [{'role': 'user', 'content': header + marker + '\nx'}]}}])

    def test_admission_receipts_are_written_only_for_scoped_handoff_inputs_after_headers(self):
        import io
        import json
        from types import SimpleNamespace
        from unittest.mock import patch
        saved = io.StringIO()
        class Disk:
            def __enter__(self):
                return saved
            def __exit__(self, *args):
                return False
        handler = provider.Provider.__new__(provider.Provider)
        handler.server = SimpleNamespace(request_log='/synthetic/log')
        with patch('builtins.open', return_value=Disk()) as opened:
            handler.record_priority_admission('UI lifecycle unrelated.', {'messages': []})
            self.assertFalse(opened.called)
            request = {'messages': [{'role': 'user', 'content': provider.NEXT16_SLOW}]}
            handler.record_priority_admission(provider.NEXT16_SLOW, request)
            opened.assert_called_once_with('/synthetic/log', 'a', encoding='utf-8')
        self.assertEqual(json.loads(saved.getvalue()), {'phase': 'accepted', 'marker': provider.NEXT16_SLOW, 'request': request})

    def test_next16_cap_issues_two_fresh_calls_per_round_without_enforcing_the_cap(self):
        import json
        messages = []
        for round_number in range(1, 102):
            calls = provider.fixture_tool('UI lifecycle next16 cap100.', messages)
            self.assertEqual([call['id'] for call in calls],
                             [f'next16-cap-{round_number}-{index}' for index in range(2)])
            frames = list(provider.tool_frames(calls, 'mock'))
            self.assertEqual([len(frame['choices'][0]['delta']['tool_calls'])
                              for frame in frames[:-1]], [1, 1])
            self.assertEqual([frame['choices'][0]['delta']['tool_calls'][0]['index']
                              for frame in frames[:-1]], [0, 1])
            for call in calls:
                self.assertEqual(call['function']['name'], 'search_agents')
                self.assertEqual(json.loads(call['function']['arguments'])['_task_description'],
                                 'Inspect active agents')
            messages.append({'role': 'assistant', 'tool_calls': calls})
            messages.extend({'role': 'tool', 'tool_call_id': call['id'], 'content': '[]'}
                            for call in calls)
        self.assertEqual(len([message for message in messages if message['role'] == 'assistant']), 101)
        self.assertEqual(sum(message['role'] == 'tool' for message in messages), 202)
        tail = messages[-3:]
        self.assertEqual(provider.fixture_tool('UI lifecycle next16 cap100.', tail)[0]['id'],
                         'next16-cap-102-0')

    def test_next16_cap_continuation_requires_canonical_notice_and_prior_user_fixture(self):
        import copy
        marker = {'role': 'user', 'content': 'UI lifecycle next16 cap100.'}
        notice = {'role': 'user', 'content': provider.NEXT16_CAP_NOTICE}
        self.assertEqual(provider.next16_cap_continuation_body([marker, notice]),
                         'UI lifecycle next16 cap summary.')
        continuation = {'role': 'user', 'content':
                        '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'}
        history = [marker, {**notice, 'role': 'assistant'}, continuation]
        self.assertEqual(provider.next16_cap_continuation_body(history),
                         'UI lifecycle next16 cap summary.')
        explicit = {'role': 'user', 'content': 'From: UI fixture user\n\nUI lifecycle next16 cap summary.'}
        self.assertEqual(provider.next16_cap_continuation_body(history[:-1] + [explicit]),
                         'UI lifecycle next16 cap summary.')
        multipart = copy.deepcopy(history)
        multipart[0]['content'] = [{'type': 'text', 'text': marker['content']}]
        multipart[-2]['content'] = [{'type': 'text', 'text': notice['content']}]
        self.assertEqual(provider.next16_cap_continuation_body(multipart),
                         'UI lifecycle next16 cap summary.')
        for messages in [[notice], [{**marker, 'role': 'assistant'}, notice],
                         [{**marker, 'content': 'ordinary task'}, notice],
                         [marker, {**notice, 'content': notice['content'].replace('100', '99')}],
                         [marker, {**notice, 'content': notice['content'] + ' extra'}],
                         [marker, {**notice, 'role': 'assistant'}],
                         [marker, {**notice, 'role': 'system'}, continuation],
                         [explicit], [marker, explicit], [{**notice, 'role': 'assistant'}, explicit],
                         [marker, notice, explicit],
                         [marker, {**notice, 'role': 'assistant', 'content': notice['content'].replace('100', '99')}, explicit],
                         [{**marker, 'role': 'assistant'}, {**notice, 'role': 'assistant'}, explicit],
                         [marker, {**notice, 'role': 'assistant'}, {**explicit, 'role': 'assistant'}],
                         [marker, {**notice, 'role': 'assistant'},
                          {**continuation, 'content': 'ordinary new task'}]]:
            self.assertEqual(provider.next16_cap_continuation_body(messages), '')

    def test_next16_cap_http_continuation_is_separate_plain_model_text(self):
        from http.client import HTTPConnection
        from http.server import ThreadingHTTPServer
        import json
        import threading
        server = ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            def request(messages, stream=False):
                connection = HTTPConnection('127.0.0.1', server.server_port, timeout=3)
                try:
                    connection.request('POST', '/v1/chat/completions', json.dumps({
                        'model': 'mock', 'stream': stream, 'messages': messages}),
                        {'Content-Type': 'application/json'})
                    response = connection.getresponse()
                    return response.status, response.read().decode()
                finally:
                    connection.close()
            marker = {'role': 'user', 'content': 'UI lifecycle next16 cap100.'}
            status, reply = request([marker])
            self.assertEqual(status, 200)
            tool_reply = json.loads(reply)['choices'][0]
            self.assertEqual(tool_reply['finish_reason'], 'tool_calls')
            self.assertEqual(len(tool_reply['message']['tool_calls']), 2)
            history = [marker]
            for _ in range(100):
                calls = provider.fixture_tool(marker['content'], history)
                history.append({'role': 'assistant', 'tool_calls': calls})
                history.extend({'role': 'tool', 'tool_call_id': call['id'], 'content': '[]'}
                               for call in calls)
            notice = {'role': 'user', 'content': provider.NEXT16_CAP_NOTICE}
            status, reply = request(history + [notice], stream=True)
            self.assertEqual(status, 200)
            frames = [json.loads(line.removeprefix('data: ')) for line in reply.splitlines()
                      if line.startswith('data: ') and line != 'data: [DONE]']
            self.assertTrue(reply.rstrip().endswith('data: [DONE]'))
            self.assertTrue(all('tool_calls' not in frame['choices'][0]['delta'] for frame in frames))
            text = ''.join(frame['choices'][0]['delta'].get('content', '') for frame in frames)
            self.assertEqual(text.strip(), 'Completed 100 tool rounds and 200 agent inspections. No tool work remains.')
            self.assertNotIn('Tool call limit reached', text)
            self.assertEqual(frames[-1]['choices'][0]['finish_reason'], 'stop')
            explicit_marker = 'UI lifecycle next16 summary after cap.'
            explicit = {'role': 'user', 'content': 'From: UI fixture user\n\n' + explicit_marker}
            status, reply = request(history + [{**notice, 'role': 'assistant'}, explicit])
            self.assertEqual(status, 200)
            answer = json.loads(reply)['choices'][0]
            self.assertEqual(answer['finish_reason'], 'stop')
            self.assertEqual(answer['message']['role'], 'assistant')
            self.assertNotIn('tool_calls', answer['message'])
            self.assertEqual(answer['message']['content'], 'Runtime reply retained for: ' + explicit_marker)
            self.assertNotIn('Tool call limit reached', answer['message']['content'])
            canonical_explicit = {**explicit, 'content': 'From: UI fixture user\n\nUI lifecycle next16 cap summary.'}
            status, reply = request(history + [{**notice, 'role': 'assistant'}, canonical_explicit])
            self.assertEqual(status, 200)
            summary = json.loads(reply)['choices'][0]
            self.assertEqual(summary['finish_reason'], 'stop')
            self.assertEqual(summary['message']['role'], 'assistant')
            self.assertNotIn('tool_calls', summary['message'])
            self.assertEqual(summary['message']['content'], text.strip())
            self.assertNotIn('Tool call limit reached', summary['message']['content'])
            for messages in [[notice], [{**marker, 'role': 'assistant'}, notice],
                             [marker, {**notice, 'content': notice['content'] + ' extra'}],
                             [marker, canonical_explicit], [{**notice, 'role': 'assistant'}, canonical_explicit],
                             [marker, notice, canonical_explicit],
                             [marker, {**notice, 'role': 'assistant', 'content': notice['content'].replace('100', '99')}, canonical_explicit],
                             [{**marker, 'role': 'assistant'}, {**notice, 'role': 'assistant'}, canonical_explicit],
                             [marker, {**notice, 'role': 'assistant'}, {**canonical_explicit, 'role': 'assistant'}],
                             [{'role': 'user', 'content': 'UI lifecycle next16 cap summary.'}]]:
                with self.subTest(messages=messages):
                    self.assertEqual(request(messages)[0], 400)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_next16_scroll_http_replies_have_distinct_long_reading_paragraphs(self):
        from http.client import HTTPConnection
        from http.server import ThreadingHTTPServer
        import json
        import threading
        server = ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            replies = []
            for index in range(2):
                marker = f'UI lifecycle next16 scroll {index}.'
                connection = HTTPConnection('127.0.0.1', server.server_port, timeout=3)
                try:
                    connection.request('POST', '/v1/chat/completions', json.dumps({
                        'model': 'mock', 'messages': [{'role': 'user', 'content': marker}]}),
                        {'Content-Type': 'application/json'})
                    response = connection.getresponse()
                    self.assertEqual(response.status, 200)
                    message = json.loads(response.read())['choices'][0]['message']
                finally:
                    connection.close()
                self.assertNotIn('tool_calls', message)
                self.assertTrue(message['content'].startswith('Runtime reply retained for: ' + marker))
                paragraphs = message['content'].split('\n\n')[1:]
                self.assertEqual(len(paragraphs), 12)
                self.assertEqual(len(set(paragraphs)), 12)
                self.assertTrue(all(len(paragraph) > 300 for paragraph in paragraphs))
                self.assertTrue(all(paragraph.startswith(f'Next16 scroll {index} paragraph {number:02d}.')
                                    for number, paragraph in enumerate(paragraphs)))
                replies.append(message['content'])
            self.assertNotEqual(*replies)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_next16_description_cases_keep_native_tool_argument_and_call_identity(self):
        import json
        cases = [('simple', 1), ('grouped', 4), ('long', 1), ('missing', 1), ('sensitive', 1)]
        for case, count in cases:
            marker = f'UI lifecycle next16 labels {case}.'
            calls = provider.fixture_tool(marker, [])
            self.assertEqual(len(calls), count)
            frames = list(provider.tool_frames(calls, 'mock'))
            wire = [frame['choices'][0]['delta']['tool_calls'][0] for frame in frames[:-1]]
            self.assertEqual([call['id'] for call in wire], [call['id'] for call in calls])
            self.assertTrue(all(json.loads(call['function']['arguments'])['query'] == 'synthetic-next16-labels' for call in calls))
            self.assertIsNone(provider.fixture_tool(marker, [{'tool_calls': calls}]))
            if case == 'missing':
                self.assertNotIn('_task_description', json.loads(calls[0]['function']['arguments']))
            if case == 'long':
                self.assertGreater(len(json.loads(calls[0]['function']['arguments'])['_task_description']), 64)

    def test_next16_nested_protection_is_in_native_args_not_truncated_task_prose(self):
        from http.client import HTTPConnection
        from http.server import ThreadingHTTPServer
        import json
        import threading
        server = ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for case, secret, payload in [
                ('nested', 'synthetic-nested-hidden',
                 {'purpose': 'mcp_credential', 'value': 'synthetic-nested-hidden'}),
                ('nested-private', 'synthetic-private-hidden',
                 {'response_mode': 'private_artifact', 'body': 'synthetic-private-hidden'}),
            ]:
                marker = f'UI lifecycle next16 labels {case}.'
                calls = provider.fixture_tool(marker, [])
                self.assertEqual(len(calls), 1)
                call = calls[0]
                self.assertTrue(call['id'].startswith('next16-label-'))
                self.assertEqual(call['function']['name'], 'search_agents')
                arguments = json.loads(call['function']['arguments'])
                self.assertEqual(set(arguments), {'query', '_task_description'})
                self.assertIsInstance(arguments['query'], str)
                self.assertEqual(json.loads(arguments['query']), payload)
                self.assertEqual(arguments['_task_description'], f'Use {secret} to inspect data')
                self.assertLessEqual(len(arguments['_task_description']), 64)
                self.assertIsNone(provider.fixture_tool(marker, [{'role': 'assistant', 'tool_calls': calls}]))
                connection = HTTPConnection('127.0.0.1', server.server_port, timeout=3)
                try:
                    connection.request('POST', '/v1/chat/completions', json.dumps({
                        'model': 'mock', 'messages': [
                            {'role': 'user', 'content': marker},
                            {'role': 'assistant', 'tool_calls': calls},
                            {'role': 'tool', 'tool_call_id': call['id'], 'content': '[]'}]}),
                        {'Content-Type': 'application/json'})
                    response = connection.getresponse()
                    self.assertEqual(response.status, 200)
                    reply = json.loads(response.read())['choices'][0]['message']
                finally:
                    connection.close()
                self.assertNotIn('tool_calls', reply)
                self.assertNotIn(secret, reply['content'])
                self.assertIn(marker, reply['content'])
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_next16_pending_schedule_http_targets_once_and_delivers_without_recursion(self):
        from http.client import HTTPConnection
        from http.server import ThreadingHTTPServer
        import json
        import threading
        import time
        server = ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            def request(messages):
                connection = HTTPConnection(*server.server_address, timeout=3)
                try:
                    connection.request('POST', '/v1/chat/completions', json.dumps({
                        'model': 'mock', 'stream': True, 'messages': messages}),
                        {'Content-Type': 'application/json'})
                    response = connection.getresponse()
                    return response.status, response.read().decode()
                finally:
                    connection.close()
            def frames(reply):
                self.assertTrue(reply.rstrip().endswith('data: [DONE]'))
                return [json.loads(line.removeprefix('data: '))['choices'][0]
                        for line in reply.splitlines()
                        if line.startswith('data: ') and line != 'data: [DONE]']
            target = 'a936f503-367f-4625-a4aa-a167d3a20ec4'
            marker = f'UI lifecycle next16 pending schedule target:{target}.'
            delivery = 'UI lifecycle next16 pending schedule delivered.'
            user = {'role': 'user', 'content': 'From: UI fixture user\n\n' + marker}
            before = int(time.time())
            status, reply = request([user])
            after = int(time.time())
            self.assertEqual(status, 200)
            chunks = frames(reply)
            self.assertEqual(chunks[-1]['finish_reason'], 'tool_calls')
            calls = [call for chunk in chunks for call in chunk['delta'].get('tool_calls', [])]
            self.assertEqual(len(calls), 1)
            call = {key: value for key, value in calls[0].items() if key != 'index'}
            self.assertEqual(call['id'], 'next16-pending-schedule')
            self.assertEqual(call['function']['name'], 'create_schedule')
            args = json.loads(call['function']['arguments'])
            self.assertEqual(args['target_agent_id'], target)
            self.assertIs(args['ephemeral'], False)
            self.assertEqual(args['message'], delivery)
            self.assertGreaterEqual(args['fire_at'], before + 5)
            self.assertLessEqual(args['fire_at'], after + 5)
            history = [user, {'role': 'assistant', 'tool_calls': [call]},
                       {'role': 'tool', 'tool_call_id': call['id'], 'content': '{"ok":true}'}]
            prefix = '[trigger:schedule:9a2aec64-3cbb-465e-b0e0-cab644de6451]\n'
            envelopes = [
                '[2026-10-28 19:11:00]\nFrom: SYSTEM\nType: System\n*** PRIORITY MESSAGE ***\n\n',
                '[2026-10-28 19:11:00]\nFrom: UI lifecycle tester (human user)\nType: Standard\n\n',
            ]
            native, human = [{'role': 'user', 'content': envelope + prefix + delivery}
                             for envelope in envelopes]
            plain_cases = [(history, marker), ([{'role': 'user', 'content': delivery}], delivery)]
            for message in [native, human]:
                plain_cases.append(([message], delivery))
                plain_cases.append(([{**message, 'content': [{'type': 'text', 'text': message['content']}]}], delivery))
            plain_cases.append(([native, {'role': 'assistant', 'content':
                                         'Runtime reply retained for: ' + delivery}, human], delivery))
            for messages, expected in plain_cases:
                with self.subTest(expected=expected):
                    status, reply = request(messages)
                    self.assertEqual(status, 200)
                    chunks = frames(reply)
                    self.assertEqual(chunks[-1]['finish_reason'], 'stop')
                    self.assertTrue(all('tool_calls' not in chunk['delta'] for chunk in chunks))
                    text = ''.join(chunk['delta'].get('content', '') for chunk in chunks)
                    self.assertEqual(text.strip(), 'Runtime reply retained for: ' + expected)
            from copy import deepcopy
            continuation = '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'
            for structured in [False, True]:
                failure = f'UI lifecycle next16 management failed:pending-native-{structured}.'
                failed = {'role': 'user', 'content':
                          '[2026-10-29 11:25:28]\nFrom: UI lifecycle tester (human user:1a2b3c4d)\n'
                          'Type: Standard\n*** PRIORITY MESSAGE ***\n\n' + failure}
                system = {'role': 'system', 'content': 'Disposable lifecycle system prompt.'}
                with provider.DAILY_RETRY_LOCK:
                    provider.MANAGEMENT_RETRY_ATTEMPTS.pop(provider.management_marker(failure), None)
                errors = [request([system, failed]) for _ in range(4)]
                self.assertEqual([status for status, _ in errors], [401] * 4)
                self.assertEqual(len({body for _, body in errors}), 1)
                retry = {'role': 'system', 'content': provider.MANAGEMENT_RETRY_NOTICE}
                fatal = {'role': 'system', 'content': provider.MANAGEMENT_TERMINAL_NOTICE}
                trigger_id = ('18b8fb24-35a6-4a85-b08e-66c801f202a6' if structured
                              else '9a2aec64-3cbb-465e-b0e0-cab644de6451')
                current_native = {**native, 'content': native['content'].replace(
                    '9a2aec64-3cbb-465e-b0e0-cab644de6451', trigger_id)}
                delivered_history = [system, failed, retry, fatal, current_native]
                status, reply = request(delivered_history)
                self.assertEqual(status, 200)
                chunks = frames(reply)
                self.assertEqual(chunks[-1]['finish_reason'], 'stop')
                self.assertTrue(all('tool_calls' not in chunk['delta'] for chunk in chunks))
                completed = ''.join(chunk['delta'].get('content', '') for chunk in chunks)
                self.assertEqual(completed, 'Runtime reply retained for: ' + delivery + ' ')
                recovery = delivered_history + [{'role': 'assistant', 'content': completed},
                                                 {'role': 'user', 'content': continuation}]
                if structured:
                    recovery = [{**message, 'content': [{'type': 'text', 'text': message['content']}]}
                                for message in recovery]
                status, reply = request(recovery)
                self.assertEqual(status, 200)
                chunks = frames(reply)
                self.assertEqual(chunks[-1]['finish_reason'], 'stop')
                self.assertTrue(all('tool_calls' not in chunk['delta'] for chunk in chunks))
                self.assertEqual(''.join(chunk['delta'].get('content', '') for chunk in chunks),
                                 'next16 management recovered ')
                with provider.DAILY_RETRY_LOCK:
                    provider.MANAGEMENT_RETRY_ATTEMPTS.pop(provider.management_marker(failure), None)
                mutations = []
                def changed(index, **fields):
                    messages = deepcopy(delivered_history + [
                        {'role': 'assistant', 'content': completed},
                        {'role': 'user', 'content': continuation}])
                    messages[index].update(fields)
                    mutations.append(messages)
                for content in [failed['content'].replace(failure, 'ordinary unknown task'),
                                failed['content'].replace(failure, failure[:-1]),
                                failed['content'] + '\n' + failure,
                                failed['content'].replace('(human user:1a2b3c4d)', '(agent:' + target + ')'),
                                failed['content'].replace('Type: Standard', 'Type: System')]:
                    changed(1, content=content)
                for content in [current_native['content'].replace('From: SYSTEM', 'From: Other (human user)'),
                                current_native['content'].replace('From: SYSTEM', 'From: Other (agent:' + target + ')'),
                                current_native['content'].replace('Type: System', 'Type: Standard'),
                                current_native['content'].replace('*** PRIORITY MESSAGE ***\n', ''),
                                current_native['content'].replace('[trigger:schedule:', '[trigger:unknown:'),
                                current_native['content'].replace(trigger_id, ''),
                                current_native['content'].replace('schedule:', 'schedule:invalid-'),
                                current_native['content'] + '\n' + prefix + delivery,
                                current_native['content'].replace(delivery, 'ordinary unknown task'),
                                current_native['content'].replace(delivery, 'UI lifecycle ordinary callback.')]:
                    changed(4, content=content)
                for content in [completed.rstrip(), completed + ' ', 'wrong completed reply', None,
                                {'text': completed}, [], [{'type': 'text', 'text': 17}],
                                [{'type': 'text', 'text': completed}, {'type': 'image_url', 'image_url': {}}]]:
                    changed(5, content=content)
                for content in [continuation + ' ', continuation.replace('wrap up.', 'do other work.'),
                                'ordinary unknown task', [{'type': 'text', 'text': 17}],
                                [{'type': 'text', 'text': continuation}, {'type': 'unknown'}]]:
                    changed(6, content=content)
                for index in [1, 2, 3, 4]:
                    changed(index, content=[{'type': 'text', 'text':
                            delivered_history[index]['content']}, {'type': 'unknown'}])
                    changed(index, content=[{'type': 'text'}])
                for index, roles in [(1, ['assistant', 'system']), (2, ['user', 'tool']),
                                     (3, ['user', 'assistant', 'tool']),
                                     (4, ['assistant', 'system', 'tool']),
                                     (5, ['user', 'system', 'tool', 'developer']),
                                     (6, ['assistant', 'system', 'tool'])]:
                    for role in roles:
                        changed(index, role=role)
                changed(2, content='unrelated system message')
                changed(3, content='unrelated system message')
                changed(2, content=provider.MANAGEMENT_TERMINAL_NOTICE)
                changed(3, content=provider.MANAGEMENT_RETRY_NOTICE)
                changed(5, tool_calls=[call])
                changed(5, tool_calls=[])
                changed(5, function_call=call['function'])
                for index in [1, 2, 3, 4, 5]:
                    messages = deepcopy(delivered_history + [
                        {'role': 'assistant', 'content': completed},
                        {'role': 'user', 'content': continuation}])
                    del messages[index]
                    mutations.append(messages)
                for extra in [{'role': 'user', 'content': 'unrelated user message'},
                              {'role': 'tool', 'tool_call_id': call['id'], 'content': '{"ok":true}'},
                              current_native]:
                    messages = deepcopy(delivered_history + [
                        {'role': 'assistant', 'content': completed}, extra,
                        {'role': 'user', 'content': continuation}])
                    mutations.append(messages)
                messages = deepcopy(delivered_history + [
                    {'role': 'assistant', 'content': completed},
                    {'role': 'user', 'content': continuation}])
                messages[4], messages[5] = messages[5], messages[4]
                mutations.append(messages)
                for messages in mutations:
                    if structured:
                        messages = [{**message, 'content': [{'type': 'text', 'text': message['content']}]}
                                    if isinstance(message.get('content'), str) else message
                                    for message in messages]
                    with self.subTest(structured=structured, mutation=messages[1:]):
                        self.assertEqual(request(messages)[0], 400)
            for malformed in [marker[:-1], marker + ' extra', marker.replace('target:', 'target: '),
                              marker.replace(target, 'a936f503-367f-4625-a4aa-a167d3a20ecg'),
                              marker.replace(target, target.replace('-', '')),
                              marker.replace(target, 'a936f503--67f-4625-a4aa-a167d3a20ec4'),
                              marker.replace(target, ''),
                              'UI lifecycle next16 pending schedule unknown.',
                              'UI lifecycle next16 pending schedule delivered. extra',
                              'ordinary unknown task']:
                for content in [malformed] + [envelope + prefix + malformed for envelope in envelopes]:
                    with self.subTest(content=content):
                        self.assertEqual(request([{'role': 'user', 'content': content}])[0], 400)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)
            with provider.DAILY_RETRY_LOCK:
                for structured in [False, True]:
                    provider.MANAGEMENT_RETRY_ATTEMPTS.pop(
                        f'next16 management failed:pending-native-{structured}.', None)

    def test_next16_peer_http_sends_normal_and_priority_once_with_native_envelopes(self):
        from http.client import HTTPConnection
        from http.server import ThreadingHTTPServer
        import json
        import threading
        server = ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            def request(messages):
                connection = HTTPConnection(*server.server_address, timeout=3)
                try:
                    connection.request('POST', '/v1/chat/completions', json.dumps({
                        'model': 'mock', 'messages': messages}), {'Content-Type': 'application/json'})
                    response = connection.getresponse()
                    data = response.read().decode()
                    return response.status, json.loads(data)['choices'][0] if response.status == 200 else None
                finally:
                    connection.close()
            target = 'a936f503-367f-4625-a4aa-a167d3a20ec4'
            sender = '09b19644-965d-4893-82bb-2a8147b30659'
            human = '[2026-10-28 19:11:00]\nFrom: UI lifecycle tester (human user:1a2b3c4d)\nType: Standard\n\n'
            system = '[2026-10-28 19:11:00]\nFrom: SYSTEM\nType: System\n*** PRIORITY MESSAGE ***\n\n'
            peer = f'[2026-10-28 19:11:00]\nFrom: UI peer A (agent:{sender})\nType: Standard\n'
            history = []
            ids = []
            for mode, priority in [('normal', False), ('priority', True)]:
                marker = f'UI lifecycle next16 peer {mode} target:{target}.'
                delivered = f'UI lifecycle next16 peer {mode} delivered:{target}.'
                user = {'role': 'user', 'content': human + marker}
                history.append(user)
                status, choice = request(history)
                self.assertEqual(status, 200)
                self.assertEqual(choice['finish_reason'], 'tool_calls')
                calls = choice['message']['tool_calls']
                self.assertEqual(len(calls), 1)
                call = calls[0]
                self.assertEqual(call['id'], f'next16-peer-{mode}-{target}')
                self.assertEqual(call['function']['name'], 'send_message')
                arguments = json.loads(call['function']['arguments'])
                self.assertEqual(arguments, {'to_agent': target, 'payload': delivered, 'priority': priority})
                self.assertIs(arguments['priority'], priority)
                ids.append(call['id'])
                history.extend([{'role': 'assistant', 'tool_calls': calls},
                                {'role': 'tool', 'tool_call_id': call['id'], 'content': '{"ok":true}'}])
                status, reply = request(history)
                self.assertEqual(status, 200)
                self.assertEqual(reply['finish_reason'], 'stop')
                self.assertNotIn('tool_calls', reply['message'])
                self.assertEqual(reply['message']['content'], 'Runtime reply retained for: ' + marker)
                history.append(reply['message'])
                peer_envelope = peer + ('*** PRIORITY MESSAGE ***\n' if priority else '') + '\n'
                for envelope in [peer_envelope, human, system]:
                    for content in [envelope + delivered, [{'type': 'text', 'text': envelope + delivered}]]:
                        with self.subTest(mode=mode, content=content):
                            status, reply = request([{'role': 'user', 'content': content}])
                            self.assertEqual(status, 200)
                            self.assertEqual(reply['finish_reason'], 'stop')
                            self.assertNotIn('tool_calls', reply['message'])
                            self.assertEqual(reply['message']['content'], 'Runtime reply retained for: ' + delivered)
            self.assertEqual(len(set(ids)), 2)
            marker = f'UI lifecycle next16 peer normal target:{target}.'
            for malformed in [marker[:-1], marker + ' extra', marker.replace('normal', 'urgent'),
                              marker.replace('normal', 'NORMAL'), marker.replace('target:', 'target: '),
                              marker.replace('target:', 'unknown:'), marker.replace(target, ''),
                              marker.replace(target, target.replace('-', '')),
                              marker.replace(target, 'a936f503-367f-4625-a4aa-a167d3a20ecg'),
                              'UI lifecycle next16 peer unknown.',
                              'UI lifecycle next16 peer normal delivered:not-a-uuid.']:
                for envelope in ['', human, system, peer + '\n']:
                    with self.subTest(malformed=malformed, envelope=envelope):
                        self.assertEqual(request([{'role': 'user', 'content': envelope + malformed}])[0], 400)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_next16_trigger_uses_real_one_shot_schedule_and_does_not_recreate_it(self):
        import json
        import time
        before = int(time.time())
        call = provider.fixture_tool('UI lifecycle next16 trigger.', [])
        self.assertEqual(call['function']['name'], 'create_schedule')
        args = json.loads(call['function']['arguments'])
        self.assertFalse(args['ephemeral'])
        self.assertEqual(args['message'], 'UI lifecycle next16 trigger.')
        self.assertGreaterEqual(args['fire_at'], before + 2)
        self.assertIsNone(provider.fixture_tool(args['message'], [{'tool_calls': [call]}]))

    def test_next16_group_alias_has_five_calls_three_described_and_two_bare(self):
        import json
        calls = provider.fixture_tool('UI lifecycle next16 labels.', [])
        self.assertEqual(len(calls), 5)
        args = [json.loads(call['function']['arguments']) for call in calls]
        self.assertEqual(sum('_task_description' in arg for arg in args), 3)
        self.assertNotIn('_task_description', args[3])
        self.assertGreater(len(args[1]['_task_description']), 200)

    def test_management_recovery_counters_are_isolated_per_explicit_case(self):
        attempts = {}
        for name in ['first', 'second']:
            marker = f'next16 management failed:{name}.'
            for _ in range(4):
                self.assertTrue(provider.management_retry_rejected(marker, attempts))
        for name in ['first', 'second']:
            marker = f'next16 management failed:{name}.'
            self.assertFalse(provider.management_retry_rejected(marker, attempts))
            messages = [{'role':'user', 'content':marker},
                        {'role':'system','content':provider.MANAGEMENT_RETRY_NOTICE},
                        {'role':'system','content':provider.MANAGEMENT_TERMINAL_NOTICE},
                        {'role':'user','content':'[The previous turn ended without a reply. Continue where you left off, or wrap up.]'}]
            self.assertEqual(provider.management_retry_continuation_body(messages), marker)
        for _ in range(2):
            self.assertTrue(provider.management_retry_rejected('next16 management failed', attempts))
        self.assertFalse(provider.management_retry_rejected('next16 management healthy', attempts))

    def test_management_browser_marker_aliases_recover_without_changing_counters(self):
        attempts = {}
        for marker in ['UI lifecycle next16 management failed:alias.',
                       'UI lifecycle next16 management failed:another.']:
            for _ in range(4):
                self.assertTrue(provider.management_retry_rejected(marker, attempts))
            self.assertFalse(provider.management_retry_rejected(marker, attempts))
            messages = [{'role':'user', 'content':marker},
                        {'role':'system','content':provider.MANAGEMENT_RETRY_NOTICE},
                        {'role':'system','content':provider.MANAGEMENT_TERMINAL_NOTICE},
                        {'role':'user','content':'[The previous turn ended without a reply. Continue where you left off, or wrap up.]'}]
            self.assertEqual(provider.management_retry_continuation_body(messages), marker)
        self.assertTrue(provider.management_retry_rejected('UI lifecycle next16 management failed.', attempts))
        self.assertEqual(provider.management_marker('UI lifecycle next16 management running.'), 'next16 management running')
        self.assertTrue(provider.management_reconnect_rejected('UI lifecycle next16 management reconnecting.', attempts))
        self.assertFalse(provider.management_reconnect_rejected('UI lifecycle next16 management reconnecting.', attempts))

    def test_management_fatal_and_recovery_reach_provider_wire_and_request_receipt(self):
        import http.client
        import json
        import tempfile
        import threading
        server = provider.ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        with tempfile.TemporaryDirectory() as directory:
            server.request_log = str(Path(directory) / 'synthetic-requests.jsonl')
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                with provider.DAILY_RETRY_LOCK:
                    provider.MANAGEMENT_RETRY_ATTEMPTS.clear()
                def request(marker, system='UI-REWRITTEN-BODY'):
                    connection = http.client.HTTPConnection(*server.server_address, timeout=5)
                    try:
                        connection.request('POST', '/v1/chat/completions', json.dumps({'model':'mock', 'stream':False,
                            'messages':[{'role':'system','content':system}, {'role':'user','content':marker}]}), {'Content-Type':'application/json'})
                        response = connection.getresponse()
                        return response.status, response.read().decode()
                    finally:
                        connection.close()
                for marker in ['next16 management failed:first.', 'next16 management failed:second.']:
                    errors = [request(marker) for _ in range(4)]
                    self.assertEqual([status for status, _ in errors], [401] * 4)
                    self.assertEqual(len({body for _, body in errors}), 1)
                    status, body = request(marker)
                    self.assertEqual(status, 200)
                    self.assertIn('next16 management recovered', body)
                self.assertEqual(request('next16 management healthy')[0], 200)
                for _ in range(4):
                    self.assertEqual(request('UI lifecycle next16 management failed:browser.')[0], 401)
                self.assertEqual(request('UI lifecycle next16 management failed:browser.')[0], 200)
                self.assertEqual(request('UI lifecycle next16 management reconnecting.')[0], 503)
                from unittest.mock import patch
                with patch.object(provider.time, 'sleep') as delay:
                    self.assertEqual(request('UI lifecycle next16 management reconnecting.')[0], 200)
                    self.assertEqual(request('UI lifecycle next16 management running.')[0], 200)
                    self.assertEqual([call.args for call in delay.call_args_list], [(25,), (25,)])
                seed = ('[SKILL EXECUTION: ui-next16-generated]\n--- PROCEDURE ---\n'
                        'UI-REWRITTEN-BODY. Human rewrite of the full skill body.\nSecond line survives.')
                self.assertEqual(request('Execute the skill now.', system=seed)[0], 200)
                self.assertEqual(request('Ordinary non-fixture request.')[0], 400)
                rows = [json.loads(line) for line in Path(server.request_log).read_text().splitlines()]
                self.assertEqual(len(rows), 20)
                self.assertTrue(all(row['request']['messages'][0]['content'] == 'UI-REWRITTEN-BODY' for row in rows[:-1]))
                for start in [0, 5, 11]:
                    self.assertTrue(all(row['request'] == rows[start]['request']
                                        for row in rows[start:start + 4]))
                self.assertEqual(rows[-1]['marker'], 'UI lifecycle next16 rewritten skill.')
                self.assertEqual(rows[-1]['request']['messages'][0]['content'], seed)
            finally:
                server.shutdown()
                server.server_close()
                thread.join(timeout=2)
                with provider.DAILY_RETRY_LOCK:
                    provider.MANAGEMENT_RETRY_ATTEMPTS.clear()

    def test_management_peer_manual_retry_accepts_only_exact_sanitized_history(self):
        from copy import deepcopy
        from http.client import HTTPConnection
        import json
        import threading
        server = provider.ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            def request(messages):
                connection = HTTPConnection(*server.server_address, timeout=3)
                try:
                    connection.request('POST', '/v1/chat/completions', json.dumps({
                        'model': 'mock', 'messages': messages}), {'Content-Type': 'application/json'})
                    response = connection.getresponse()
                    return response.status, response.read().decode()
                finally:
                    connection.close()
            source = '09b19644-965d-4893-82bb-2a8147b30659'
            target = 'a936f503-367f-4625-a4aa-a167d3a20ec4'
            stamp = '[2026-10-28 19:11:00]\n'
            for mode in ['normal', 'priority']:
                for structured in [False, True]:
                    marker = f'UI lifecycle next16 management failed:peer-{mode}-{structured}.'
                    initial = [{'role': 'system', 'content': 'Disposable lifecycle system prompt.'},
                               {'role': 'user', 'content': stamp + 'From: UI lifecycle tester (human user)\n'
                                + 'Type: Standard\n\n' + marker}]
                    errors = [request(initial) for _ in range(4)]
                    self.assertEqual([status for status, _ in errors], [401] * 4)
                    self.assertEqual(len({body for _, body in errors}), 1)
                    delivered = f'UI lifecycle next16 peer {mode} delivered:{target}.'
                    banner = '*** PRIORITY MESSAGE ***\n' if mode == 'priority' else ''
                    context = initial + [
                        {'role': 'system', 'content': provider.MANAGEMENT_RETRY_NOTICE},
                        {'role': 'system', 'content': provider.MANAGEMENT_TERMINAL_NOTICE},
                        {'role': 'user', 'content': stamp + f'From: UI next16 peer {mode} source (agent:{source})\n'
                         + 'Type: Standard\n' + banner + '\n' + delivered},
                        {'role': 'assistant', 'content': 'Runtime reply retained for: ' + delivered + ' '},
                        {'role': 'user', 'content': '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'}]
                    def wire(messages):
                        return [{**message, 'content': [{'type': 'text', 'text': message['content']}]}
                                if structured and isinstance(message.get('content'), str) else message
                                for message in messages]
                    status, reply = request(wire(context))
                    self.assertEqual(status, 200)
                    self.assertEqual(json.loads(reply)['choices'][0]['message']['content'],
                                     'next16 management recovered')
                    mutations = []
                    for index, changes in [
                            (1, {'content': initial[1]['content'].replace('(human user)', '(agent:' + source + ')')}),
                            (2, {'content': provider.MANAGEMENT_RETRY_NOTICE.replace('connection failed', 'returned HTTP 401')}),
                            (3, {'content': provider.MANAGEMENT_TERMINAL_NOTICE + ' '}),
                            (3, {'content': '[Provider error: Web stream error for model mock. Body: raw401]'}),
                            (4, {'role': 'system'}),
                            (4, {'content': context[4]['content'].replace('(agent:' + source + ')', '(human user)')}),
                            (4, {'content': context[4]['content'].replace('source', 'other')}),
                            (4, {'content': context[4]['content'].replace(source, 'invalid')}),
                            (4, {'content': context[4]['content'].replace(f'peer {mode} delivered', 'peer urgent delivered')}),
                            (5, {'content': context[5]['content'].rstrip()}),
                            (5, {'tool_calls': []}),
                            (5, {'tool_call_id': 'unexpected-call'}),
                            (5, {'function_call': {}}),
                            (6, {'role': 'assistant'})]:
                        changed = deepcopy(context)
                        changed[index].update(changes)
                        mutations.append(changed)
                    for extra in [context[4], {'role': 'user', 'content': 'ordinary non-fixture task'}]:
                        mutations.append(context[:-1] + [extra, context[-1]])
                    mutations.append(context[:3] + context[4:])
                    for changed in mutations:
                        with self.subTest(mode=mode, structured=structured, history=changed):
                            self.assertEqual(request(wire(changed))[0], 400)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)
            with provider.DAILY_RETRY_LOCK:
                provider.MANAGEMENT_RETRY_ATTEMPTS.clear()

    def test_native_executor_connection_failure_notices_recover_without_status_guessing(self):
        from copy import deepcopy
        # Native Executor + this HTML-error provider yields these exact notices,
        # even though its wire response is HTTP 401. Do not infer notice text from status.
        marker = 'UI lifecycle next16 management failed:native-direct.'
        context = [
            {'role': 'user', 'content': '[2026-10-30 04:34:55]\nFrom: UI lifecycle tester (human user)\n'
             + 'Type: Standard\n\n' + marker},
            {'role': 'system', 'content': '[Provider error: LLM error: Provider connection failed. '
             + 'Retrying — the partial reply was discarded.]'},
            {'role': 'system', 'content': '[Provider error: Provider connection failed. '
             + 'The turn could not be completed.]'},
            {'role': 'user', 'content': '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'}]
        self.assertEqual(provider.management_retry_continuation_body(context), marker)
        for index in [1, 2]:
            for detail in ['Provider returned HTTP 401', 'Provider returned HTTP 403',
                           'Provider authentication unavailable', 'arbitrary provider failure']:
                changed = deepcopy(context)
                changed[index]['content'] = changed[index]['content'].replace('Provider connection failed', detail)
                self.assertIsNone(provider.management_retry_continuation_body(changed))
        changed = deepcopy(context)
        for message in changed[1:3]:
            message['content'] = message['content'].replace('Provider connection failed', 'Provider returned HTTP 401')
        self.assertIsNone(provider.management_retry_continuation_body(changed))

    def test_native_daily_notice_pair_keeps_its_owned_fixture_namespace(self):
        from copy import deepcopy
        marker = 'UI lifecycle daily retry:native-daily.'
        context = [
            {'role': 'user', 'content': '[2026-10-30 04:37:29]\nFrom: UI lifecycle tester (human user)\n'
             + 'Type: Standard\n\n' + marker},
            {'role': 'system', 'content': '[Provider error: LLM error: Provider connection failed. '
             + 'Retrying — the partial reply was discarded.]'},
            {'role': 'system', 'content': '[Provider error: Provider connection failed. '
             + 'The turn could not be completed.]'},
            {'role': 'user', 'content': '[The previous turn ended without a reply. Continue where you left off, or wrap up.]'}]
        self.assertEqual(provider.management_retry_continuation_body(context), '')
        self.assertEqual(provider.daily_retry_continuation_body(context), marker)
        for index, fields in [(0, {'role': 'assistant'}),
                              (0, {'content': context[0]['content'].replace('(human user)', '(agent:synthetic)')}),
                              (0, {'content': context[0]['content'].replace('UI lifecycle tester', 'Other')}),
                              (0, {'content': context[0]['content'] + ' extra'}),
                              (1, {'tool_calls': []}),
                              (2, {'role': 'user'}),
                              (3, {'role': 'assistant'})]:
            changed = deepcopy(context)
            changed[index].update(fields)
            self.assertIsNone(provider.management_retry_continuation_body(changed))

    def test_fixture_failure_count_matches_literal_runtime_retry_policy(self):
        import re
        runtime = Path(__file__).parents[1].joinpath('saturn/src/executor/llm_retry.rs').read_text()
        cap = re.search(r'pub const MAX_AUTOMATIC_RETRIES: u32 = ([0-9]+);', runtime)
        self.assertIsNotNone(cap)
        self.assertEqual(int(cap.group(1)), 3)
        self.assertEqual(provider.FAILURE_ATTEMPTS, 1 + int(cap.group(1)))

    def test_daily_single_and_grouped_tools_keep_call_identity_and_stream_fidelity(self):
        import json
        for marker, expected in [('UI lifecycle daily single tool.', 1), ('UI lifecycle daily grouped tools.', 2)]:
            calls = provider.fixture_tool(marker, [])
            self.assertEqual(len(calls), expected)
            frames = list(provider.tool_frames(calls, 'mock'))
            self.assertEqual([len(frame['choices'][0]['delta']['tool_calls']) for frame in frames[:-1]], [1] * expected)
            self.assertEqual([frame['choices'][0]['delta']['tool_calls'][0]['index'] for frame in frames[:-1]], list(range(expected)))
            self.assertIsNone(provider.fixture_tool(marker, [{'tool_calls': calls}]))
            self.assertTrue(all('sleep ' in json.loads(call['function']['arguments'])['command'] for call in calls))
            if expected == 2:
                # A nonzero shell exit is still a ToolResult::Success; timeout exercises
                # the canonical ToolResult::Error path in tools/bash.rs.
                failed = json.loads(calls[1]['function']['arguments'])
                self.assertEqual(failed['timeout_ms'], 4000)
                self.assertTrue(failed['command'].startswith('sleep 5;'))

    def test_daily_retry_exhausts_four_attempts_per_distinct_marker(self):
        attempts = {}
        self.assertFalse(provider.daily_retry_rejected('ordinary input', attempts))
        self.assertEqual(attempts, {})
        for body in ['UI lifecycle daily retry:first.', 'UI lifecycle daily retry:other.']:
            for _ in range(4):
                self.assertTrue(provider.daily_retry_rejected(body, attempts))
            self.assertFalse(provider.daily_retry_rejected(body, attempts))
            self.assertFalse(provider.daily_retry_rejected(body, attempts))

    def test_retry_continuation_recovers_only_a_prior_user_synthetic_marker(self):
        import copy
        import json
        fixture = json.loads(Path(__file__).with_name('fixtures').joinpath(
            'ui-runtime-daily-retry.json').read_text())
        messages = fixture['messages']
        marker = messages[0]['content'].splitlines()[-1]
        self.assertEqual(provider.daily_retry_continuation_body(messages), marker)
        # The fixture's last turn is the runtime's request-only continuation:
        # executor/utilities.rs::ensure_trailing_user appends CONTINUE_PROMPT.
        import re
        source = Path(__file__).parents[1].joinpath('saturn/src/executor/utilities.rs').read_text()
        prompt = re.search(r'const CONTINUE_PROMPT: &str =\s*"((?:[^"\\]|\\.)*)";', source)
        self.assertIsNotNone(prompt, 'the runtime no longer defines CONTINUE_PROMPT')
        self.assertEqual(messages[-1]['content'], prompt[1])
        for role in ['assistant', 'system']:
            altered = copy.deepcopy(messages)
            altered[0]['role'] = role
            self.assertEqual(provider.daily_retry_continuation_body(altered), '')
        for content in ['ordinary new task', messages[-1]['content'] + ' extra']:
            altered = copy.deepcopy(messages)
            altered[-1]['content'] = content
            self.assertEqual(provider.daily_retry_continuation_body(altered), '')
        self.assertEqual(provider.daily_retry_continuation_body([
            messages[0], {'role': 'user', 'content': 'ordinary new task'}, *messages[1:]]), '')
        self.assertEqual(provider.daily_retry_continuation_body([messages[-1]]), '')

    def test_captured_retry_protocol_first_rejects_then_recovers_over_actual_provider_http(self):
        import copy
        import http.client
        import json
        import threading
        fixture = json.loads(Path(__file__).with_name('fixtures').joinpath(
            'ui-runtime-daily-retry.json').read_text())
        server = provider.ThreadingHTTPServer(('127.0.0.1', 0), provider.Provider)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for text_parts in [False, True]:
                with provider.DAILY_RETRY_LOCK:
                    provider.DAILY_RETRY_ATTEMPTS.clear()
                messages = copy.deepcopy(fixture['messages'])
                marker = messages[0]['content'].splitlines()[-1]
                if text_parts:
                    for message in messages:
                        message['content'] = [{'type': 'text', 'text': message['content']}]
                def request(rows):
                    connection = http.client.HTTPConnection(*server.server_address, timeout=5)
                    try:
                        connection.request('POST', '/v1/chat/completions', json.dumps({
                            'model': 'mock', 'stream': True, 'messages': rows}),
                            {'Content-Type': 'application/json'})
                        response = connection.getresponse()
                        return response.status, response.read().decode()
                    finally:
                        connection.close()
                errors = [request(messages[:1]) for _ in range(4)]
                self.assertEqual([status for status, _ in errors], [400] * 4)
                self.assertEqual(len({body for _, body in errors}), 1)
                self.assertIn('Synthetic daily-driver retry rejection', errors[0][1])
                status, body = request(messages)
                self.assertEqual(status, 200)
                self.assertTrue(body.rstrip().endswith('data: [DONE]'))
                deltas = [json.loads(line.removeprefix('data: ')) for line in body.splitlines()
                          if line.startswith('data: ') and line != 'data: [DONE]']
                reply = ''.join(frame['choices'][0]['delta'].get('content', '') for frame in deltas)
                self.assertIn(marker, reply)
                self.assertEqual(provider.DAILY_RETRY_ATTEMPTS, {marker: 5})
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)
            with provider.DAILY_RETRY_LOCK:
                provider.DAILY_RETRY_ATTEMPTS.clear()

    def test_scroll_handoff_reply_has_seventy_stable_reading_anchors(self):
        paragraphs = provider.scroll_handoff_paragraphs()
        self.assertEqual(len(paragraphs), 70)
        self.assertTrue(all(value.startswith(f'Scroll-reading-{index:02d}. ')
                            for index, value in enumerate(paragraphs)))
        self.assertTrue(all(len(value) > 300 for value in paragraphs))
        self.assertIsNone(provider.fixture_tool('UI lifecycle scroll handoff.', []))

    def test_each_call_is_in_its_own_delta_for_the_openai_stream_consumer(self):
        calls = provider.fixture_tool('UI lifecycle queued pair:target-id.', [])
        frames = list(provider.tool_frames(calls, 'mock'))
        deltas = [frame['choices'][0]['delta']['tool_calls'] for frame in frames[:-1]]
        self.assertEqual([len(delta) for delta in deltas], [1, 1])
        consumed = [delta[0] for delta in deltas]
        self.assertEqual([call['index'] for call in consumed], [0, 1])
        self.assertEqual([call['id'] for call in consumed], ['lifecycle-queue-0', 'lifecycle-queue-1'])
        self.assertEqual(frames[-1]['choices'][0]['finish_reason'], 'tool_calls')
        self.assertIsNone(provider.fixture_tool('UI lifecycle queued pair:target-id.', [{'tool_calls':calls}]))

    def test_long_sidebar_request_uses_the_real_human_question_tool_once(self):
        call = provider.fixture_tool('UI lifecycle sidebar request details.', [])
        self.assertEqual(call['function']['name'], 'ask_user')
        import json
        questions = json.loads(call['function']['arguments'])['questions']
        self.assertGreater(len(questions[0]['question']), 64)
        self.assertEqual(len(questions), 1)
        self.assertNotIn('options', questions[0])
        self.assertIsNone(provider.fixture_tool('UI lifecycle sidebar request details.', [{'tool_calls': [call]}]))

    def test_shortcut_questions_keep_distinct_callbacks_and_one_call_per_delta(self):
        import json
        calls = provider.fixture_tool('UI lifecycle shortcut questions.', [])
        self.assertEqual([call['id'] for call in calls], ['shortcut-first', 'shortcut-second'])
        arguments = [json.loads(call['function']['arguments']) for call in calls]
        self.assertTrue(all(call['function']['name'] == 'ask_user' for call in calls))
        self.assertTrue(all(value['target_user'] == 'UI lifecycle tester' for value in arguments))
        self.assertEqual(arguments[0]['questions'], [
            {'question': 'Shortcut color', 'options': ['Amber', 'Blue']},
            {'question': 'Shortcut note'}])
        self.assertEqual(arguments[1]['questions'], [{'question': 'Other shortcut answer'}])
        frames = list(provider.tool_frames(calls, 'mock'))
        self.assertEqual([len(frame['choices'][0]['delta']['tool_calls']) for frame in frames[:-1]], [1, 1])
        self.assertIsNone(provider.fixture_tool('UI lifecycle shortcut questions.', [{'tool_calls': calls}]))

    def test_shortcut_credential_fixture_has_an_independent_protected_identity(self):
        import json
        call = provider.fixture_tool('UI lifecycle shortcut protected.', [])
        self.assertEqual(call['id'], 'shortcut-protected')
        self.assertEqual(call['function']['name'], 'create_http_integration')
        args = json.loads(call['function']['arguments'])
        self.assertEqual(args['name'], 'Synthetic UI shortcut credential fixture')
        self.assertEqual(args['tool_name'], 'synthetic_ui_shortcut_fixture')
        self.assertEqual(args['auth_kind'], 'bearer')
        self.assertIsNone(provider.fixture_tool('UI lifecycle shortcut protected.', [{'tool_calls': [call]}]))

    def test_sidebar_fork_proof_uses_the_actual_ask_agent_tool_once(self):
        import json
        call = provider.fixture_tool('UI lifecycle sidebar ask target.', [])
        self.assertEqual(call['function']['name'], 'ask_agent')
        args = json.loads(call['function']['arguments'])
        self.assertEqual(args['target_agent'], 'UI sidebar Ask fork target')
        self.assertEqual(args['question'], 'UI lifecycle sidebar ask waiting.')
        self.assertIsNone(provider.fixture_tool('UI lifecycle sidebar ask target.', [{'tool_calls': [call]}]))

    def test_single_tool_has_the_same_terminal_wire_shape(self):
        call = provider.fixture_tool('UI lifecycle tool inspection.', [])
        frames = list(provider.tool_frames(call, 'mock'))
        self.assertEqual(len(frames), 2)
        self.assertEqual(frames[0]['choices'][0]['delta']['tool_calls'][0]['function']['name'], 'bash')
        self.assertEqual(frames[-1]['choices'][0]['delta'], {})

    def test_file_output_uses_canonical_identity_not_transport_instructions(self):
        fallback = ("[File: image.png (image/png) at /data/uploads/image.png — native route instruction]"
                    " middle [File: report.pdf (application/pdf) at /data/uploads/report.pdf — "
                    "extract with `pdftotext '/data/uploads/report.pdf' -`]")
        self.assertEqual(provider.canonical_file_markers(fallback),
                         ['[File: image.png (image/png)]', '[File: report.pdf (application/pdf)]'])
        self.assertEqual(provider.canonical_file_markers('[File: image.png (image/png)]'),
                         ['[File: image.png (image/png)]'])
        self.assertEqual(provider.canonical_file_markers('[attachment:99] [File: malformed]'), [])


if __name__ == '__main__':
    unittest.main()
