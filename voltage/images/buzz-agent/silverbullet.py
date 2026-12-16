#!/usr/bin/env python3
"""Narrow SilverBullet 3.0.1 capability for a separately enrolled private worker.

Only via may inject the non-admin bearer tokens. Origins are installation policy,
never invocation arguments. This program does not establish channel authorization.
"""
import argparse
import json
import os
import re
import signal
import sys
import urllib.error
import urllib.parse
import urllib.request

ORIGINS = {
    'team': 'https://team.notes.example.invalid',
    'agents': 'https://agents.notes.example.invalid',
}
MAX_BYTES = 1024 * 1024
REVISION = re.compile(r'"sha256:[0-9a-f]{64}"')


class Refused(Exception):
    """A fixed, non-sensitive error message safe to return to the model."""


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise Refused('Redirect refused')


def page_path(value):
    if (not value or len(value) > 1024 or not value.endswith('.md')
            or any(ord(c) < 32 for c in value)
            or any(c in value for c in '\\%?#:')
            or any(p in ('', '.', '..') or p.startswith('.') for p in value.split('/'))):
        raise Refused('Expected a relative Markdown page path')
    return '/.fs/' + urllib.parse.quote(value, safe='/')


def prepare(args, body=None):
    """Validate the complete operation before resolving or transmitting credentials."""
    if args.space not in ORIGINS:
        raise Refused('Unknown space')
    headers = {'X-Sync-Mode': 'true', 'Accept': 'application/octet-stream'}
    if args.operation == 'list':
        return 'GET', '/.fs', None, headers
    if args.operation == 'search':
        if not args.query or len(args.query) > 512 or any(ord(c) < 32 for c in args.query):
            raise Refused('Invalid search query')
        headers['Content-Type'] = 'application/json'
        return 'POST', '/.search/query', json.dumps({'query': args.query, 'mode': 'words'}).encode(), headers
    path = page_path(args.page)
    if args.operation == 'read':
        return 'GET', path, None, headers
    if args.space != 'agents':
        raise Refused('Writes are limited to the agent space')
    if body is None or len(body) > MAX_BYTES:
        raise Refused('Page exceeds the size limit')
    try:
        body.decode('utf-8')
    except UnicodeDecodeError:
        raise Refused('Page must be UTF-8') from None
    headers['Content-Type'] = 'text/markdown; charset=utf-8'
    if args.operation == 'create':
        headers['If-None-Match'] = '*'
    elif args.operation == 'update' and REVISION.fullmatch(args.revision or ''):
        headers['If-Match'] = args.revision
    else:
        raise Refused('Update requires the revision returned by read')
    return 'PUT', path, body, headers


def execute(args, body=None):
    method, path, data, headers = prepare(args, body)
    token = os.environ.get('SB_TEAM_AUTH' if args.space == 'team' else 'SB_AGENT_AUTH', '')
    if not token or any(c.isspace() for c in token):
        raise Refused('SilverBullet capability is not enrolled')
    headers['Authorization'] = 'Bearer ' + token
    request = urllib.request.Request(ORIGINS[args.space] + path, data=data, headers=headers, method=method)
    # Ignore proxy environment variables: credentials only reach the fixed TLS origin.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    try:
        with opener.open(request, timeout=20) as response:
            payload = response.read(MAX_BYTES + 1)
            if len(payload) > MAX_BYTES:
                raise Refused('Response exceeds the size limit')
            revision = response.headers.get('X-Silverbullet-Revision')
            if args.operation == 'read':
                if not revision or not REVISION.fullmatch(revision):
                    raise Refused('Server did not return a usable revision')
                return {'content': payload.decode('utf-8'), 'revision': revision}
            if args.operation in ('list', 'search'):
                return json.loads(payload)
            return {'written': True, 'page': args.page, 'space': args.space}
    except urllib.error.HTTPError as error:
        if error.code == 412:
            raise Refused('Conflict: reread the page before preparing another edit') from None
        if error.code in (401, 403, 404):
            raise Refused('Access denied or page unavailable') from None
        raise Refused('SilverBullet request failed') from None
    except (OSError, ValueError):
        raise Refused('SilverBullet request failed') from None


def main(argv=None):
    parser = argparse.ArgumentParser(description='Private pilot knowledge capability; page contents use stdin for create/update')
    commands = parser.add_subparsers(dest='operation', required=True)
    for operation in ('list', 'search', 'read', 'create', 'update'):
        command = commands.add_parser(operation)
        command.add_argument('--space', choices=tuple(ORIGINS), required=True)
        if operation == 'search':
            command.add_argument('--query', required=True)
        if operation in ('read', 'create', 'update'):
            command.add_argument('--page', required=True)
        if operation == 'update':
            command.add_argument('--revision', required=True)
    args = parser.parse_args(argv)
    def timed_out(signum, frame):
        raise Refused('SilverBullet operation deadline exceeded')
    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(30)
    try:
        body = sys.stdin.buffer.read(MAX_BYTES + 1) if args.operation in ('create', 'update') else None
        print(json.dumps(execute(args, body)))
        return 0
    except Refused as error:
        print(json.dumps({'error': str(error)}), file=sys.stderr)
        return 5 if str(error).startswith('Conflict:') else 1
    finally:
        signal.alarm(0)


if __name__ == '__main__':
    sys.exit(main())
