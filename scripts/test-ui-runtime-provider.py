#!/usr/bin/env python3
"""Scripted model wire contract, not REST/SSE application proof."""
import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('provider', Path(__file__).with_name('ui-runtime-provider.py'))
provider = importlib.util.module_from_spec(spec)
spec.loader.exec_module(provider)


class ToolWireTest(unittest.TestCase):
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
