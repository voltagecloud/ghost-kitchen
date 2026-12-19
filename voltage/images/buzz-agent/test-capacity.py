"""Resource detection for the node gate and the in-Pod Cargo wrapper."""
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import heavy

GIB = 1 << 30


class Capacity(unittest.TestCase):
    def test_smaller_resource_controls_slots(self):
        self.assertEqual(heavy.default_slots(32, 27 * GIB), 2)
        self.assertEqual(heavy.default_slots(24, 128 * GIB), 3)
        self.assertEqual(heavy.default_slots(64, 0), 1)

    @patch('os.sched_getaffinity', return_value=set(range(8)))
    def test_container_limits(self, _affinity):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            jobs = lambda: heavy.cargo_jobs(32, 64 * GIB, root)
            self.assertEqual(jobs(), 8)
            (root / 'cpu.max').write_text('350000 100000')
            self.assertEqual(jobs(), 3)
            (root / 'memory.max').write_text(str(5 * GIB))
            self.assertEqual(jobs(), 2)
            (root / 'cpu.max').write_text('max 100000')
            (root / 'memory.max').write_text('max')
            self.assertEqual(jobs(), 8)
            (root / 'cpu.max').write_text('50000 100000')
            self.assertEqual(jobs(), 1)

    def test_explicit_override_and_non_cargo(self):
        env = {'CARGO_BUILD_JOBS': '7'}
        heavy.set_cargo_jobs(['/usr/local/bin/cargo'], env)
        self.assertEqual(env['CARGO_BUILD_JOBS'], '7')
        env = {}
        heavy.set_cargo_jobs(['/usr/bin/go'], env)
        self.assertEqual(env, {})


if __name__ == '__main__':
    unittest.main()
