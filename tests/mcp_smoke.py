#!/usr/bin/env python3
"""Real CLI + daemon + approved MCP operations; only loopback fixtures, no paid APIs."""
import http.server
import json
import os
import pathlib
import signal
import subprocess
import tempfile
import threading
import time
import uuid
from mcp_fixture import respond
from system_smoke import UnixHTTPConnection, find_daemon_pid

TOKEN = 'disposable-mcp-fixture-' + uuid.uuid4().hex
COUNTS = {'calls': 0, 'unauthorized': 0, 'authorized': 0}


class Service(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_response(405)
        self.end_headers()

    def do_DELETE(self):
        self.send_response(200)
        self.end_headers()

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if self.path == '/mcp':
            if self.headers.get('Authorization') != 'Bearer ' + TOKEN:
                COUNTS['unauthorized'] += 1
                self.send_response(401)
                self.end_headers()
                return
            COUNTS['authorized'] += 1
            if request.get('method') == 'tools/call':
                COUNTS['calls'] += 1
            response = respond(request)
            self.send_response(202 if response is None else 200)
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            if response is not None:
                self.wfile.write(json.dumps(response).encode())
            return
        assert self.path == '/v1/chat/completions', self.path
        assert TOKEN not in json.dumps(request), 'credential leaked to the model'
        operations = [
            ('mcp_list', {'server': 'fixture'}),
            ('mcp_call', {'server': 'fixture', 'tool': 'echo', 'arguments': {'text': 'MCP verified'}}),
            ('mcp_read_resource', {'server': 'fixture', 'uri': 'fixture://guide'}),
            ('mcp_get_prompt', {'server': 'fixture', 'prompt': 'review', 'arguments': {}}),
        ]
        results = [m for m in request['messages'] if m['role'] == 'tool']
        if len(results) < len(operations):
            name, arguments = operations[len(results)]
            delta = {'tool_calls': [{'index': 0, 'id': 'mcp-' + str(len(results)), 'type': 'function',
                                    'function': {'name': name, 'arguments': json.dumps(arguments)}}]}
            finish = 'tool_calls'
        else:
            assert all('"untrusted":true' in m['content'].replace(' ', '') for m in results), results
            delta, finish = {'content': 'MCP end-to-end verified'}, 'stop'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        events = [{'choices': [{'delta': delta, 'finish_reason': None}]},
                  {'choices': [{'delta': {}, 'finish_reason': finish}], 'usage': {'prompt_tokens': 20, 'completion_tokens': 30}}]
        for event in events:
            self.wfile.write(('data: ' + json.dumps(event) + '\n\n').encode())
        self.wfile.write(b'data: [DONE]\n\n')


def main():
    binary = str(pathlib.Path('target/debug/layeragent').resolve())
    service = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Service)
    threading.Thread(target=service.serve_forever, daemon=True).start()
    endpoint = f'http://127.0.0.1:{service.server_port}'
    with tempfile.TemporaryDirectory(prefix='layeragent-mcp-') as directory:
        root = pathlib.Path(directory)
        home, project = root / 'state', root / 'project'
        project.mkdir()
        environment = {**os.environ, 'MCP_SMOKE_TOKEN': TOKEN}
        def cli(*args, success=True, env=environment):
            result = subprocess.run([binary, '--home', str(home), *args], env=env, capture_output=True, text=True, timeout=30)
            assert (result.returncode == 0) == success, (args, result.stderr)
            assert TOKEN not in result.stdout + result.stderr
            return result.stdout
        def api(method, path, body=None):
            conn = UnixHTTPConnection(str(home / 'runtime/default.sock'))
            conn.request(method, path, None if body is None else json.dumps(body), {'content-type': 'application/json', 'idempotency-key': uuid.uuid4().hex})
            response = conn.getresponse()
            data = json.loads(response.read())
            conn.close()
            assert response.status < 300, (path, response.status, data)
            return data
        try:
            cli('init', '--protocol', 'openai_chat', '--model', 'mcp-fixture', '--base-url', endpoint + '/v1')
            cli('mcp', 'add', 'fixture', '--workspace', str(project), '--url', endpoint + '/mcp', '--trust-remote-account', '--key-env', 'MCP_SMOKE_TOKEN')
            assert not json.loads(cli('mcp', 'list'))[0]['enabled']
            cli('mcp', 'probe', 'fixture', success=False, env={**environment, 'MCP_SMOKE_TOKEN': 'wrong-disposable-token'})
            report = json.loads(cli('mcp', 'probe', 'fixture'))
            assert len(report['catalog']['tools']) == 1
            cli('mcp', 'review', 'fixture', '--catalog-sha256', '0' * 64, success=False)
            cli('mcp', 'review', 'fixture', '--catalog-sha256', report['catalog_sha256'], '--tool', 'echo', '--resource', 'fixture://guide', '--prompt', 'review')
            assert TOKEN not in (home / 'profiles/default.toml').read_text()
            cli('sessions')
            session = api('POST', '/v1/sessions', {'workspace': str(project)})
            task = api('POST', '/v1/tasks', {'session_id': session['id'], 'objective': 'Exercise the four MCP operations.'})
            task_id = task['id']
            approved = set()
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                events = api('GET', f'/v1/tasks/{task_id}/events?after=0')['events']
                for event in events:
                    if event['kind'] == 'approval_required':
                        data = event['data']
                        approval = data['approval_id']
                        if approval in approved:
                            continue
                        assert data['destination']['url'] == endpoint + '/mcp'
                        api('POST', f'/v1/tasks/{task_id}/approvals/{approval}', {'allow': True, 'expected_revision': data['expected_revision'], 'arguments_hash': data['arguments_hash']})
                        approved.add(approval)
                task = api('GET', f'/v1/tasks/{task_id}')
                if task['state'] in ('completed', 'failed', 'blocked', 'cancelled'):
                    assert task['state'] == 'completed', task
                    break
                time.sleep(.05)
            else:
                raise AssertionError('MCP task timed out')
            assert len(approved) == 4, approved
            assert COUNTS['calls'] == 1, COUNTS
            api('POST', '/v1/connections/mcp-fixture/disable', {})
            probed = api('POST', '/v1/connections/mcp-fixture/probe', {})
            assert not probed['enabled'], probed
            cli('mcp', 'disable', 'fixture')
            assert not json.loads(cli('mcp', 'list'))[0]['enabled']
            cli('mcp', 'remove', 'fixture')
            assert not json.loads(cli('mcp', 'list'))
            print(json.dumps({'http_mcp': 'passed', 'bearer_auth': 'passed', 'runtime_approvals': len(approved), 'operations': 4, 'credential_model_isolation': 'passed', 'disabled_probe_preserved': 'passed'}))
        finally:
            pid = find_daemon_pid(home)
            if pid:
                os.kill(pid, signal.SIGTERM)
            service.shutdown()


if __name__ == '__main__':
    main()
