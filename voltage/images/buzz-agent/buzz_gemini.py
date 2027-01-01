#!/usr/bin/python3 -I
"""The pinned Google sign-in and launch environment for Antigravity."""
import os

AGY = '/usr/local/bin/agy'
GUARD = '/usr/local/bin/ghost-kitchen'
ACP = '/usr/local/lib/buzz-gemini/agy'
# The image supplies the system CA bundle. No inherited provider, proxy,
# keyring, loader, or settings variables reach agy.
GOOGLE_ENV = {
    'HOME': '/home/agent',
    'PATH': '/usr/local/bin:/usr/bin:/bin',
    'LANG': 'C.UTF-8',
}
GIT_IDENTITY = ('GIT_AUTHOR_NAME', 'GIT_AUTHOR_EMAIL', 'GIT_COMMITTER_NAME', 'GIT_COMMITTER_EMAIL')


def runtime_env(env):
    home = '/home/agent-provider' if env.get('BUZZ_TOOLS_SOCKET') else GOOGLE_ENV['HOME']
    return GOOGLE_ENV | {'HOME': home} | {key: env[key] for key in GIT_IDENTITY if key in env}


def launch_argv(env=None, guard=GUARD, agy=AGY):
    """Wrap `agy acp` in the loopback modelVersion guard when available."""
    del env
    agy_argv = [agy, 'acp', '--disable-telemetry']
    if os.path.isfile(guard) and os.access(guard, os.X_OK):
        return guard, [guard, 'gemini-guard', '--', *agy_argv]
    return agy, agy_argv


if __name__ == '__main__':
    # The harness's command identity remains agy for default args and quota
    # handling. The wrapper always runs native ACP with the image's settings,
    # guarded by the loopback modelVersion proxy so silent upstream fallbacks
    # (e.g. Neon -> 3.1-flash-lite) fail closed without throttling concurrency.
    executable, argv = launch_argv(os.environ)
    os.execve(executable, argv, runtime_env(os.environ))
