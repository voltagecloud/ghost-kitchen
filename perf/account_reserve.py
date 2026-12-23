"""Offline hosted subscription replay. Run from the repository root with Python 3.10+."""

from dataclasses import dataclass


@dataclass(frozen=True)
class Launch:
    minute: int
    scheduled: bool = False
    pin: int | None = None
    strict_review: bool = False  # Claude author, Codex reviewer required
    retry: bool = False


@dataclass(frozen=True)
class Case:
    name: str
    # One ready owner subscription per tier, Codex first, optional Claude second.
    # Units are tenths of a window. A zero starts with a confirmed limit mark.
    units: tuple[int, ...]
    launches: tuple[Launch, ...]
    sample_age: int | None = 0


burst = (Launch(0, True), Launch(1, True), Launch(2))
CASES = (
    Case("burst", (2,), burst),
    Case("quiet", (2,), burst[:2]),
    Case("unknown", (2,), burst, None),
    Case("stale", (2,), burst, 6),
    Case("race", (2,), (Launch(0, True), Launch(0, True), Launch(1))),
    Case("collision", (1,), (Launch(0, True), Launch(0))),
    Case("resume", (1, 2), (Launch(0, True), Launch(1, pin=0))),
    Case("pinned job", (1,), (Launch(0, True, pin=0), Launch(1))),
    Case("strict", (1, 2), (Launch(0, True), Launch(1, strict_review=True))),
    Case("reset", (1,), (Launch(0, True), Launch(2, retry=True), Launch(11))),
    Case("marked", (0, 2), (Launch(0, pin=0), Launch(1, strict_review=True))),
)


@dataclass
class Result:
    refused: int = 0
    delayed: int = 0
    wait_minutes: int = 0
    completed_jobs: int = 0
    unused: int = 0


def choose(launch, snapshot, sample_age, reserve):
    """Use a singleton selector per tier. A reserve can only defer a job."""
    candidates = range(1 if launch.strict_review else len(snapshot))
    if launch.pin is not None and launch.pin in candidates and snapshot[launch.pin]:
        candidates = (launch.pin,)
    for tier in candidates:
        if snapshot[tier] == 0:
            continue
        if launch.scheduled and sample_age is not None and sample_age < 5:
            if snapshot[tier] <= reserve:
                return None, "reserve"
        return tier, f"tier {tier + 1}"
    return None, "marked"


def replay(case, reserve):
    remaining = list(case.units)
    result = Result()
    trace = []
    reset = 10
    batches = {}
    for launch in case.launches:
        batches.setdefault(launch.minute, []).append(launch)
    horizon = max(batches)
    if any(event.retry for event in case.launches):
        horizon = max(horizon, reset)
    for minute in range(horizon + 1):
        batch = batches.get(minute, [])
        if minute == reset:
            result.unused += sum(remaining)
            remaining = [10] * len(remaining)
        # All concurrent launches choose before any completion becomes visible.
        snapshot = remaining.copy()
        for launch in batch:
            tier, reason = choose(launch, snapshot, case.sample_age, reserve)
            if tier is not None and remaining[tier]:
                remaining[tier] -= 1
                if launch.scheduled:
                    result.completed_jobs += 1
                elif launch.minute < minute:
                    result.delayed += 1
                    result.wait_minutes += minute - launch.minute
            else:
                if tier is not None:
                    reason = "provider limit"
                if launch.retry and minute < reset:
                    batches.setdefault(reset, []).append(launch)
                    reason += " (retry)"
                elif not launch.scheduled:
                    result.refused += 1
            kind = "job" if launch.scheduled else "interactive"
            trace.append(f"{minute} {kind} {reason}")
    result.unused += sum(remaining)
    return result, trace


if __name__ == "__main__":
    for case in CASES:
        print(case.name)
        for label, reserve in (("current", 0), ("reserve", 1)):
            result, trace = replay(case, reserve)
            print(f"  {label} {result}")
            print("    " + " -> ".join(trace))
