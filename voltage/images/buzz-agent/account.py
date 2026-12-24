#!/usr/bin/env python3
"""Configure the developer's Git identity in a Sandbox without printing credentials."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

for _dir in ('/usr/local/bin', str(Path(__file__).resolve().parent)):
    if _dir not in sys.path:
        sys.path.insert(0, _dir)
import buzz_env

WORKSPACE_HOME = buzz_env.WORKSPACE_HOME
PROVIDER_HOME = buzz_env.PROVIDER_HOME
DIRECTORY = WORKSPACE_HOME / '.config/buzz-agent'


def run(*command, **kwargs):
    result = subprocess.run(command, capture_output=True, text=True, timeout=60, **kwargs)
    if result.returncode:
        raise ValueError('account command failed; account input and output suppressed')
    return result.stdout.strip()


def configure_github(home):
    file = home / '.config/buzz-agent/github-token'
    raw = file.read_text().strip() if file.is_file() else ''
    named = raw.startswith('{') and any(json.loads(raw))
    # One provider home can be initialized again after the last named
    # grant is removed. Only unwind settings managed by this bootstrap.
    marker = 'buzz.githubOwnerCredentials'
    settings = {'credential.https://github.com.useHttpPath': 'true',
                'http.https://github.com.followRedirects': 'false'}
    if named:
        run('git', 'config', '--global', marker, 'true')
        for key, value in settings.items():
            run('git', 'config', '--global', key, value)
    else:
        managed = subprocess.run(['git', 'config', '--global', '--get', marker], capture_output=True, timeout=60)
        if managed.stdout.strip() == b'true':
            for key, value in {**settings, marker: 'true'}.items():
                result = subprocess.run(['git', 'config', '--global', '--unset-all', key, '^' + value + '$'],
                                        capture_output=True, timeout=60)
                if result.returncode not in (0, 5):  # 5 means the value is already absent.
                    raise ValueError('could not reset managed GitHub settings')


def initialize():
    if os.environ.get('BUZZ_GIT_IDENTITY') != 'user':
        return
    fields = {'user.name': 'BUZZ_GIT_NAME', 'user.email': 'BUZZ_GIT_EMAIL',
              'user.signingkey': 'BUZZ_GIT_SIGNING_KEY'}
    if any(not os.environ.get(key) for key in fields.values()):
        raise ValueError('developer Git identity is incomplete')
    # With isolated tools, Git writes in the provider-only home. Never
    # change permissions on the tools workspace or an arbitrary override.
    home = buzz_env.provider_home()
    config = home / '.gitconfig'
    if (os.environ.get('HOME') != str(home)
            or os.environ.get('GIT_CONFIG_GLOBAL', str(config)) != str(config)
            or config.is_symlink()):
        raise ValueError('unexpected Git configuration path')
    with buzz_env.private_umask():
        for option, key in fields.items():
            run('git', 'config', '--global', option, os.environ[key])
        # Every commit and tag is signed with the developer's agent-only SSH key file.
        for option, value in {'commit.gpgsign': 'true', 'tag.gpgsign': 'true', 'gpg.format': 'ssh',
                              'credential.https://github.com.helper': '!gh auth git-credential'}.items():
            run('git', 'config', '--global', option, value)
        configure_github(home)
        os.chmod(config, 0o600, follow_symlinks=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['init', 'status'])
    args = parser.parse_args()
    if args.action == 'init':
        initialize()
    else:
        cred_dir = buzz_env.credential_dir()
        print(json.dumps({'git_identity': run('git', 'config', '--global', 'user.email'),
                          'signing_required': run('git', 'config', '--global', 'commit.gpgsign') == 'true',
                          'signing_key': (cred_dir / 'ssh-signing-key').is_file(),
                          'github_configured': (cred_dir / 'github-token').is_file(),
                          'depot_configured': all((cred_dir / name).is_file() for name in ['depot-token', 'depot.json']),
                          'via_configured': all((cred_dir / name).is_file() for name in ['op-token', 'via.toml'])}))


if __name__ == '__main__':
    try:
        os.umask(0o077)
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        print(str(error) if isinstance(error, ValueError) else 'Account setup failed', file=sys.stderr)
        sys.exit(1)
