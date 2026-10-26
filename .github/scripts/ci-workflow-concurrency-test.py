#!/usr/bin/env python3
"""Exercise the actual workflow concurrency expressions with event fixtures."""
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
TOKEN = re.compile(r"\s*(github\.(?:event_name|ref|run_id)|'[^']*'|==|&&|\|\||true|false)")


def evaluate(expression, context):
    tokens, offset = [], 0
    expression = expression.strip()
    while offset < len(expression):
        match = TOKEN.match(expression, offset)
        if not match:
            raise ValueError('unsupported concurrency expression')
        tokens.append(match[1])
        offset = match.end()
    cursor = 0

    def value():
        nonlocal cursor
        token = tokens[cursor]
        cursor += 1
        if token.startswith('github.'):
            return context[token]
        if token in ('true', 'false'):
            return token == 'true'
        if token.startswith("'"):
            return token[1:-1]
        raise ValueError('expected concurrency value')

    def equal():
        nonlocal cursor
        result = value()
        if cursor < len(tokens) and tokens[cursor] == '==':
            cursor += 1
            right = value()
            result = str(result).casefold() == str(right).casefold()
        return result

    def conjunction():
        nonlocal cursor
        result = equal()
        while cursor < len(tokens) and tokens[cursor] == '&&':
            cursor += 1
            right = equal()
            result = result and right
        return result

    result = conjunction()
    while cursor < len(tokens) and tokens[cursor] == '||':
        cursor += 1
        right = conjunction()
        result = result or right
    if cursor != len(tokens):
        raise ValueError('unconsumed concurrency expression')
    return result


def policy(filename):
    source = (ROOT / '.github/workflows' / filename).read_text()
    block = re.search(r'^concurrency:\n((?:[ \t]+[^\n]*\n)+)', source, re.M)
    if block is None:
        raise ValueError('missing workflow concurrency')
    return dict(line.strip().split(': ', 1) for line in block[1].splitlines())


def run_policy(spec, event, ref, run_id):
    context = {'github.event_name': event, 'github.ref': ref, 'github.run_id': str(run_id)}
    render = lambda text: re.sub(r'\$\{\{(.*?)\}\}', lambda match: str(evaluate(match[1], context)), text)
    group = render(spec['group'])
    cancel = spec['cancel-in-progress']
    cancel = evaluate(cancel[3:-2] if cancel.startswith('${{') else cancel, context)
    return group, cancel


class WorkflowConcurrency(unittest.TestCase):
    def assert_behavior(self, spec):
        first = run_policy(spec, 'pull_request', 'refs/pull/387/merge', 100)
        latest = run_policy(spec, 'pull_request', 'refs/pull/387/merge', 101)
        other_pr = run_policy(spec, 'pull_request', 'refs/pull/388/merge', 102)
        self.assertEqual(first, latest)
        self.assertTrue(latest[1])
        self.assertNotEqual(latest[0], other_pr[0])
        ci_group = run_policy(policy('ci.yml'), 'pull_request', 'refs/pull/387/merge', 101)[0]
        self.assertNotEqual(latest[0], ci_group)
        for event in ('workflow_dispatch', 'push', 'release'):
            old = run_policy(spec, event, 'refs/heads/main', 200)
            new = run_policy(spec, event, 'refs/heads/main', 201)
            self.assertNotEqual(old[0], new[0])
            self.assertFalse(old[1])
            self.assertFalse(new[1])
        manual_pr = run_policy(spec, 'workflow_dispatch', 'refs/pull/387/merge', 101)
        self.assertNotEqual(latest[0], manual_pr[0])
        self.assertFalse(manual_pr[1])

    def test_actual_workflow_cancels_only_superseded_runs_of_the_same_pr(self):
        self.assert_behavior(policy('ui-runtime-browser.yml'))

    def test_colliding_groups_or_changed_cancellation_are_detected(self):
        actual = policy('ui-runtime-browser.yml')
        mutations = [dict(actual, group='ui-${{ github.run_id }}'),
                     dict(actual, group='ui-${{ github.ref }}'),
                     dict(actual, group=policy('ci.yml')['group']),
                     dict(actual, **{'cancel-in-progress': 'true'}),
                     dict(actual, **{'cancel-in-progress': 'false'})]
        for changed in mutations:
            with self.subTest(policy=changed), self.assertRaises(AssertionError):
                self.assert_behavior(changed)

    def test_expression_evaluator_rejects_unsupported_syntax(self):
        with self.assertRaises(ValueError):
            evaluate('github.run_id + 1', {'github.run_id': '100'})


if __name__ == '__main__':
    unittest.main()
