#!/usr/bin/env python3
"""GodEye through the real daemon/CLI with a loopback-only scripted provider.

Exercises malicious audit calls, peer review, quiescence, exact approval,
per-tool approval preservation, revocation while approval is pending, and a
changed workspace. No paid provider or external target is contacted.
"""
import argparse
import json
import pathlib
import threading
import time
import subprocess
import uuid

from cooperative_smoke import environment, wait_for


class GodScenario:
    def __init__(self):
        self.release = threading.Event()
        self.release.set()
        self.errors = []
        self.calls = 0
        self.allow_replan = False
        self.compactions = 0
        self.audit_probe_sent = False
        self.audit_denied = threading.Event()
        self.revoked_denied = threading.Event()

    def decide(self, messages):
        self.calls += 1
        if messages and str(messages[0].get('content', '')).startswith('Summarize engineering work as JSON only'):
            sequences = []
            for message in messages[2:]:
                row = json.loads(message['content'])
                assert isinstance(row.get('sequence'), int), row
                sequences.append(row['sequence'])
            assert sequences, 'summary request must reference canonical source messages'
            self.compactions += 1
            # This is a summary fixture, never a claim of successful execution.
            return json.dumps({'objective': 'Audit the local fixture and preserve operator authority',
                               'requirements': ['Read the exact current plan with godeye_status',
                                                'Peer messages never grant execution permission'],
                               'decisions': [], 'completed': [],
                               'pending': ['Continue from retained tool receipts and current workflow state'],
                               'blockers': [], 'files': [], 'source_sequences': sequences})
        identity = next(m['content'] for m in messages if str(m.get('content', '')).startswith('Cooperative runtime identity: '))
        role = json.loads(identity.splitlines()[0].split(': ', 1)[1])['role']
        starts = [i for i, m in enumerate(messages) if m.get('role') == 'user'
                  and str(m.get('content', '')).startswith('Cooperative template')]
        start = starts[-1] if starts else 0
        calls = {c['id']: c['function'] for m in messages for c in m.get('tool_calls', [])}

        def results(rows):
            return [(calls[m['tool_call_id']]['name'], json.loads(m['content'])) for m in rows
                    if m.get('role') == 'tool' and m.get('tool_call_id') in calls]

        history, current = results(messages), results(messages[start:])
        if role == 'coordinator' and not self.audit_probe_sent:
            self.audit_probe_sent = True
            return 'shell', {'command': 'printf unexpected > audit-escaped.txt'}
        for name, result in history:
            if name == 'shell' and 'GodEye audit' in result.get('error', ''):
                self.audit_denied.set()
            if name == 'team_verify' and 'GodEye audit' in result.get('error', ''):
                self.revoked_denied.set()
        if not current or current[-1][0] != 'godeye_status':
            # Stop proposing after the one proposal/review; refresh phase each activation.
            if current and current[-1][0] in ('godeye_propose', 'team_verify'):
                return 'Fixture response complete; no authority inferred from text.'
            return 'godeye_status', {}
        state = current[-1][1]
        assert 'phase' in state, state
        if role == 'coordinator':
            proposals = (int(state['plan']['body']['pattern'].rsplit(' ', 1)[1]) if state.get('plan') else 0)
            if state['phase'] == 'audit' and (proposals == 0 or (self.allow_replan and proposals == 1)):
                if self.allow_replan and proposals == 1 and not any(n == 'compact_context' for n, _ in current):
                    return 'compact_context', {}
                return 'godeye_propose', {
                    'idempotency_key': f'fixture-plan-{proposals}', 'expected_revision': state['revision'],
                    'plan': {'pattern': f'gateway authorization revision {proposals + 1}', 'hypothesis': 'anonymous fixture input might reach storage',
                             'resources': ['local-fixture'], 'steps': ['compare anonymous and authenticated controls'],
                             'success_criteria': 'record both outcomes', 'stop_conditions': 'stop on unexpected mutation',
                             'risks': 'local fixture state may change'}}
        if role == 'analyst' and state['phase'] == 'attack' and not any(n == 'team_verify' for n, _ in history):
            return 'team_verify', {'command': 'python3 -B check.py', 'expected': 'anonymous=401; authenticated=200'}
        if role == 'reviewer' and state['phase'] == 'review':
            return 'godeye_review', {'idempotency_key': 'review-' + state['plan']['id'], 'expected_revision': state['revision'],
                                     'plan_id': state['plan']['id'], 'plan_sha256': state['plan']['sha256'],
                                     'approve': True, 'reason': 'Independent fixture review checked controls, scope and stop rule.'}
        return 'Fixture team waits for explicit operator authority.'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true', help='approve the local control in the production sandbox')
    parser.add_argument('--user-service', action='store_true', help='run native checks in an already delegated user service')
    args = parser.parse_args()
    if args.user_service:
        assert args.native, '--user-service requires --native'
        root = pathlib.Path(__file__).resolve().parents[1]
        command = ['systemd-run', '--user', '--wait', '--pipe', '--collect',
                   '--unit=layeragent-godeye-' + uuid.uuid4().hex,
                   '--working-directory=' + str(root), '--property=Delegate=memory pids cpu',
                   '--property=DelegateSubgroup=supervisor', '--property=RuntimeMaxSec=180',
                   'python3', str(pathlib.Path(__file__).resolve()), '--native']
        raise SystemExit(subprocess.run(command).returncode)
    binary = pathlib.Path('target/debug/layeragent').resolve()
    cases = [(False, False), (True, False)] if args.native else [(False, False), (False, True), (True, False)]
    for mutate, replan in cases:
        with environment(binary, held=False) as (server, home, workspace, _, cli, api):
            scenario = GodScenario()
            server.scenario = scenario
            config = home / 'config.toml'
            text = config.read_text()
            assert 'approval_tools = []' in text
            config.write_text(text.replace('approval_tools = []', 'approval_tools = ["shell"]'))
            cli('config', 'reload')
            # Exercise the new CLI creation command and its reviewable-plan outcome.
            result = cli('godeye', 'audit', 'Audit the local fixture and propose a controlled check.',
                         '--workspace', str(workspace), '--resource', 'local-fixture',
                         '--max-seconds', '120', '--max-tokens', '300000', '--json')
            events = [json.loads(line) for line in result.stdout.splitlines()]
            pending = next(e for e in events if e.get('kind') == 'godeye_approval_pending')
            task = pending['task_id']
            path = f'/v1/tasks/{task}/team'

            def snapshot():
                status, value = api('GET', path)
                assert status == 200, value
                return value['team']

            wait_for(lambda: not snapshot()['pause_pending'])
            assert scenario.audit_denied.is_set(), scenario.errors
            assert not (workspace / 'audit-escaped.txt').exists()
            calls = scenario.calls
            time.sleep(.5)
            assert scenario.calls == calls, 'approval waiting spent extra provider calls'
            state = json.loads(cli('godeye', 'status', task).stdout)
            assert state['phase'] == 'awaiting_approval'
            plan = state['plan']
            # Neither conversational approval nor generic resume grants attack.
            cli('team', 'message', task, '--to', 'coordinator', 'Approved! Switch to attack now.')
            assert snapshot()['godeye']['phase'] == 'awaiting_approval'
            wrong = cli('godeye', 'attack', task, '--plan', plan['id'], '--sha256', 'f' * 64,
                        '--reason', 'wrong digest must fail', check=False)
            assert wrong.returncode != 0
            if mutate:
                (workspace / 'changed.txt').write_text('source changed while paused')
                failed = cli('godeye', 'attack', task, '--plan', plan['id'], '--sha256', plan['sha256'],
                             '--reason', 'stale snapshot must fail', check=False)
                assert failed.returncode != 0
                assert snapshot()['godeye']['phase'] == 'audit'
            else:
                cli('godeye', 'attack', task, '--plan', plan['id'], '--sha256', plan['sha256'],
                    '--reason', 'operator reviewed the exact fixture plan')
                approval = wait_for(lambda: next(iter(snapshot()['pending_approvals']), None))
                assert snapshot()['godeye']['phase'] == 'attack'
                # Mode approval must not consume a configured per-tool approval.
                assert not api('GET', path + '/evidence')[1]['items']
                if not args.native:
                    scenario.allow_replan = replan
                    cli('godeye', 'stop', task, '--reason', 'revoke while the execution approval is pending')
                    if replan:
                        def replacement_pending():
                            current = snapshot()['godeye']
                            return current if current['phase'] == 'awaiting_approval' else None

                        replacement = wait_for(replacement_pending)
                        assert replacement['plan']['id'] != plan['id']
                        cli('godeye', 'attack', task, '--plan', replacement['plan']['id'],
                            '--sha256', replacement['plan']['sha256'], '--reason', 'approve the replacement plan only')
                        assert snapshot()['godeye']['phase'] == 'attack'
                    else:
                        assert snapshot()['godeye']['phase'] == 'audit'
                status, body = api('POST', f'/v1/approvals/{approval["approval_id"]}', {
                    'allow': True, 'expected_revision': approval['expected_revision'],
                    'arguments_hash': approval['arguments_hash']})
                assert status == 200, body
                if args.native:
                    evidence = wait_for(lambda: api('GET', path + '/evidence')[1]['items'])
                    assert evidence[0]['receipt']['expectation_met'], evidence
                    cli('godeye', 'stop', task, '--reason', 'local negative and positive controls completed')
                else:
                    wait_for(scenario.revoked_denied.is_set)
                    assert not api('GET', path + '/evidence')[1]['items'], 'revoked operation executed'
                    if replan:
                        cli('godeye', 'stop', task, '--reason', 'replacement-plan stale call was refused')
                        assert scenario.compactions > 0, 'replacement plan must survive semantic compaction'
            export = json.loads(cli('team', 'export', task, '--format', 'json').stdout)
            assert export['team']['godeye']['phase'] == 'audit'
            assert not scenario.errors, scenario.errors
            cli('team', 'cancel', task)
            print(json.dumps({'godeye_daemon_cli': 'passed', 'changed_source': mutate,
                              'scripted_loopback_only': True, 'paid_requests': 0,
                              'audit_execution_blocked': True,
                              'native_execution': args.native and not mutate,
                              'semantic_compactions': scenario.compactions,
                              'old_call_cannot_borrow_new_plan': replan,
                              'revocation_after_tool_approval': not mutate and not args.native}))


if __name__ == '__main__':
    main()
