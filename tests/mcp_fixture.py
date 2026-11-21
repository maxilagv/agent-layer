#!/usr/bin/env python3
"""Deterministic MCP server for transport tests; no real credentials or external I/O."""
import json
import sys


def respond(request):
    method = request.get('method')
    if 'id' not in request:
        return None
    if method == 'initialize':
        result = {'protocolVersion': '2025-03-26', 'serverInfo': {'name': 'local-fixture', 'version': '1'},
                  'capabilities': {'tools': {}, 'resources': {}, 'prompts': {}}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'echo', 'inputSchema': {'type': 'object', 'properties': {'text': {'type': 'string'}}, 'required': ['text']}}]}
    elif method == 'resources/list':
        result = {'resources': [{'uri': 'fixture://guide', 'name': 'Guide'}]}
    elif method == 'prompts/list':
        result = {'prompts': [{'name': 'review'}]}
    elif method == 'tools/call':
        result = {'content': [{'type': 'text', 'text': request['params']['arguments']['text']}]}
    elif method == 'resources/read':
        result = {'contents': [{'uri': 'fixture://guide', 'text': 'Fixture documentation'}]}
    elif method == 'prompts/get':
        result = {'messages': [{'role': 'user', 'content': {'type': 'text', 'text': 'Review the project'}}]}
    else:
        return {'jsonrpc': '2.0', 'id': request['id'], 'error': {'code': -32601, 'message': 'unsupported'}}
    return {'jsonrpc': '2.0', 'id': request['id'], 'result': result}


if __name__ == '__main__':
    for line in sys.stdin:
        response = respond(json.loads(line))
        if response is not None:
            print(json.dumps(response), flush=True)
