#!/usr/bin/env python3
"""Production adapter validation, transport and denial regression checks."""
import argparse
import importlib.util
import io
import json
import os
from pathlib import Path
import unittest
from unittest.mock import patch
import urllib.error

spec = importlib.util.spec_from_file_location('silverbullet', Path(__file__).with_name('silverbullet.py'))
sb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sb)


def args(operation='read', space='agents', page='Notes/Test.md', revision='"sha256:' + 'a' * 64 + '"', query='synthetic'):
    return argparse.Namespace(operation=operation, space=space, page=page, revision=revision, query=query)


class Response(io.BytesIO):
    def __init__(self, body=b'synthetic', headers=None):
        super().__init__(body)
        self.headers = headers or {'X-Silverbullet-Revision': '"sha256:' + 'b' * 64 + '"'}


class Adapter(unittest.TestCase):
    def test_paths(self):
        for page in ('', '../Pricing.md', '/Pricing.md', 'A/../Pricing.md', '.config.md',
                     'https://restricted/Pricing.md', 'Pricing.pdf', 'A%2fB.md', 'A?B.md', 'A\\B.md', 'A\n.md'):
            with self.subTest(page=page), self.assertRaises(sb.Refused):
                sb.prepare(args(page=page))
        self.assertEqual(sb.page_path('Notes/Hello world.md'), '/.fs/Notes/Hello%20world.md')

    def test_conditional_writes(self):
        method, path, body, headers = sb.prepare(args('create'), b'new')
        self.assertEqual((method, body, headers['If-None-Match']), ('PUT', b'new', '*'))
        headers = sb.prepare(args('update'), b'updated')[3]
        self.assertEqual(headers['If-Match'], '"sha256:' + 'a' * 64 + '"')
        for revision in ('*', '', 'sha256-typed:' + 'a' * 64, 'x\r\nInjected: x'):
            with self.subTest(revision=revision), self.assertRaises(sb.Refused):
                sb.prepare(args('update', revision=revision), b'updated')

    def test_denials_before_transport(self):
        for operation in ('create', 'update'):
            with self.subTest(operation=operation), patch.object(sb.urllib.request, 'build_opener') as transport:
                with self.assertRaises(sb.Refused):
                    sb.execute(args(operation, space='team'), b'write')
                transport.assert_not_called()
        with self.assertRaises(sb.Refused):
            sb.prepare(args(space='restricted'))
        with self.assertRaises(sb.Refused):
            sb.prepare(args('create'), b'x' * (sb.MAX_BYTES + 1))

    @patch.dict(os.environ, {'SB_AGENT_AUTH': 'synthetic-token'})
    def test_transport_revision_and_no_redirect(self):
        with patch.object(sb.urllib.request, 'build_opener') as factory:
            factory.return_value.open.return_value = Response()
            result = sb.execute(args())
            request = factory.return_value.open.call_args.args[0]
            self.assertEqual(request.full_url, sb.ORIGINS['agents'] + '/.fs/Notes/Test.md')
            self.assertEqual(request.headers['Authorization'], 'Bearer synthetic-token')
            self.assertEqual(result['revision'], '"sha256:' + 'b' * 64 + '"')
            self.assertEqual(result['content'], 'synthetic')
            self.assertTrue(any(isinstance(x, sb.NoRedirect) for x in factory.call_args.args))
        with self.assertRaises(sb.Refused):
            sb.NoRedirect().redirect_request(None, None, 302, '', {}, 'https://evil.example')

    @patch.dict(os.environ, {'SB_AGENT_AUTH': 'synthetic-token'})
    def test_conflict_never_retries(self):
        with patch.object(sb.urllib.request, 'build_opener') as factory:
            factory.return_value.open.side_effect = urllib.error.HTTPError('url', 412, '', {}, None)
            with self.assertRaisesRegex(sb.Refused, 'reread'):
                sb.execute(args('update'), b'edit')
            self.assertEqual(factory.return_value.open.call_count, 1)

    @patch.dict(os.environ, {'SB_AGENT_AUTH': 'synthetic-token'})
    def test_revision_required_and_response_bounded(self):
        for response in (Response(headers={'ETag': 'sha256-typed:' + 'a' * 64}), Response(b'x' * (sb.MAX_BYTES + 1))):
            with patch.object(sb.urllib.request, 'build_opener') as factory:
                factory.return_value.open.return_value = response
                with self.assertRaises(sb.Refused):
                    sb.execute(args())


class ProfileArn(unittest.TestCase):
    def test_private_profile_is_distinct_and_syntactically_bounded(self):
        profile_spec = importlib.util.spec_from_file_location('profile', Path(__file__).with_name('profile.py'))
        profile = importlib.util.module_from_spec(profile_spec)
        profile_spec.loader.exec_module(profile)
        private = 'arn:aws:secretsmanager:us-west-2:000000000000:secret:voltage/staging/silverbullet/agent/' + 'a' * 64 + '-AbCdEf'
        self.assertEqual(profile.secret_region(private, 'dev'), 'us-west-2')
        for arn in (private.replace('staging/', 'prod/'), private + 'x', private.replace('agent/', 'admin/')):
            with self.assertRaises(profile.Refused):
                profile.secret_region(arn, 'dev')


if __name__ == '__main__':
    unittest.main()
