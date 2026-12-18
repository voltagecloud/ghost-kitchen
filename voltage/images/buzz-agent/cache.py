#!/usr/bin/env python3
"""Run developer tools with in-cluster CI caches (sccache-ro, dep-proxy) and Depot fallback."""
import json
import os
from pathlib import Path
import re
import socket
import sys
from urllib.parse import urlsplit

for _dir in ('/usr/local/bin', str(Path(__file__).resolve().parent)):
    if _dir not in sys.path:
        sys.path.insert(0, _dir)
import buzz_env

CLUSTER_SCCACHE_ENDPOINT = 'http://sccache-ro.order-up-ci.svc:8080'
CLUSTER_DEP_PROXY_ENDPOINT = 'http://dep-proxy.order-up-ci.svc:8080'
DEPOT_SCCACHE_ENDPOINT = 'https://cache.depot.dev'


def _validate_endpoint(url):
    if not isinstance(url, str) or not url or any(c.isspace() or ord(c) < 32 for c in url):
        raise ValueError('Invalid cache endpoint URL')
    parsed = urlsplit(url)
    if (parsed.scheme not in ('http', 'https') or not parsed.hostname
            or parsed.username is not None or parsed.password is not None
            or parsed.query or parsed.fragment):
        raise ValueError('Invalid cache endpoint URL')
    return url.rstrip('/')


def _is_tcp_reachable(url, timeout=0.5):
    parsed = urlsplit(url)
    port = parsed.port or (443 if parsed.scheme == 'https' else 80)
    try:
        with socket.create_connection((parsed.hostname, port), timeout=timeout):
            return True
    except OSError:
        return False


def _resolve_cluster_endpoint(env, *, override_key, default_url, existing_key=None, probe=_is_tcp_reachable):
    if env.get('BUZZ_CI_CACHE_DISABLE') == '1':
        return None
    override = env.get(override_key, '').strip()
    if override:
        return _validate_endpoint(override)
    if existing_key:
        existing = env.get(existing_key, '').strip()
        if existing and existing.rstrip('/') != DEPOT_SCCACHE_ENDPOINT:
            return _validate_endpoint(existing)
    if env.get('KUBERNETES_SERVICE_HOST') and probe(default_url):
        return default_url
    return None


def _configure_cluster_caches(env, *, probe=_is_tcp_reachable):
    """Wire in-cluster sccache-ro and dep-proxy ahead of Depot fallback.

    Returns True when an in-cluster sccache endpoint is active so Depot
    enrollment does not overwrite SCCACHE_WEBDAV_*.
    """
    cluster_sccache = _resolve_cluster_endpoint(
        env,
        override_key='BUZZ_CI_SCCACHE_ENDPOINT',
        default_url=CLUSTER_SCCACHE_ENDPOINT,
        existing_key='SCCACHE_WEBDAV_ENDPOINT',
        probe=probe,
    )
    if cluster_sccache:
        env['SCCACHE_WEBDAV_ENDPOINT'] = cluster_sccache
        env.setdefault('SCCACHE_WEBDAV_RW_MODE', 'READ_ONLY')
        env.setdefault('SCCACHE_IGNORE_SERVER_IO_ERROR', '1')
        for key in ('SCCACHE_WEBDAV_USERNAME', 'SCCACHE_WEBDAV_PASSWORD',
                    'SCCACHE_WEBDAV_TOKEN', 'SCCACHE_GHA_ENABLED'):
            env.pop(key, None)
        env.setdefault('RUSTC_WRAPPER', '/usr/local/bin/sccache')
        env.setdefault('CARGO_INCREMENTAL', '0')

    dep_proxy = _resolve_cluster_endpoint(
        env,
        override_key='BUZZ_CI_DEP_PROXY_ENDPOINT',
        default_url=CLUSTER_DEP_PROXY_ENDPOINT,
        probe=probe,
    )
    if dep_proxy:
        env.setdefault('CARGO_REGISTRIES_CRATES_IO_PROTOCOL', 'sparse')
        env.setdefault('CARGO_SOURCE_CRATES_IO_REPLACE_WITH', 'dep-proxy')
        env.setdefault('CARGO_SOURCE_DEP_PROXY_REGISTRY', f'sparse+{dep_proxy}/crates.io/')
        env.setdefault('GOPROXY', f'{dep_proxy}/goproxy/,https://proxy.golang.org,direct')
        env.setdefault('npm_config_registry', f'{dep_proxy}/npm/')
        env.setdefault('PIP_INDEX_URL', f'{dep_proxy}/pypi/simple/')

    return bool(cluster_sccache)


def environment(base_env=None, *, probe=_is_tcp_reachable, credential_directory=None):
    env = dict(os.environ if base_env is None else base_env)
    using_cluster_sccache = _configure_cluster_caches(env, probe=probe)

    directory = buzz_env.credential_dir(env) if credential_directory is None else Path(credential_directory)
    configuration = directory / 'depot.json'
    token_file = directory / 'depot-token'
    if not configuration.exists() and not token_file.exists():
        return env
    if not configuration.is_file() or not token_file.is_file():
        raise ValueError('Depot enrollment is incomplete')
    organization = json.loads(configuration.read_text())['organization']
    token = token_file.read_text().strip()
    if not re.fullmatch(r'[a-zA-Z0-9_-]{1,64}', organization) or not token or any(c.isspace() for c in token):
        raise ValueError('Invalid Depot enrollment')

    env.update(
        DEPOT_TOKEN=token,
        TURBO_API=DEPOT_SCCACHE_ENDPOINT,
        TURBO_TEAM=organization,
        TURBO_TOKEN=token,
        GOCACHEPROG=f'depot gocache --organization {organization}',
    )
    if not using_cluster_sccache:
        env.update(
            SCCACHE_WEBDAV_ENDPOINT=DEPOT_SCCACHE_ENDPOINT,
            SCCACHE_WEBDAV_USERNAME=organization,
            SCCACHE_WEBDAV_PASSWORD=token,
        )
        env.pop('SCCACHE_WEBDAV_TOKEN', None)
        env.pop('SCCACHE_GHA_ENABLED', None)
        env.setdefault('RUSTC_WRAPPER', '/usr/local/bin/sccache')
        env.setdefault('CARGO_INCREMENTAL', '0')
    return env


def main():
    if len(sys.argv) < 2:
        raise ValueError('usage: buzz-agent-cache COMMAND [ARGUMENT ...]')
    command = sys.argv[1:]
    os.execvpe(command[0], command, environment())


if __name__ == '__main__':
    try:
        main()
    except (ValueError, KeyError, OSError):
        print('Cache setup or command failed; credentials suppressed', file=sys.stderr)
        sys.exit(1)
