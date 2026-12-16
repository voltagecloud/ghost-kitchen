"""Check the gate's live queue without starting any build jobs."""
import asyncio
import json
import unittest
from unittest.mock import Mock

import heavy


class GateQueue(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.gate = heavy.Gate(4)
        server = await asyncio.start_server(self.gate.handle, '127.0.0.1', 0)
        self.port = server.sockets[0].getsockname()[1]
        self.addCleanup(server.close)

    async def connect(self, request):
        reader, writer = await asyncio.open_connection('127.0.0.1', self.port)
        self.addCleanup(writer.close)
        writer.write(request)
        await writer.drain()
        return reader, writer

    async def acquire(self, reply):
        reader, writer = await self.connect(b'ACQUIRE\n')
        self.assertEqual(await asyncio.wait_for(reader.readline(), 3), reply)
        return reader, writer

    async def disconnect(self, client):
        # Waiting for the server's EOF establishes that it processed the close.
        reader, writer = client
        writer.write_eof()
        self.assertEqual(await asyncio.wait_for(reader.read(), 3), b'')
        writer.close()
        await writer.wait_closed()

    async def status(self, active, waiting):
        expected = dict(active=active, slots=4, waiting=waiting)
        for request in (b'STATUS\n', b'GET /status HTTP/1.1\r\nHost: localhost\r\n\r\n'):
            reader, writer = await self.connect(request)
            response = await asyncio.wait_for(reader.read(), 3)
            if request.startswith(b'GET'):
                self.assertTrue(response.startswith(b'HTTP/1.1 200 OK'))
                response = response.split(b'\r\n\r\n', 1)[1]
            self.assertEqual(json.loads(response), expected)
            writer.close()
            await writer.wait_closed()

    async def test_disconnected_waiters_leave_before_a_slot_opens(self):
        holders = [await self.acquire(b'GRANTED\n') for _ in range(4)]
        cancelled = await self.acquire(b'QUEUED 1\n')
        first = await self.acquire(b'QUEUED 2\n')
        await self.disconnect(cancelled)
        await self.status(4, 1)
        for _ in range(32):
            await self.disconnect(await self.acquire(b'QUEUED 2\n'))
        await self.status(4, 1)
        second = await self.acquire(b'QUEUED 2\n')
        for survivor, remaining in ((first, 1), (second, 0)):
            await self.disconnect(holders.pop())
            self.assertEqual(await asyncio.wait_for(survivor[0].readline(), 3), b'GRANTED\n')
            await self.status(4, remaining)
        for client in [*holders, first, second]:
            await self.disconnect(client)
        await self.status(0, 0)

    async def test_failed_queue_reply_releases_concurrent_grant(self):
        self.gate.active = self.gate.slots
        reader = asyncio.StreamReader()
        reader.feed_data(b'ACQUIRE\n')
        writer = Mock()

        async def fail_write():
            self.gate.active -= 1
            self.gate._grant_next()
            raise ConnectionResetError

        writer.drain = fail_write
        await self.gate.handle(reader, writer)
        await self.status(3, 0)


if __name__ == '__main__':
    unittest.main()
