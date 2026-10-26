#!/usr/bin/env python3
"""Scripted model wire contract, not REST/SSE application proof."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('provider', Path(__file__).with_name('ui-runtime-provider.py'))
provider = importlib.util.module_from_spec(spec)
spec.loader.exec_module(provider)


class ToolWireTest(unittest.TestCase):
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
