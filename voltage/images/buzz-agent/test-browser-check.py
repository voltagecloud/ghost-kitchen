#!/usr/bin/env python3
"""Regression tests for bundled Chromium/Playwright discovery in reviewer shells.

Verifies that browser-check.cjs and buzz_gemini.py resolve /opt/playwright-browsers
without manual exports when PLAYWRIGHT_BROWSERS_PATH is initially unset or spoofed,
and that both web and admin localhost HTTPS checks pass with native Chromium sandbox
and strict certificate verification (no TLS or sandbox bypass).
"""
import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
BROWSER_CHECK = HERE / 'browser-check.cjs'
BUNDLED_PATH = '/opt/playwright-browsers'


def load_buzz_gemini():
    spec = importlib.util.spec_from_file_location('buzz_gemini', HERE / 'buzz_gemini.py')
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_gemini_shell_env_resolves_bundled_playwright():
    buzz_gemini = load_buzz_gemini()
    for raw in (
        {},
        {
            'PLAYWRIGHT_BROWSERS_PATH': '/tmp/spoofed-browsers',
            'WALKTHROUGH_CACHE': '/tmp/spoofed-walkthrough',
            'ANTHROPIC_API_KEY': 'synthetic-secret',
        },
    ):
        env = buzz_gemini.runtime_env(raw)
        assert env['PLAYWRIGHT_BROWSERS_PATH'] == BUNDLED_PATH, env
        assert env['WALKTHROUGH_CACHE'] == '/opt/walkthrough-video', env
        assert 'ANTHROPIC_API_KEY' not in env
        out = subprocess.run(
            [
                'bash', '-c',
                'node -e "const { chromium } = require(\'/opt/playwright/node_modules/playwright\'); '
                'console.log(chromium.executablePath());"',
            ],
            env=env,
            capture_output=True,
            text=True,
            check=True,
            timeout=30,
        )
        exe = out.stdout.strip()
        assert exe.startswith(BUNDLED_PATH + '/'), f'unexpected executablePath: {exe}'
        assert os.access(exe, os.X_OK), f'not executable: {exe}'


def test_browser_check_web_and_admin_unset_and_spoofed():
    for tool in ('node', 'mkcert', 'certutil'):
        assert shutil.which(tool), f'missing required tool: {tool}'
    assert Path(BUNDLED_PATH).is_dir(), f'missing {BUNDLED_PATH}'

    with tempfile.TemporaryDirectory(prefix='buzz-browser-check-') as tmp:
        root = Path(tmp)
        home = root / 'home'
        nssdb = home / '.pki' / 'nssdb'
        nssdb.mkdir(parents=True)
        web_etc = root / 'packages' / 'web' / '.etc'
        admin_etc = root / 'packages' / 'admin' / '.etc'
        web_etc.mkdir(parents=True)
        admin_etc.mkdir(parents=True)

        base_env = {
            'HOME': str(home),
            'PATH': '/usr/local/bin:/usr/bin:/bin',
            'LANG': 'C.UTF-8',
            'TRUST_STORES': 'nss',
        }
        subprocess.run(['certutil', '-N', '-d', f'sql:{nssdb}', '--empty-password'],
                       env=base_env, check=True, timeout=30)

        for etc_dir in (web_etc, admin_etc):
            subprocess.run(
                ['mkcert', '-cert-file', str(etc_dir / 'localhost.crt'),
                 '-key-file', str(etc_dir / 'localhost.key'),
                 'localhost', '127.0.0.1', '::1'],
                env=base_env, check=True, timeout=30,
            )

        # 1. Untrusted CA must fail (no TLS bypass), even with PLAYWRIGHT_BROWSERS_PATH unset.
        untrusted = subprocess.run(
            ['node', str(BROWSER_CHECK), str(web_etc)],
            cwd=root, env=base_env, capture_output=True, text=True, timeout=60,
        )
        assert untrusted.returncode != 0, 'untrusted CA should fail'
        assert 'ERR_CERT_AUTHORITY_INVALID' in (untrusted.stdout + untrusted.stderr), untrusted.stderr

        # Install the disposable local CA into the disposable NSS DB.
        subprocess.run(['mkcert', '-install'], env=base_env, check=True, timeout=30)

        # 2. PLAYWRIGHT_NO_SANDBOX=1 must be refused (no sandbox bypass).
        no_sandbox = subprocess.run(
            ['node', str(BROWSER_CHECK), str(web_etc)],
            cwd=root, env=base_env | {'PLAYWRIGHT_NO_SANDBOX': '1'},
            capture_output=True, text=True, timeout=30,
        )
        assert no_sandbox.returncode != 0, 'PLAYWRIGHT_NO_SANDBOX=1 must be refused'
        assert 'sandbox disabled by environment' in (no_sandbox.stdout + no_sandbox.stderr)

        # 3. Both web and admin checks pass with PLAYWRIGHT_BROWSERS_PATH unset AND spoofed.
        for label, extra_env in (
            ('unset', {}),
            ('spoofed', {'PLAYWRIGHT_BROWSERS_PATH': str(root / 'spoofed-browsers')}),
        ):
            for name, etc_dir in (('web', web_etc), ('admin', admin_etc)):
                result = subprocess.run(
                    ['node', str(BROWSER_CHECK), str(etc_dir)],
                    cwd=root, env=base_env | extra_env,
                    capture_output=True, text=True, timeout=60,
                )
                assert result.returncode == 0, (
                    f'{name} browser check ({label}) failed:\nstdout={result.stdout}\nstderr={result.stderr}'
                )
                assert 'PASS: sandboxed Chromium and headless shell trust localhost' in result.stdout


if __name__ == '__main__':
    test_gemini_shell_env_resolves_bundled_playwright()
    test_browser_check_web_and_admin_unset_and_spoofed()
    print('PASS: bundled Playwright/Chromium discovery and web/admin browser checks (unset & spoofed)')
