#!/usr/bin/env python3
"""Opt-in account qualification through LayerAgent and a local model fixture.

GitHub: --github-gh uses the existing gh login, in child environment only.
Atlassian: --atlassian-home points to the isolated OAuth setup directory.
Only identity/site enumeration tools are called. No account data is printed.
"""
import argparse
import http.server
import json
import os
import pathlib
import signal
import subprocess
import tempfile
import threading
import time
import tomllib
import uuid
from system_smoke import UnixHTTPConnection, find_daemon_pid

STATE = {'tool': None, 'connection': None, 'result_ok': False, 'credential': None}


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if STATE['credential']:
            assert STATE['credential'] not in json.dumps(request), 'credential leaked to model'
        results = [m for m in request['messages'] if m['role'] == 'tool']
        if not results:
            delta = {'tool_calls': [{'index': 0, 'id': 'account-check', 'type': 'function', 'function': {
                'name': 'mcp_call', 'arguments': json.dumps({'server': STATE['connection'], 'tool': STATE['tool'], 'arguments': {}})}}]}
            finish = 'tool_calls'
        else:
            content = json.loads(results[-1]['content'])
            STATE['result_ok'] = content.get('untrusted') is True and content.get('result', {}).get('isError') is not True and bool(content.get('result', {}).get('content'))
            delta, finish = {'content': 'Account validation finished.'}, 'stop'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for event in [{'choices': [{'delta': delta, 'finish_reason': None}]}, {'choices': [{'delta': {}, 'finish_reason': finish}], 'usage': {'prompt_tokens': 20, 'completion_tokens': 30}}]:
            self.wfile.write(('data: ' + json.dumps(event) + '\n\n').encode())
        self.wfile.write(b'data: [DONE]\n\n')


def main():
    parser = argparse.ArgumentParser()
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument('--github-gh', action='store_true')
    group.add_argument('--atlassian-home', type=pathlib.Path)
    group.add_argument('--atlassian-login', action='store_true', help='create an isolated OAuth login, then validate the account')
    args = parser.parse_args()
    binary = str(pathlib.Path('target/debug/layeragent').resolve())
    service = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model)
    threading.Thread(target=service.serve_forever, daemon=True).start()
    environment = dict(os.environ)
    with tempfile.TemporaryDirectory(prefix='layeragent-live-account-') as directory:
        root = pathlib.Path(directory)
        home = root / 'state'
        project = root / 'empty-project'
        project.mkdir()
        def cli(*arguments):
            result = subprocess.run([binary, '--home', str(home), *arguments], env=environment, capture_output=True, text=True, timeout=70)
            if result.returncode:
                # Do not dump account responses, subprocess environments or token values.
                raise RuntimeError('LayerAgent live check failed at ' + arguments[0] + '/' + arguments[1])
            return result.stdout
        def api(method, path, value=None):
            conn = UnixHTTPConnection(str(home / 'runtime/default.sock'))
            conn.request(method, path, None if value is None else json.dumps(value), {'content-type': 'application/json', 'idempotency-key': uuid.uuid4().hex})
            response = conn.getresponse()
            data = json.loads(response.read())
            conn.close()
            assert response.status < 300, 'runtime request rejected'
            return data
        try:
            if args.atlassian_login:
                args.atlassian_home = root / 'oauth-state'
                auth_command = [binary, '--home', str(args.atlassian_home), 'mcp']
                subprocess.run([*auth_command, 'add', 'atlassian-check', '--workspace', str(project), '--url', 'https://mcp.atlassian.com/v2/mcp', '--trust-remote-account'], check=True)
                login = [*auth_command, 'oauth-login', 'atlassian-check']
                for scope in ('read:me', 'read:account', 'offline_access', 'read:jira:agent-interface', 'search:jira:agent-interface', 'read:confluence:agent-interface', 'search:confluence:agent-interface'):
                    login.extend(['--scope', scope])
                subprocess.run(login, check=True, timeout=360)
            cli('init', '--protocol', 'openai_chat', '--model', 'local-account-fixture', '--base-url', f'http://127.0.0.1:{service.server_port}/v1')
            if args.github_gh:
                token = subprocess.run(['gh', 'auth', 'token', '--hostname', 'github.com'], capture_output=True, text=True, timeout=20, check=True).stdout.strip()
                assert token
                STATE['credential'] = token
                environment['LAYERAGENT_MCP_VALIDATION_TOKEN'] = token
                name = 'github-' + uuid.uuid4().hex
                cli('mcp', 'add', name, '--workspace', str(project), '--url', 'https://api.githubcopilot.com/mcp/', '--trust-remote-account', '--key-env', 'LAYERAGENT_MCP_VALIDATION_TOKEN')
                tool = 'get_me'
            else:
                # Copy only the isolated test profile. OAuth remains in the OS keyring.
                source = args.atlassian_home / 'profiles/default.toml'
                text = source.read_text()
                value = tomllib.loads(text)
                assert set(value) == {'mcp'}, 'only an isolated MCP test profile may be used'
                name = 'atlassian-check'
                grant = value['mcp'][name]['external']
                assert grant['scope'] == {'tenant': 'default', 'principal': 'owner'}
                project = pathlib.Path(grant['workspace'])
                assert project.is_dir() and not any(project.iterdir()), 'live validation uses an empty workspace'
                profiles = home / 'profiles'
                profiles.mkdir(mode=0o700, exist_ok=True)
                (profiles / 'default.toml').write_text(text)
                tool = 'getAccessibleAtlassianResources'
            STATE.update({'connection': name, 'tool': tool})
            report = json.loads(cli('mcp', 'probe', name))
            names = [v['name'] for v in report['catalog']['tools']]
            assert tool in names, 'identity enumeration tool unavailable'
            cli('mcp', 'review', name, '--catalog-sha256', report['catalog_sha256'], '--tool', tool)
            cli('sessions')
            session = api('POST', '/v1/sessions', {'workspace': str(project)})
            task = api('POST', '/v1/tasks', {'session_id': session['id'], 'objective': 'Run the explicitly selected identity/site enumeration check.'})
            task_id = task['id']
            approved = set()
            deadline = time.monotonic() + 90
            while time.monotonic() < deadline:
                for event in api('GET', f'/v1/tasks/{task_id}/events?after=0')['events']:
                    if event['kind'] != 'approval_required':
                        continue
                    data = event['data']
                    approval = data['approval_id']
                    if approval in approved:
                        continue
                    assert data['call']['arguments']['tool'] == tool
                    assert data['call']['arguments']['arguments'] == {}
                    api('POST', f'/v1/tasks/{task_id}/approvals/{approval}', {'allow': True, 'expected_revision': data['expected_revision'], 'arguments_hash': data['arguments_hash']})
                    approved.add(approval)
                task = api('GET', f'/v1/tasks/{task_id}')
                if task['state'] in ('completed', 'failed', 'cancelled', 'blocked'):
                    assert task['state'] == 'completed', 'live task did not complete'
                    break
                time.sleep(.1)
            assert STATE['result_ok'], 'account tool failed or returned no content'
            assert len(approved) == 1
            print(json.dumps({'service': 'github' if args.github_gh else 'atlassian', 'account_tool': tool, 'authenticated_catalog_tools': len(names), 'runtime_approval': 'passed', 'read_operation': 'passed', 'paid_model_calls': 0, 'account_details_recorded': False}))
        finally:
            if args.atlassian_login and args.atlassian_home:
                subprocess.run([binary, '--home', str(args.atlassian_home), 'mcp', 'logout', 'atlassian-check'], capture_output=True, timeout=25)
            pid = find_daemon_pid(home)
            if pid:
                os.kill(pid, signal.SIGTERM)
                for _ in range(100):
                    if find_daemon_pid(home) is None:
                        break
                    time.sleep(.05)
            service.shutdown()
            STATE['credential'] = None


if __name__ == '__main__':
    main()
