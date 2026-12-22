"""Regression checks for the offline account replay."""

import unittest

from account_reserve import CASES, Launch, Result, choose, replay


class ReserveTests(unittest.TestCase):
    def test_outcomes(self):
        # Refused, delayed, minutes, completed jobs, unused units.
        blocked = Result(1, 0, 0, 2, 0)
        protected = Result(0, 0, 0, 1, 0)
        expected = {
            "burst": (blocked, protected),
            "quiet": (Result(completed_jobs=2), Result(completed_jobs=1, unused=1)),
            "unknown": (blocked, blocked),
            "stale": (blocked, blocked),
            "race": (blocked, blocked),
            "collision": (Result(refused=1, completed_jobs=1), Result()),
            "resume": (Result(completed_jobs=1, unused=1), Result(unused=2)),
            "pinned job": (Result(refused=1, completed_jobs=1), Result()),
            "strict": (Result(refused=1, completed_jobs=1, unused=2), Result(unused=2)),
            "reset": (Result(0, 1, 8, 1, 8), Result(unused=9)),
            "marked": (Result(refused=1, unused=1),) * 2,
        }
        self.assertEqual(set(expected), {case.name for case in CASES})
        for case in CASES:
            for floor in (0, 1):
                with self.subTest(case=case.name, floor=floor):
                    result, trace = replay(case, floor)
                    self.assertEqual(result, expected[case.name][floor], trace)

    def test_pin_and_strict_review(self):
        for floor in (0, 1):
            self.assertEqual(choose(Launch(1, pin=1), [2, 1], 0, floor)[0], 1)
            self.assertEqual(choose(Launch(1, pin=0), [0, 2], 0, floor)[0], 1)
            review = Launch(1, strict_review=True)
            self.assertIsNone(choose(review, [0, 2], 0, floor)[0])

    def test_reserve_never_redirects_or_overrides_a_mark(self):
        job = Launch(0, scheduled=True)
        self.assertEqual(choose(job, [1, 2], 4, 1), (None, "reserve"))
        self.assertEqual(choose(job, [1, 2], 5, 1)[0], 0)
        self.assertIsNone(choose(job, [0], None, 1)[0])
