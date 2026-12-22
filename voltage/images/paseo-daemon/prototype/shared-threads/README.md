# Shared threads on Paseo 0.21.6

Four local stock daemons loaded the worktree plugin and stock manifest. Chromium used separate browser contexts. All messages, profiles and bridge responses came from the prototype fixtures. Host labels are masked.

| View | Observed result |
| --- | --- |
| [Sender workspace](sender.png) | The starter’s Payments workspace had the active conversation and a separate quiet fixture. |
| [Recipient workspace](recipient.png) | The shared directory had one session before opening the conversation. The other recipient also had one. Reloading kept those counts. The excluded home had no agent records. |
| [Desktop at 1366 × 900](desktop.png) | Bare `@` showed people and agents above eight matching test files. Focusing the Taylor button and pressing Enter completed `Sample @T` to `Sample @Taylor `. |
| [Touch at 390 × 544](phone.png) | Tapping Taylor completed the same draft. The reduced viewport simulates a keyboard. Removing the other recipient from the synthetic roster before selection left `Sample @T` unchanged. |

To repeat the setup, use separate harness homes and ports with `--stock-manifest` and the Graham, Taylor, Morgan and guest scenarios. In a scratch copy of the fake CLI, return the owned workspace for Graham, a shared entry with directory `@<channel UUID>` for Taylor and Morgan, and empty workspace lists for the excluded instance. Create the shared directories as workspace sync would. Clear the mock inbox and remove the @ prefixes on Taylor and Morgan in the synthetic activity and thread items. Start all three observers with `--no-open`. Allow the plugin in each app, then count records in each home before navigating to any recipient session. For the file overlap check, put Test0.md through Test7.md in each mapped directory.

The walkthrough used a preloaded root and synthetic agent replies. It did not exercise a live relay, physical phone or real user delivery. The separate stock daemon test exercises a simulated incoming reply and reload. The watcher test supplies unmentioned roots, a later reply and removal. The React tests cover bound drafts, dedicated worker checks and private reference insertion.

## Repeat the four-client check

From the daemon directory, set `PASEO_TEST_PREFIX` to a stock Paseo 0.21.6 CLI and client installation and run `node prototype/harness/shared-clients.mjs`.
The harness builds four isolated homes from the same synthetic conversation, clears the inbox and removes @ mentions of the recipients from the message text.
It checks one session per authorized home in the expected directory, zero sessions in the excluded home, matching thread metadata, stable IDs across reconnect and no bridge prompt.
The guest fixture supplies the fourth identity. Its workspace list is empty for this test.

For Firefox, set `PLAYWRIGHT_PREFIX` to a directory containing an installation of playwright-core with its Firefox browser and `SHOOT_OUT` to a fresh screenshot directory.
The same command then checks that the Graham button can receive a click after bare `@`, types `Gr`, and selects Graham with Enter on desktop and a tap on the phone viewport.
This run uses 1280 × 844 and 390 × 844 viewports. The Chromium screenshots above also cover a reduced viewport and a populated file menu.
