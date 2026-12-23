# Can scheduled launches crowd out interactive work?

**Keep current routing.** In a tight window, two scheduled jobs can consume
the last two units before an owner arrives. With a fresh sample, holding the
last unit saves that request at the cost of one completed job. With no later
request, the same policy wastes the unit. Neither a stale report nor two
simultaneous reads of the same two units provides protection.

Run the deterministic fixture from the repository root with Python 3.10+.
It uses no account files, network, clock, or credentials.

```sh
python3 -B perf/account_reserve.py
python3 -B -m unittest discover -s perf -p test_account_reserve.py
```

## What the fixture measures

The [routing guide](../docs/work-account-routing.md#headroom) describes
10% and 30-minute headroom checks. For the baseline here, the hosted
[selector](../crates/buzz-sandbox-reaper/src/routing.rs) checks active
[marks](../crates/buzz-sandbox-reaper/src/marks.rs). With no extra credits
and no explicit denial, the [Codex classifier](../crates/buzz-sandbox-reaper/src/codex_usage.rs)
treats a window as exhausted at 100% used. The [report](../crates/buzz-sandbox-reaper/src/usage.rs)
passes a status rather than a continuous percentage to routing. A reserve
would need the remaining percentage from before classification.

Each independent case starts with one ready owner Codex subscription and
optionally a Claude subscription in the next tier. Both accept the saved
command. A strict review excludes the Claude author’s provider. A valid pin
stays put until a confirmed limit permits reselection. There are no other
accounts, API credits, developer profiles, busy runners or sign-in failures.

Each completion costs one tenth of a single limiting window. Zero creates
an immediate mark between batches. Same-minute launches choose on one
snapshot and consume in input order, so a later attempt can hit the provider
limit. The advisory run models an owner who always defers scheduled work
when the selected subscription reports at most one unit left. It never
redirects a job. Fresh samples reflect pre-batch capacity. Missing samples
and samples at least five minutes old give no advice. Confirmed marks still
apply. The advisory has no knowledge of future demand.

## Paired outcomes

Each cell gives current → advisory. Refusals count terminal interactive
failures. Wait counts delayed interactive requests and total minutes.
Jobs count scheduled completions by the end of the case. Unused counts
units left at window expiry plus those left at the end.

| Case | Refused | Wait | Jobs | Unused | Why |
|---|---|---|---|---|---|
| burst | 1 → 0 | 0 | 2 → 1 | 0 | The owner uses the saved unit. |
| quiet | 0 | 0 | 2 → 1 | 0 → 1 | No owner arrives. |
| unknown | 1 | 0 | 2 | 0 | Missing report. |
| stale | 1 | 0 | 2 | 0 | Six-minute-old report. |
| race | 1 | 0 | 2 | 0 | Both jobs see two units. |
| collision | 1 → 0 | 0 | 1 → 0 | 0 | A simultaneous job would take the last unit first. |
| resume | 0 | 0 | 1 → 0 | 1 → 2 | Saving the pin avoids a move to tier two. |
| pinned job | 1 → 0 | 0 | 1 → 0 | 0 | The job waits on its own pin. |
| strict | 1 → 0 | 0 | 1 → 0 | 2 | Only the saved Codex unit can serve the reviewer. |
| reset | 0 | 1 (8 min) → 0 | 1 → 0 | 8 → 9 | The minute-two request can retry at minute ten. A new request arrives at eleven. |
| marked | 1 | 0 | 0 | 1 | A marked pin moves to Claude. Strict review still refuses. |

Only the reset case includes a retry and a refill to ten units. Retry is
an explicit workload assumption. No automatic retry is implied. These are
model subscription limits, independent of execution admission, builder
memory or queue time.

The cases give no estimate of real burst frequency, varying request cost,
or sample coverage. Before considering an owner option, measure those
distributions and the frequency of simultaneous reads using aggregate
counts. A threshold alone cannot guarantee capacity across concurrent launches.
