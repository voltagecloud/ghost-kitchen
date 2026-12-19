"""Exercise review cleanup in this isolated Linux test process."""
import signal
import subprocess
import sys
import unittest

import review


@unittest.skipUnless(sys.platform == 'linux', 'requires Linux process containment')
class ReviewEvents(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        review.contain()

    def test_cleanup_reaps_child_and_restores_mask(self):
        before = signal.pthread_sigmask(signal.SIG_BLOCK, set())
        with subprocess.Popen(['sleep', '30']) as child:
            review.cleanup(child)
            self.assertEqual(child.returncode, -signal.SIGKILL)
        self.assertEqual(signal.pthread_sigmask(signal.SIG_BLOCK, set()), before)

    def test_idle_output_deadline(self):
        with self.assertRaisesRegex(review.Refused, 'deadline'):
            review.run(['sleep', '30'], timeout=0.1)
        self.assertFalse(review.descendants())

    def test_output_and_normal_exit(self):
        self.assertEqual(review.run(['echo', 'done']), b'done\n')


if __name__ == '__main__':
    unittest.main()
