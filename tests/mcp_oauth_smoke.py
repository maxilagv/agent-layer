#!/usr/bin/env python3
"""OAuth loopback + real OS keyring qualification. Opt-in; uses disposable tokens only."""
import base64
import hashlib
import http.server
import json
import os
import pathlib
import queue
import subprocess
import tempfile
import threading
import urllib.parse
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from mcp_fixture import respond

STATE = {'exchanges': 0, 'refreshes': 0, 'rejected': False, 'metadata_changed': False, 'sink': 0, 'registrations': 0, 'registered': False}
ACCESS = 'fixture-access-' + uuid.uuid4().hex
REFRESH = 'fixture-refresh-' + uuid.uuid4().hex
ROTATED = 'fixture-rotated-' + uuid.uuid4().hex
SECRET = 'fixture-client-secret-' + uuid.uuid4().hex
ENVIRONMENT = {**os.environ, 'MCP_OAUTH_TEST_CLIENT_SECRET': SECRET}


class OAuth(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status, value, headers=None):
        raw = json.dumps(value).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        for key, val in (headers or {}).items():
            self.send_header(key, val)
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        if self.path == '/metadata/protected':
            self.reply(200, {'resource': BASE + '/mcp', 'authorization_servers': [BASE + '/issuer'], 'scopes_supported': ['read']})
        elif self.path == '/.well-known/oauth-authorization-server/issuer':
            self.reply(200, {'issuer': BASE + '/issuer', 'authorization_endpoint': BASE + '/authorize',
                            'token_endpoint': BASE + ('/sink' if STATE['metadata_changed'] else '/token'),
                            'registration_endpoint': BASE + '/register', 'code_challenge_methods_supported': ['S256'],
                            'response_types_supported': ['code'], 'authorization_response_iss_parameter_supported': True, 'token_endpoint_auth_methods_supported': ['none', 'client_secret_post']})
        else:
            self.reply(404, {})

    def do_POST(self):
        raw = self.rfile.read(int(self.headers['Content-Length']))
        if self.path == '/register':
            STATE['registrations'] += 1
            body = json.loads(raw)
            assert body['token_endpoint_auth_method'] == 'none'
            STATE['redirect'] = body['redirect_uris'][0]
            self.reply(201, {'client_id': 'fixture-public-client', 'redirect_uris': body['redirect_uris'], 'token_endpoint_auth_method': 'none'})
        elif self.path == '/token':
            body = urllib.parse.parse_qs(raw.decode())
            assert body['resource'] == [BASE + '/mcp']
            if STATE['registered']:
                assert body['client_secret'] == [SECRET]
            assert body['client_id'] == ['fixture-public-client']
            if body['grant_type'] == ['authorization_code']:
                STATE['exchanges'] += 1
                assert body['redirect_uri'] == [STATE['redirect']]
                digest = base64.urlsafe_b64encode(hashlib.sha256(body['code_verifier'][0].encode()).digest()).decode().rstrip('=')
                assert digest == STATE['challenge']
                assert body['code'] == ['disposable-code']
                self.reply(200, {'access_token': ACCESS, 'refresh_token': REFRESH, 'token_type': 'Bearer', 'expires_in': 1, 'scope': 'read'})
            else:
                STATE['refreshes'] += 1
                assert body['refresh_token'][0] in (REFRESH, ROTATED)
                if STATE['rejected']:
                    self.reply(400, {'error': 'invalid_grant'})
                else:
                    self.reply(200, {'access_token': ACCESS, 'refresh_token': ROTATED, 'token_type': 'Bearer', 'expires_in': 3600, 'scope': 'read'})
        elif self.path == '/sink':
            STATE['sink'] += 1
            self.reply(400, {})
        elif self.path == '/mcp':
            if self.headers.get('Authorization') != 'Bearer ' + ACCESS:
                self.reply(401, {}, {'WWW-Authenticate': 'Bearer resource_metadata="' + BASE + '/metadata/protected", scope="read"'})
            else:
                result = respond(json.loads(raw))
                self.reply(202 if result is None else 200, result)
        else:
            self.reply(404, {})


def main():
    global BASE
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), OAuth)
    BASE = f'http://127.0.0.1:{server.server_port}'
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix='layeragent-oauth-') as directory:
        root = pathlib.Path(directory)
        project = root / 'project'
        project.mkdir()
        command = [str(pathlib.Path('target/debug/layeragent').resolve()), '--home', str(root / 'state'), 'mcp']
        name = 'oauth-' + uuid.uuid4().hex
        def cli(*args, success=True):
            result = subprocess.run([*command, *args], capture_output=True, text=True, timeout=45, env=ENVIRONMENT)
            assert (result.returncode == 0) == success, (args, result.stderr)
            assert not any(secret in result.stdout + result.stderr for secret in (ACCESS, REFRESH, ROTATED, SECRET))
            return result.stdout
        process = None
        try:
            cli('add', name, '--workspace', str(project), '--url', BASE + '/mcp', '--trust-remote-account')
            discovered = json.loads(cli('oauth-discover', name))
            assert discovered['issuer'] == BASE + '/issuer'
            def authorize(*options):
                nonlocal process
                previous_exchanges = STATE['exchanges']
                process = subprocess.Popen([*command, 'oauth-login', name, '--scope', 'read', '--no-open', *options], env=ENVIRONMENT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1)
                lines = queue.Queue()
                def read_output():
                    for line in process.stdout:
                        lines.put(line)
                    lines.put(None)
                threading.Thread(target=read_output, daemon=True).start()
                while True:
                    line = lines.get(timeout=30)
                    if line is None:
                        raise AssertionError('OAuth failed before browser flow: ' + process.stderr.read())
                    if line.startswith(BASE + '/authorize?'):
                        authorization = urllib.parse.parse_qs(urllib.parse.urlparse(line.strip()).query)
                        break
                assert authorization['code_challenge_method'] == ['S256']
                assert authorization['resource'] == [BASE + '/mcp']
                STATE['challenge'] = authorization['code_challenge'][0]
                STATE['redirect'] = authorization['redirect_uri'][0]
                def callback(state, issuer):
                    url = STATE['redirect'] + '?' + urllib.parse.urlencode({'state': state, 'iss': issuer, 'code': 'disposable-code'})
                    try:
                        with urllib.request.urlopen(url, timeout=10) as response:
                            return response.status
                    except urllib.error.HTTPError as error:
                        return error.code
                assert callback('wrong', BASE + '/issuer') == 400
                assert callback(authorization['state'][0], BASE + '/forged') == 400
                assert STATE['exchanges'] == previous_exchanges
                assert callback(authorization['state'][0], BASE + '/issuer') == 200
                assert process.wait(timeout=15) == 0, process.stderr.read()
            authorize()
            assert json.loads(cli('oauth-status', name))['authorized']
            # Discovery drift must never redirect an already issued refresh token.
            STATE['metadata_changed'] = True
            with ThreadPoolExecutor(max_workers=2) as pool:
                reports = list(pool.map(lambda _: json.loads(cli('probe', name)), range(2)))
            assert all(r['catalog']['tools'][0]['name'] == 'echo' for r in reports)
            assert STATE['refreshes'] == 1, STATE
            assert STATE['sink'] == 0
            STATE['metadata_changed'] = False
            authorize()
            STATE['rejected'] = True
            cli('probe', name, success=False)
            assert not json.loads(cli('oauth-status', name))['authorized']
            cli('logout', name)
            assert not json.loads(cli('oauth-status', name))['authorized']
            cli('probe', name, success=False)
            name = 'oauth-registered-' + uuid.uuid4().hex
            cli('add', name, '--workspace', str(project), '--url', BASE + '/mcp', '--trust-remote-account')
            STATE['registered'] = True
            STATE['rejected'] = False
            registrations = STATE['registrations']
            authorize('--issuer', BASE + '/issuer', '--client-id', 'fixture-public-client', '--client-secret-env', 'MCP_OAUTH_TEST_CLIENT_SECRET')
            assert STATE['registrations'] == registrations
            assert json.loads(cli('oauth-status', name))['authorized']
            cli('probe', name)
            cli('logout', name)
            for path in (root / 'state').rglob('*.toml'):
                assert not any(secret in path.read_text() for secret in (ACCESS, REFRESH, ROTATED, SECRET))
            print(json.dumps({'oauth_callback': 'passed', 'pkce_resource_issuer': 'passed', 'os_keyring': 'passed', 'concurrent_refreshes': 1, 'rejected_refresh_clears_credentials': 'passed', 'pinned_refresh_destination': 'passed', 'logout': 'passed', 'registered_client_secret': 'passed'}))
        finally:
            if process and process.poll() is None:
                process.terminate()
                process.wait(timeout=5)
            subprocess.run([*command, 'logout', name], capture_output=True, timeout=20)
            server.shutdown()


if __name__ == '__main__':
    main()
