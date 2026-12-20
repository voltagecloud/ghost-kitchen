"""Own the disposable services of one Order Up archive in private namespaces."""

from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


def wait_for_service(process, name, port):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"{name} exited with {process.returncode}")
        if name == "postgres":
            # PostgreSQL can listen while still rejecting startup connections.
            # The stage database doesn't exist until createdb runs below.
            probe = subprocess.run(["pg_isready", "-q", "-d", "postgres", "-t", "1"])
            if probe.returncode == 0:
                return
            if probe.returncode not in (1, 2):
                probe.check_returncode()
        else:
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    return
            except OSError:
                pass
        time.sleep(0.1)
    raise TimeoutError(f"{name} was not ready on port {port} within 30 seconds")


@contextmanager
def service(args, port, directory):
    """Start a foreground server and surface startup errors before running tests."""
    log = directory / f"{args[0]}.log"
    with log.open("w") as output, subprocess.Popen(
        args, cwd=directory, stdout=output, stderr=subprocess.STDOUT
    ) as process:
        try:
            wait_for_service(process, args[0], port)
            yield
        except Exception:
            print(log.read_text(errors="replace")[-4000:], file=sys.stderr)
            raise
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()


def main(stage, *args):
    if os.getpid() != 1 or socket.if_nameindex() != [(1, "lo")]:
        raise RuntimeError("Archive services require fresh PID and network namespaces")
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="buzz-ci-") as tmp, ExitStack() as servers:
        root = Path(tmp)
        os.environ.update(
            # initdb inherits the host zone. Date-only partition bounds must
            # resolve to UTC midnight for the relay's monthly catalog audit.
            TZ="UTC", PGTZ="UTC",
            TMPDIR=tmp,
            PGSCHEMA_BIN="pgschema",
            PGHOST="127.0.0.1", PGPORT="5432", PGDATABASE="buzz", PGUSER="buzz",
            PGPASSWORD="buzz_dev", BUZZ_POSTGRES_ADMIN_URL="postgres://buzz:buzz_dev@127.0.0.1:5432/postgres",
            REDIS_HOST="127.0.0.1", REDIS_PORT="6379", REDIS_URL="redis://127.0.0.1:6379",
        )
        subprocess.run([
            "initdb", "--no-locale", "-E", "UTF8", "-U", "buzz", "-D", root / "pg",
            "--auth=trust", "--no-sync",
        ], check=True, stdout=subprocess.DEVNULL)
        servers.enter_context(service([
            "postgres", "-D", "pg", "-h", "127.0.0.1", "-k", tmp, "-F",
            "-c", "full_page_writes=off", "-c", "synchronous_commit=off",
        ], 5432, root))
        subprocess.run(["createdb", "buzz"], check=True)
        servers.enter_context(service([
            "valkey-server", "--bind", "127.0.0.1", "--save", "", "--appendonly", "no",
        ], 6379, root))

        if stage == "integration-full":
            os.environ.update(
                MINIO_ENDPOINT="http://127.0.0.1:9000", MINIO_ROOT_USER="buzz_dev",
                MINIO_ROOT_PASSWORD="buzz_dev_secret",
                MC_HOST_local="http://buzz_dev:buzz_dev_secret@127.0.0.1:9000",
                MC_CONFIG_DIR=str(root / "mc"),
            )
            servers.enter_context(service([
                "silo", "server", "data", "--address", "127.0.0.1:9000",
                "--console-address", "127.0.0.1:9001",
            ], 9000, root))
            subprocess.run(["mc", "ready", "local"], check=True, timeout=60)
            subprocess.run(["mc", "mb", "local/buzz-media"], check=True)

        return subprocess.run(["bash", f"scripts/ci/{stage}.sh", *args]).returncode


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
