# Native shared conversation: prototype harness

This harness runs the real `buzz-channels` plugin in a stock Paseo 0.21.3
daemon and its bundled web UI, on synthetic data only. It produced the
screenshots and recordings for
[paseo-native-shared-conversation.md](../../../paseo-native-shared-conversation.md).

Nothing here talks to a relay. A fake `buzz` (`harness/fake-buzz.mjs`) is the
only `buzz` on the daemon's `PATH`. It serves the CLI reads from the scenario
fixtures and plays the thread-mode bridge (`buzz acp-bridge --threads`).

## What is real and what is fake

| Part | Real or fake |
| --- | --- |
| Paseo daemon, web UI, timeline, composer, themes | Real: stock `@getpaseo/cli` and `@getpaseo/server` 0.21.3 |
| Plugin client and server code, including the pill, roster, renderers, `thread.open`, `thread.state`, inbox and pause RPCs | Real: loaded from this worktree |
| Activity snapshot | Computed by the real plugin server from fake CLI reads |
| `_buzz/thread_item` notifications | Fake bridge, replaying `fixtures/<scenario>/thread-items.json` |
| Ghost Kitchen mentions | Fake `buzz paseo inbox --watch`, from `fixtures/<scenario>/inbox.json` |
| Pause and Resume | The real pill, roster and RPC. The fake relay records the control and shows it in snapshots after `HARNESS_CONTROL_LAG_SECS` (default 20 s). |
| Agents, harnesses, Sandboxes | None run. States come from the fixtures. |
| Plugin manifest | `harness/manifest-override.cjs` serves a copy that allows Paseo 0.21, because the real manifest allows only `<0.20.0` (gap G2) |
| Soft keyboard | Simulated: the walk focuses the composer and shrinks the phone viewport by 300 px |

## Scenarios

`harness/fixtures/make.mjs` writes one directory per scenario. All of them
use the same thread in a `#payments` channel. Graham starts the thread, and
Taylor and Graham each bring their own agent. Morgan keeps activity private,
and Priya is a guest.

| Scenario | Viewer | Shows |
| --- | --- | --- |
| `taylor` | Taylor | Taylor's view: Tyr's tool rows, Loki's summaries, Scout's Private rows, Graham's mention |
| `graham` | Graham | Graham's view of the same thread: no Tyr tool rows, Tyr's summary instead, a stale summary as unknown |
| `morgan` | Morgan | Private owner seeing Scout alongside teammates’ public agents |
| `guest` | Priya (guest) | No Pause, Resume or Reply, and a line saying why |
| `crowded` | Taylor | 7 people and 7 agents: blocked, idle, stale, private and working states |
| `paused` | Taylor | A thread that Graham paused |

## Linked OrderUp runs

`start.mjs --linked [decision|resolved|retry|revoked|none]` adds two synthetic
linked runs on the opened thread: a temp grant file (`ORDER_UP_LINKED_RUNS_FILE`),
a local stand-in for the OrderUp run API on `127.0.0.1:8741` and a fake
`buzz paseo linked-read`. `node harness/linked.mjs <work dir> <phase>` switches
the phase while the daemon runs. The read, pill, popover, sheet and decision
notices are real plugin code. `test-linked-daemon.mjs` uses this mode.

For a private roster recording, start `node harness/start.mjs --stock-manifest --linked decision`
and run `node harness/walk.mjs --steps goals --video --themes light --firefox`
with Playwright Firefox installed. The phone and desktop walks wait for the
decision pill, open the roster, check the goal and Open run link, then scroll
to the completed run. Keep the output outside Git. This fixture exercises the
roster only. The registered handoff card and peer use the client renderer
tests in `test-thread-view-client.mjs`. Neither test admits a live run.

## Compare sharing copy

Use `--scenario morgan` or `--scenario taylor` with `start.mjs`, then run
`node harness/walk.mjs --steps sharing` in another terminal. Add `--plain`
to **start** to use the image's configured ACP provider with
`BUZZ_PASEO_PLUGIN_PROVIDERS` unset. The fake bridge sends a synthetic text
chunk on load in this mode. Without `--plain` the harness opts into the
structured plugin provider. Check the fake call log for `plain-load` or
`structured-load`. The separate `--stock-manifest` option uses the original
plugin manifest and requires a compatible daemon such as 0.19.1.
The pill needs a supporting app such as 0.21.3.

## Run it

```sh
npm install --prefix /home/agent/paseo-0.21.3 --ignore-scripts @getpaseo/cli@0.21.3 @getpaseo/client@0.21.3
npm install --prefix /home/agent/pw playwright@1.66.0 && /home/agent/pw/node_modules/.bin/playwright install chromium

node harness/start.mjs --scenario taylor        # keeps running; Ctrl-C stops the daemon
node harness/walk.mjs --name taylor --steps mention,pill,scrolled,popover,keyboard,reply,tabs
# Restart start.mjs before each walk that sends a control:
node harness/walk.mjs --name taylor-pause --steps pause --video
node harness/walk.mjs --name taylor-quiet --steps quiet-resume
```

`walk.mjs` saves `<scenario>-<phone|desktop>-<light|dark>-<step>.png`, and
`.webm` files with `--video`, under `SHOOT_OUT` (default
`/home/agent/nsc-evidence`, outside the repository). Keep the screenshots out
of Git.

For Firefox, install the Playwright Firefox browser and add `--firefox`.
Phone mode uses touch and a narrow viewport. With the default 20 s lag,
use `--steps quiet-resume --check-lag` to assert that Resume is still
pending after 10 s and capture that state. Restart the harness for each
viewport and theme when testing controls. Use an isolated environment
with only PATH, a scratch HOME and synthetic harness settings.

For the stock daemon test set PASEO_PREFIX to the 0.19.1 installation
and pass `--stock-manifest` to start.mjs. The bundled web UI in this
case is also 0.19.1. To exercise the newer app, serve 0.21.3 web assets
at the old daemon origin and preserve the old host bootstrap script.

Run `--steps demotion` with a fresh Taylor scenario to check both tabs.
The walk checks Pause all and Reply on the active tab and Resume on the
paused one. It closes each roster, sets a temporary viewer-guest marker
in the harness scratch directory, then reopens the roster without a page
reload and checks that all three controls are absent. Only the fake CLI
reads this override. The walk removes it after each check.

## Stock daemon upgrade and rollback

With both versions installed as above (also install the CLI and client at
0.19.1 in a separate prefix), run from this directory:

```sh
PASEO_TEST_PREFIX=~/paseo-0.19.1 node ../test-thread-daemon.mjs
PASEO_PREFIX=~/paseo-0.19.1 node harness/start.mjs --stock-manifest
# In another terminal
APP_PREFIX=~/paseo-0.21.3 node harness/walk.mjs --steps mention,pill,tabs
```

APP_PREFIX serves that stock web app's index and static assets on the
daemon origin. Plugin bundles and RPCs still come from the daemon.
Each harness generates its own scenarios under `$HARNESS_WORK/fixtures`.
Choose a dedicated scratch directory with no symlinks or parent traversal.
Use --restart on start.mjs to retain the synthetic home across runs.
Add --plain to start.mjs to simulate rollback.

For a reviewed image, opt in with BUZZ_PASEO_PLUGIN_PROVIDERS=1 and
restart the daemon. To revert, unset it and restart **on the same image**
before downgrading. Startup converts retained buzz-threads persistence
handles in place in either direction. Existing timeline rows keep their
original format. Newly received rows use the selected provider.

The migration targets stock records up to 1 MiB of compact JSON. The
reader skips leading indentation on each line and retains up to 4 MiB
including line breaks. Conversion stops before replacing a record if its
compact output exceeds 2 MiB. If startup reports skipped records, check
those sessions before switching or downgrading. Keep the previous
provider and image available until the same thread accepts a new prompt.
