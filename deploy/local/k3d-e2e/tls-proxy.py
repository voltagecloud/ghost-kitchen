#!/usr/bin/env python3
"""Minimal asyncio TLS TCP reverse proxy for local k3d E2E validation."""
import asyncio
import os
import ssl
import sys


async def pipe(reader, writer):
    try:
        while chunk := await reader.read(65536):
            writer.write(chunk)
            await writer.drain()
    except (OSError, asyncio.CancelledError):
        pass
    finally:
        try:
            writer.close()
        except OSError:
            pass


async def handle(client_r, client_w, target_host, target_port):
    try:
        up_r, up_w = await asyncio.open_connection(target_host, target_port)
    except OSError:
        client_w.close()
        return
    await asyncio.gather(pipe(client_r, up_w), pipe(up_r, client_w), return_exceptions=True)


async def main():
    listen_port = int(os.environ.get("TLS_LISTEN_PORT", "8443"))
    target_host = os.environ.get("TLS_TARGET_HOST", "127.0.0.1")
    target_port = int(os.environ.get("TLS_TARGET_PORT", "3000"))
    cert_file = os.environ["TLS_CERT_FILE"]
    key_file = os.environ["TLS_KEY_FILE"]

    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(certfile=cert_file, keyfile=key_file)

    server = await asyncio.start_server(
        lambda r, w: handle(r, w, target_host, target_port),
        "0.0.0.0",
        listen_port,
        ssl=ctx,
    )
    print(f"tls-proxy listening on :{listen_port} -> {target_host}:{target_port}", flush=True)
    async with server:
        await server.serve_forever()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        sys.exit(0)
