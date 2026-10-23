#!/usr/bin/env python3
"""Scripted OpenAI provider for the disposable real-runtime browser regression."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import time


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
        body = str(latest).rsplit('\n\n', 1)[-1].strip()
        if not body.startswith('UI lifecycle '):
            self.send_error(400, 'Only synthetic lifecycle messages are accepted')
            return
        text = 'Runtime reply retained for: ' + body
        model = request.get('model', 'mock')
        if not request.get('stream'):
            response = json.dumps({'id': 'lifecycle-reply', 'object': 'chat.completion',
                'created': 0, 'model': model,
                'choices': [{'index': 0, 'message': {'role': 'assistant', 'content': text},
                             'finish_reason': 'stop'}],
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
            for piece in text.split(' '):
                frame = {'id': 'lifecycle-reply', 'object': 'chat.completion.chunk',
                    'created': 0, 'model': model,
                    'choices': [{'index': 0, 'delta': {'content': piece + ' '},
                                 'finish_reason': None}]}
                self.wfile.write(('data: ' + json.dumps(frame) + '\n\n').encode())
                self.wfile.flush()
                time.sleep(0.15)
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
