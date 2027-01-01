#!/usr/bin/python3 -I
"""The pinned Google sign-in and launch environment for Antigravity."""
import os

AGY = '/usr/local/bin/agy'
ACP = '/usr/local/lib/buzz-gemini/agy'
# The image supplies the system CA bundle and root-owned browser/narration
# assets. No inherited provider, proxy, keyring, loader, or settings variables
# reach agy.
GOOGLE_ENV = {
    'HOME': '/home/agent',
    'PATH': '/usr/local/bin:/usr/bin:/bin',
    'LANG': 'C.UTF-8',
    'PLAYWRIGHT_BROWSERS_PATH': '/opt/playwright-browsers',
    'WALKTHROUGH_CACHE': '/opt/walkthrough-video',
}
GIT_IDENTITY = ('GIT_AUTHOR_NAME', 'GIT_AUTHOR_EMAIL', 'GIT_COMMITTER_NAME', 'GIT_COMMITTER_EMAIL')


def runtime_env(env):
    home = '/home/agent-provider' if env.get('BUZZ_TOOLS_SOCKET') else GOOGLE_ENV['HOME']
    return GOOGLE_ENV | {'HOME': home} | {key: env[key] for key in GIT_IDENTITY if key in env}


if __name__ == '__main__':
    # The harness's command identity remains agy for default args and quota
    # handling. The wrapper always runs native ACP with the image's settings.
    os.execve(AGY, [AGY, 'acp', '--disable-telemetry'], runtime_env(os.environ))
