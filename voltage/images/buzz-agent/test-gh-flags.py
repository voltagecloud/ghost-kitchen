"""Audit the worker's command grammar against the installed clients, offline."""
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile

wrapper = runpy.run_path(str(Path(sys.argv[1] if len(sys.argv) > 1 else '/usr/local/bin/gh').resolve()))


def help_flags(text):
    flags = {}
    section = False
    for line in text.splitlines():
        if line and not line[0].isspace():
            section = line in ('FLAGS', 'INHERITED FLAGS', 'Flags:', 'Global Flags:')
            continue
        if not section or not line.strip().startswith('-'):
            continue
        # The CLI separates the option column and description by at least
        # two spaces. A value placeholder can itself look like a flag.
        column = re.split(r'\s{2,}', line.strip(), maxsplit=1)[0]
        match = re.fullmatch(r'(?:(-\w), )?(--[\w-]+)(?: (.+))?', column)
        assert match, column
        short, long, placeholder = match.groups()
        for flag in (short, long):
            if flag:
                assert flag not in flags, flag
                flags[flag] = bool(placeholder)
    assert '--help' in flags
    return flags


def compare(command, spec, expected):
    actual = {}
    for arity, names in enumerate(spec):
        for flag in names.split():
            assert flag not in actual, (command, flag)
            actual[flag] = bool(arity)
    assert actual == expected, (command, 'missing', expected.keys() - actual.keys(),
                                'extra', actual.keys() - expected.keys(), 'wrong arity',
                                {key for key in actual.keys() & expected.keys() if actual[key] != expected[key]})


with tempfile.TemporaryDirectory() as home:
    env = dict(HOME=home, PATH='/usr/bin:/bin', LC_ALL='C', GH_NO_UPDATE_NOTIFIER='1',
               GH_NO_EXTENSION_UPDATE_NOTIFIER='1', GIT_CONFIG_NOSYSTEM='1')
    commands = dict(wrapper['COMMAND_FLAGS'])
    commands.update({'stack ' + action: spec for action, spec in wrapper['STACK_FLAGS'].items()})
    for command, spec in commands.items():
        args = command.split()
        if args[0] == 'stack':
            args[0] = '/opt/gh-extensions/gh-stack/gh-stack'
        else:
            args.insert(0, '/usr/bin/gh')
        output = subprocess.check_output([*args, '--help'], cwd=home, env=env, text=True, timeout=10)
        compare(command, spec, help_flags(output))
    print(f'PASS: flags and arity for {len(commands)} installed commands')
