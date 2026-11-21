#!/usr/bin/env python3
"""Optional anonymous discovery of Microsoft's documented public Learn MCP endpoint.

Source: https://learn.microsoft.com/en-us/training/support/mcp-developer-reference
Sends initialization/catalog requests only. Uses an empty temporary project and
no configured credential; does not test tool execution or service-side confinement.
"""
import argparse
import uuid
import json
import pathlib
import subprocess
import tempfile


def main():
    binary = str(pathlib.Path('target/debug/layeragent').resolve())
    parser = argparse.ArgumentParser()
    parser.add_argument('--oauth-discovery', choices=['github', 'atlassian'])
    args = parser.parse_args()
    endpoint = {'github': 'https://api.githubcopilot.com/mcp/', 'atlassian': 'https://mcp.atlassian.com/v2/mcp'}.get(args.oauth_discovery, 'https://learn.microsoft.com/api/mcp')
    name = 'public-' + uuid.uuid4().hex
    with tempfile.TemporaryDirectory(prefix='layeragent-mcp-public-') as directory:
        root = pathlib.Path(directory)
        project = root / 'empty-project'
        project.mkdir()
        command = [binary, '--home', str(root / 'state'), 'mcp']
        subprocess.run([*command, 'add', name, '--workspace', str(project),
                        '--url', endpoint, '--trust-remote-account'],
                       check=True, capture_output=True, text=True, timeout=20)
        probe = subprocess.run([*command, 'oauth-discover' if args.oauth_discovery else 'probe', name],
                               capture_output=True, text=True, timeout=70)
        report = {'service': args.oauth_discovery or 'Microsoft Learn public MCP', 'endpoint': endpoint,
                  'scope': 'anonymous OAuth metadata' if args.oauth_discovery else 'anonymous handshake and catalog only; no project content transmitted',
                  'exit_code': probe.returncode}
        if probe.returncode:
            report['status'] = 'failed; public endpoint or network unavailable/incompatible'
        else:
            value = json.loads(probe.stdout)
            if args.oauth_discovery:
                report.update({'issuer': value['issuer'], 'registration_supported': bool(value['registration_endpoint']), 'resource': value['resource']})
            else:
                report.update({'catalog_sha256': value['catalog_sha256'],
                               'tools': [tool['name'] for tool in value['catalog']['tools']]})
                assert 'microsoft_docs_search' in report['tools'], 'expected documentation search missing'
        print(json.dumps(report))
        return probe.returncode


if __name__ == '__main__':
    raise SystemExit(main())
