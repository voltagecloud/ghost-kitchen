#!/usr/bin/python3 -I
"""The pinned sign-in and launch environment for Grok Build CLI."""
import os

GROK = '/usr/local/bin/grok'
ACP = '/usr/local/lib/buzz-grok/grok'
# The image supplies the system CA bundle and root-owned browser/narration
# assets. No inherited provider, proxy, keyring, loader, or settings variables
# reach grok except an explicit XAI_API_KEY when API-key mode is used.
GROK_ENV = {
    'HOME': '/home/agent',
    'PATH': '/usr/local/bin:/usr/bin:/bin',
    'LANG': 'C.UTF-8',
    'PLAYWRIGHT_BROWSERS_PATH': '/opt/playwright-browsers',
    'WALKTHROUGH_CACHE': '/opt/walkthrough-video',
    'DISABLE_TELEMETRY': '1',
    'DISABLE_ERROR_REPORTING': '1',
    'GROK_TELEMETRY_ENABLED': 'false',
    'GROK_TELEMETRY_TRACE_UPLOAD': 'false',
    'GROK_TELEMETRY_MIXPANEL_ENABLED': 'false',
    'GROK_DISABLE_EXPERIMENTS': '1',
}
GIT_IDENTITY = ('GIT_AUTHOR_NAME', 'GIT_AUTHOR_EMAIL', 'GIT_COMMITTER_NAME', 'GIT_COMMITTER_EMAIL')


def runtime_env(env):
    home = '/home/agent-provider' if env.get('BUZZ_TOOLS_SOCKET') else GROK_ENV['HOME']
    out = GROK_ENV | {'HOME': home, 'GROK_HOME': f'{home}/.grok'}
    for key in GIT_IDENTITY:
        if key in env:
            out[key] = env[key]
    if 'XAI_API_KEY' in env and env['XAI_API_KEY']:
        out['XAI_API_KEY'] = env['XAI_API_KEY']
    return out


if __name__ == '__main__':
    # The harness's command identity remains grok for default args and routing.
    # The wrapper always runs native ACP in always-approve, no-leader mode.
    os.execve(GROK, [GROK, 'agent', '--always-approve', '--no-leader', 'stdio'], runtime_env(os.environ))
