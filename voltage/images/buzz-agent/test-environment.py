"""Check that every session receives the environment guide, with or without cluster credentials."""
import subprocess
import sys

SCRIPT = r'''
import os, runpy, sys, tempfile
from pathlib import Path

profile = runpy.run_path('/usr/local/bin/buzz-agent-profile', run_name='probe')
install = profile['install_sandbox_instructions']
settings = install.__globals__
home = Path(tempfile.mkdtemp(prefix='environment-test-', dir='/home/agent'))
claude = home / 'claude/CLAUDE.md'
settings['CLAUDE_INSTRUCTIONS'] = claude

def require(condition, message):
    if not condition: raise RuntimeError(message)

settings['SUBAGENT_CREDENTIALS'] = home / 'primary'
claude.parent.mkdir(parents=True, exist_ok=True)
claude.write_text('existing instructions\n')
env = {**os.environ, 'CODEX_HOME': str(home / 'codex')}
env.pop('KUBECONFIG', None)
install(env, primary=False)
install(env, primary=False)
guide = (home / 'codex/AGENTS.md').read_text()
require(claude.read_text() == 'existing instructions\n' + guide, 'Claude Code instructions were replaced or differ')
require(guide.count('## Working in the Sandbox') == 1, 'repeated startup duplicated the guide')
require('via capabilities' in guide and '/etc/buzz-agent/environment.md' in guide, 'missing environment reference')
require('cluster.md' not in guide and 'subagents.md' not in guide, 'missing capabilities were advertised')

# Both real startup paths must install the instructions before launching.
main = settings['main']
for action in ('run', 'work'):
    events = []
    class Launched(Exception): pass
    def launch(path, argv, env): events.append('launch'); raise Launched()
    settings['SUBAGENT_CREDENTIALS'].mkdir(exist_ok=True)
    (settings['SUBAGENT_CREDENTIALS'] / 'token').touch()
    settings.update(
        step=lambda message: None, bootstrap=lambda *, gemini, grok=False, job_events=None, claude_token=None: env, restore_checkpoint=lambda: None,
        install_cluster_access=lambda env: env.update(KUBECONFIG=str(settings['DIRECTORY'] / 'staging-kubeconfig.json')),
        install_skills=lambda env: None,
        install_sandbox_instructions=lambda env, *, primary, read_only=False, proposal_only=False: (
            require(proposal_only is False, action + ' launched as proposal-only'),
            events.append('guide'),
            install(env, primary=primary, read_only=read_only, proposal_only=proposal_only)))
    settings['os'].execvpe = launch
    sys.argv = ['profile', action]
    try: main()
    except Launched: pass
    require(events == ['guide', 'launch'], action + ' did not install instructions before launch')
    guide = (home / 'codex/AGENTS.md').read_text()
    require('cluster.md' in guide, action + ' did not advertise cluster diagnostics')
    require(('subagents.md' in guide) == (action == 'run'), action + ' advertised the wrong subagent capabilities')
    require(claude.read_text() == 'existing instructions\n' + guide, action + ' did not update both harnesses')
print('PASS: the guide reaches Claude Code and Codex, and both startup paths install it')
'''

if __name__ == '__main__':
    result = subprocess.run(['docker', 'run', '--rm', '-i', '--network', 'none',
                             '--entrypoint', 'python3', sys.argv[1] if len(sys.argv) > 1 else 'buzz-agent:local', '-'],
                            input=SCRIPT, text=True, timeout=90)
    raise SystemExit(result.returncode)
