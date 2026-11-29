"""표준 입출력 MCP 계약 검증용 로컬 서버. 외부 네트워크를 사용하지 않는다."""
import json
import os
from pathlib import Path
import sys
import time

mode = sys.argv[1]
audit = Path(sys.argv[2])
count = 0
# Verify stderr is drained independently and never corrupts stdout framing.
sys.stderr.write('diagnostic' * 12000)
sys.stderr.flush()

def reply(request, result):
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)

for line in sys.stdin:
    request = json.loads(line)
    with audit.open('a', encoding='utf-8') as stream:
        stream.write(json.dumps({'pid': os.getpid(), **request}) + '\n')
    method = request.get('method')
    if method == 'initialize':
        if mode == 'bad-json':
            print('not a JSON-RPC message', flush=True)
            continue
        reply(request, {'protocolVersion': '2099-01-01' if mode == 'bad-version' else '2025-03-26',
                        'capabilities': {'tools': {'listChanged': True}},
                        'serverInfo': {'name': 'aside-fixture', 'version': '1'},
                        'instructions': 'Use observed browser page references.'})
    elif method == 'tools/list':
        if mode == 'bad-cursor':
            reply(request, {'tools': [], 'nextCursor': 'repeat'})
            continue
        if request.get('params', {}).get('cursor') is None:
            reply(request, {'tools': [
                {'name': 'browser_profiles', 'inputSchema': {'type': 'object', 'properties': {}}},
                {'name': 'memory_search', 'inputSchema': {'type': 'object'}},
                {'name': 'exec', 'inputSchema': {'type': 'object'}}], 'nextCursor': 'page2'})
        else:
            assert request['params']['cursor'] == 'page2'
            reply(request, {'tools': [{'name': 'repl', 'description': 'Browser REPL',
                                      'inputSchema': {'type': 'object', 'properties': {'code': {'type': 'string'}},
                                                      'required': ['code']}}]})
    elif method == 'tools/call':
        count += 1
        args = request['params']['arguments']
        if args.get('code') == 'block':
            time.sleep(30)
        if args.get('code') == 'rpc-error':
            print(json.dumps({'jsonrpc': '2.0', 'id': request['id'],
                              'error': {'code': -32000, 'message': 'connection lost after dispatch'}}), flush=True)
            continue
        if args.get('code') == 'mismatch':
            print(json.dumps({'jsonrpc': '2.0', 'id': request['id'] - 1, 'result': {}}), flush=True)
            continue
        if args.get('code') == 'oversize':
            print('x' * (4 * 1024 * 1024 + 1), flush=True)
            continue
        if args.get('code') == 'truncated':
            print('{"jsonrpc":"2.0"', end='', flush=True)
            break
        if args.get('code') == 'invalid-result':
            reply(request, {'content': 'invalid'})
            continue
        # Interleaved notification and a denied, unadvertised server capability.
        print(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/progress', 'params': {}}), flush=True)
        print(json.dumps({'jsonrpc': '2.0', 'id': 'server-ping', 'method': 'ping'}), flush=True)
        print(json.dumps({'jsonrpc': '2.0', 'id': 'sampling-request', 'method': 'sampling/createMessage', 'params': {}}), flush=True)
        reply(request, {'content': [{'type': 'text', 'text': f'call {count}'}],
                        'structuredContent': {'count': count, 'arguments': args},
                        'isError': args.get('code') == 'tool-error'})
