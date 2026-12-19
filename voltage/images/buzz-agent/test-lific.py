"""Lific access in a full Sandbox: profile validation, bootstrap wiring and the mTLS bridge.

Synthetic values and a throwaway CA only. The bridge test runs a local mTLS
server that stands in for the Lific agent gateway on port 9444.
"""
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(filename))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


profile = load('agent_profile', 'profile.py')
bridge = load('lific_bridge', 'lific-mcp.py')

OWNER = 'a' * 64
ARN = 'arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/agents/alice/profile-AbCdEf'
URL = 'https://lific.buzz-lific.svc.cluster.local:9444/mcp'
CERT = '-----BEGIN CERTIFICATE-----\nc3ludGhldGljLWNlcnQ=\n-----END CERTIFICATE-----\n'
KEY = '-----BEGIN PRIVATE KEY-----\nc3ludGhldGljLWtleQ==\n-----END PRIVATE KEY-----\n'
LIFIC = {'url': URL, 'tls_crt': CERT, 'tls_key': KEY, 'ca_crt': CERT}
FULL = {
    'version': 1, 'developer': 'alice', 'owner_pubkey': OWNER,
    'git': {'name': 'Alice Fixture', 'email': 'alice@example.invalid',
            'ssh_signing_key': '-----BEGIN OPENSSH PRIVATE KEY-----\nc3ludGhldGlj\n-----END OPENSSH PRIVATE KEY-----\n'},
    'github': {'login': 'alice', 'token': 'synthetic-github'},
    'via': {'profile': '[providers.f]\ntype="f"\n[services.f]\nprovider="f"\n', 'op_token': 'synthetic-op'},
    'models': {'anthropic_api_key': 'synthetic-anthropic'},
}
DENY_ONLY = {
    'version': 1, 'developer': 'alice', 'owner_pubkey': OWNER, 'deny_only': True,
    'git': {'name': 'Alice Fixture', 'email': 'alice@example.invalid'},
    'models': {'anthropic_api_key': 'synthetic-anthropic'},
}
ENV = {'BUZZ_DEVELOPER_ID': 'alice', 'BUZZ_DEVELOPER_PROFILE_ARN': ARN, 'BUZZ_ACP_AGENT_OWNER': OWNER}


class ValidationTests(unittest.TestCase):
    def test_a_full_profile_may_carry_lific_access(self):
        profile.validate(dict(FULL, lific=LIFIC))
        profile.validate(dict(FULL, lific=dict(LIFIC, ca_crt=CERT + CERT, tls_key=KEY.replace(' PRIVATE', ' EC PRIVATE'))))
        profile.validate(FULL)

    def test_malformed_lific_access_is_refused(self):
        cases = [
            {'url': URL},
            dict(LIFIC, extra='x'),
            dict(LIFIC, url='http://lific.buzz-lific.svc.cluster.local:9444/mcp'),
            dict(LIFIC, url='https://lific.buzz-lific.svc.cluster.local/mcp'),
            dict(LIFIC, url='https://lific.buzz-lific.svc.cluster.local:443/mcp'),
            dict(LIFIC, url='https://lific.example.com:9444/mcp'),
            dict(LIFIC, url='https://user@lific.buzz-lific.svc.cluster.local:9444/mcp'),
            dict(LIFIC, url=URL + '?x=1'),
            dict(LIFIC, url=URL + '/'),
            dict(LIFIC, url='https://LIFIC.buzz-lific.svc.cluster.local:9444/mcp'),
            dict(LIFIC, tls_crt=KEY),
            dict(LIFIC, ca_crt='not a certificate'),
            dict(LIFIC, tls_key=CERT),
            dict(LIFIC, tls_key=KEY.replace('END PRIVATE', 'END RSA PRIVATE')),
            dict(LIFIC, tls_crt=CERT * 5),
        ]
        for case in cases:
            with self.subTest(case=case), self.assertRaises(profile.Refused):
                profile.validate(dict(FULL, lific=case))

    def test_a_deny_only_profile_with_lific_access_is_refused(self):
        profile.validate(DENY_ONLY, denied=True)
        with self.assertRaises(profile.Refused):
            profile.validate(dict(DENY_ONLY, lific=LIFIC), denied=True)


class BootstrapTests(unittest.TestCase):
    def boot(self, stored, extra=None):
        written = {}
        env = dict(ENV, **(extra or {}))
        with patch.dict(os.environ, env, clear=True), \
                patch.object(profile, 'write_file', lambda path, value: written.__setitem__(str(path), value)), \
                patch.object(profile, 'aws', return_value={'SecretString': json.dumps(stored),
                                                           'ARN': env['BUZZ_DEVELOPER_PROFILE_ARN'],
                                                           'VersionId': 'v1'}), \
                patch.object(profile, 'depot', return_value=None), \
                patch.object(profile, 'command'):
            return profile.bootstrap(gemini=False), written

    def test_full_boot_writes_the_client_files_and_names_the_settings(self):
        env, written = self.boot(dict(FULL, lific=LIFIC))
        directory = '/home/agent/.config/buzz-agent/'
        self.assertEqual(env[profile.LIFIC_CONFIG_VARIABLE], directory + 'lific.json')
        self.assertEqual(written[directory + 'lific-client.crt'], CERT)
        self.assertEqual(written[directory + 'lific-client.key'], KEY)
        self.assertEqual(written[directory + 'lific-ca.crt'], CERT)
        self.assertEqual(json.loads(written[directory + 'lific.json']), {
            'url': URL, 'cert': directory + 'lific-client.crt', 'key': directory + 'lific-client.key',
            'ca': directory + 'lific-ca.crt'})
        self.assertNotIn(profile.LIFIC_CONFIG_VARIABLE, env['BUZZ_ACP_MCP_FORWARD_ENV'].split(','))

    def test_tool_isolation_keeps_the_key_in_the_provider_home(self):
        env, written = self.boot(dict(FULL, lific=LIFIC), {'BUZZ_TOOLS_SOCKET': '/run/buzz-tools/tools.sock'})
        key = '/home/agent-provider/.config/buzz-agent/lific-client.key'
        self.assertEqual(written[key], KEY)
        self.assertFalse(any(path.startswith('/home/agent/') and 'lific' in path for path in written))
        self.assertEqual(env[profile.LIFIC_CONFIG_VARIABLE], '/home/agent-provider/.config/buzz-agent/lific.json')

    def test_without_lific_access_no_inherited_setting_survives(self):
        env, written = self.boot(FULL, {profile.LIFIC_CONFIG_VARIABLE: '/tmp/.config/buzz-agent/lific.json'})
        self.assertNotIn(profile.LIFIC_CONFIG_VARIABLE, env)
        self.assertFalse(any('lific' in path for path in written))

    def test_deny_only_boot_drops_an_inherited_setting(self):
        env, written = self.boot(DENY_ONLY, {'BUZZ_DENY_ONLY': '1',
                                             'BUZZ_DEVELOPER_PROFILE_ARN': ARN.replace('/profile-', '/deny-only-profile-'),
                                             profile.LIFIC_CONFIG_VARIABLE: '/home/agent/.config/buzz-agent/lific.json'})
        self.assertNotIn(profile.LIFIC_CONFIG_VARIABLE, env)
        self.assertEqual(sorted(Path(path).name for path in written), ['profile.json'])

    def test_instructions_mention_lific_only_when_enrolled(self):
        with tempfile.TemporaryDirectory() as home:
            codex = Path(home) / 'codex'
            with patch.object(profile, 'CLAUDE_INSTRUCTIONS', Path(home) / 'claude/CLAUDE.md'):
                for enrolled in (False, True):
                    env = {'CODEX_HOME': str(codex)}
                    if enrolled:
                        env[profile.LIFIC_CONFIG_VARIABLE] = '/home/agent/.config/buzz-agent/lific.json'
                    profile.install_sandbox_instructions(env, primary=True)
                    text = (codex / 'AGENTS.md').read_text()
                    self.assertEqual('`lific` MCP tools' in text, enrolled)



class BridgeLoopTests(unittest.TestCase):
    """The stdio loop answers every request and survives hostile input."""

    def run_loop(self, gateway, lines):
        stdout = io.BytesIO()
        bridge.serve(gateway, stdin=io.BytesIO(b''.join(line + b'\n' for line in lines)), stdout=stdout, workers=2)
        return [json.loads(line) for line in stdout.getvalue().splitlines()]

    def test_an_unexpected_gateway_failure_still_answers_the_request(self):
        class Broken:
            def call(self, method, params):
                raise RecursionError('stub')
        replies = self.run_loop(Broken(), [
            json.dumps({'jsonrpc': '2.0', 'id': 7, 'method': 'tools/call', 'params': {'name': 'x'}}).encode()])
        self.assertEqual(replies, [{'jsonrpc': '2.0', 'id': 7,
                                    'error': {'code': -32603, 'message': bridge.UNCONFIRMED}}])

    def test_a_deeply_nested_or_oversized_line_is_a_parse_error_and_the_loop_continues(self):
        class Echo:
            def call(self, method, params):
                return {'jsonrpc': '2.0', 'id': 0, 'result': {'ok': True}}
        nested = b'[' * 200000 + b']' * 200000
        oversized = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                                'params': {'x': 'y' * bridge.MAX_REQUEST}}).encode()
        replies = self.run_loop(Echo(), [nested, oversized, b'[1]',
                                         json.dumps({'jsonrpc': '2.0', 'id': 2, 'method': 'ping'}).encode()])
        codes = [reply.get('error', {}).get('code') for reply in replies]
        self.assertEqual(codes.count(-32700), 2)
        self.assertIn(-32600, codes)
        self.assertIn({'jsonrpc': '2.0', 'id': 2, 'result': {}}, replies)

def openssl(*args, cwd):
    subprocess.run(['openssl', *args], cwd=cwd, check=True, capture_output=True, timeout=60)


def authority(directory, subject):
    # Python 3.13 verifies strictly: a CA needs key usage and basic constraints.
    openssl('req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
            '-keyout', 'ca.key', '-out', 'ca.crt', '-days', '1', '-subj', subject,
            '-addext', 'basicConstraints=critical,CA:TRUE', '-addext', 'keyUsage=critical,keyCertSign,cRLSign',
            cwd=directory)


def issue(directory, name, subject, *, server=False):
    openssl('req', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
            '-keyout', f'{name}.key', '-out', f'{name}.csr', '-subj', subject, cwd=directory)
    extensions = directory / f'{name}.ext'
    extensions.write_text('authorityKeyIdentifier=keyid\nkeyUsage=critical,digitalSignature\n'
                          + ('subjectAltName=DNS:lific.buzz-lific.svc.cluster.local\nextendedKeyUsage=serverAuth\n'
                             if server else 'extendedKeyUsage=clientAuth\n'))
    openssl('x509', '-req', '-in', f'{name}.csr', '-CA', 'ca.crt', '-CAkey', 'ca.key', '-CAcreateserial',
            '-days', '1', '-out', f'{name}.crt', '-extfile', extensions.name, cwd=directory)


@unittest.skipUnless(shutil.which('openssl'), 'needs the openssl CLI for a throwaway CA')
class BridgeTests(unittest.TestCase):
    """The bridge against a local mTLS stand-in for the Lific agent gateway."""

    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        directory = Path(cls.temp.name)
        authority(directory, '/CN=fixture-agents-ca')
        issue(directory, 'server', '/CN=lific', server=True)
        issue(directory, 'client', '/CN=paseo-alice')
        cls.peers, cls.bodies = [], []
        test = cls

        class Gateway(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                test.peers.append(dict(x[0] for x in self.connection.getpeercert()['subject']))
                rpc = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                test.bodies.append((self.path, self.headers.get('Content-Type'), rpc))
                if rpc['method'] == 'tools/call' and rpc['params']['name'] == 'fail':
                    self.send_error(502)
                    return
                if rpc['method'] == 'tools/call' and rpc['params']['name'] == 'refuse':
                    reply = {'jsonrpc': '2.0', 'id': rpc['id'], 'error': {'code': -32602, 'message': 'no such issue'}}
                else:
                    reply = {'jsonrpc': '2.0', 'id': rpc['id'], 'result': {'tools': [{'name': 'search'}]}}
                data = json.dumps(reply).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(directory / 'server.crt', directory / 'server.key')
        context.load_verify_locations(directory / 'ca.crt')
        context.verify_mode = ssl.CERT_REQUIRED
        cls.server = HTTPServer(('127.0.0.1', 0), Gateway)
        cls.server.socket = context.wrap_socket(cls.server.socket, server_side=True)
        cls.port = cls.server.server_address[1]
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        cls.settings = {'url': URL, 'cert': str(directory / 'client.crt'), 'key': str(directory / 'client.key'),
                        'ca': str(directory / 'ca.crt')}

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        cls.temp.cleanup()

    def connect(self):
        # Resolve the in-cluster name to the local stand-in; TLS still checks that name.
        real = socket.create_connection
        port = self.port
        return patch.object(http.client.socket, 'create_connection',
                            lambda address, *args, **kwargs: real(('127.0.0.1', port), *args, **kwargs))

    def run_bridge(self, messages, settings=None):
        stdin = io.BytesIO(b''.join(json.dumps(m).encode() + b'\n' for m in messages) + b'not json\n')
        stdout = io.BytesIO()
        with self.connect():
            bridge.serve(bridge.Gateway(settings or self.settings), stdin=stdin, stdout=stdout, workers=1)
        return {reply.get('id'): reply for reply in map(json.loads, stdout.getvalue().splitlines())}

    def test_round_trip_over_mutual_tls(self):
        self.bodies.clear()
        replies = self.run_bridge([
            {'jsonrpc': '2.0', 'id': 1, 'method': 'initialize', 'params': {'protocolVersion': '2025-06-18'}},
            {'jsonrpc': '2.0', 'method': 'notifications/initialized'},
            {'jsonrpc': '2.0', 'id': 'two', 'method': 'tools/list'},
            {'jsonrpc': '2.0', 'id': 3, 'method': 'tools/call', 'params': {'name': 'refuse', 'arguments': {}}},
            {'jsonrpc': '2.0', 'id': 4, 'method': 'tools/call', 'params': {'name': 'fail', 'arguments': {}}},
            {'jsonrpc': '2.0', 'id': 5, 'method': 'shell/exec'},
            {'jsonrpc': '2.0', 'id': 6, 'method': 'ping'},
        ])
        self.assertEqual(replies[1]['result']['protocolVersion'], '2025-06-18')
        self.assertEqual(replies[1]['result']['serverInfo']['name'], 'lific')
        self.assertEqual(replies['two']['result'], {'tools': [{'name': 'search'}]})
        self.assertEqual(replies[3]['error'], {'code': -32602, 'message': 'no such issue'})
        self.assertEqual(replies[4]['error']['message'], bridge.UNCONFIRMED)
        self.assertEqual(replies[5]['error']['code'], -32601)
        self.assertEqual(replies[6]['result'], {})
        self.assertEqual(replies[None]['error']['code'], -32700)
        # Only the forwarded methods reach the gateway, as plain JSON POSTs to /mcp.
        self.assertEqual([body[2]['method'] for body in self.bodies], ['tools/list', 'tools/call', 'tools/call'])
        self.assertTrue(all(path == '/mcp' and kind == 'application/json' for path, kind, _ in self.bodies))
        self.assertEqual(self.peers[-1]['commonName'], 'paseo-alice')

    def test_a_server_outside_the_configured_ca_is_refused(self):
        directory = Path(self.temp.name) / 'other'
        directory.mkdir(exist_ok=True)
        authority(directory, '/CN=other')
        self.bodies.clear()
        replies = self.run_bridge([{'jsonrpc': '2.0', 'id': 1, 'method': 'tools/list'}],
                                  dict(self.settings, ca=str(directory / 'ca.crt')))
        self.assertEqual(replies[1]['error']['message'], bridge.UNCONFIRMED)
        self.assertEqual(self.bodies, [])

    def test_settings_outside_the_gateway_are_refused(self):
        path = Path(self.temp.name) / 'settings.json'
        for settings in (dict(self.settings, url='https://lific.example.com:9444/mcp'),
                         dict(self.settings, cert='client.crt'), dict(self.settings, extra=1)):
            path.write_text(json.dumps(settings))
            with self.subTest(settings=settings), self.assertRaises(ValueError):
                bridge.load(path)
        path.write_text(json.dumps(self.settings))
        self.assertEqual(bridge.load(path), self.settings)


if __name__ == '__main__':
    # The packaged-tool loop passes the image name; this test needs only the source.
    unittest.main(argv=sys.argv[:1])
