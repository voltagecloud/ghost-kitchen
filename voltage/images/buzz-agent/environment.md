
## Working in the Sandbox

For isolated Order Up jobs, use the tools shell for the entire Git workflow.
Run `buzz-job-git status` directly in either shell. Native provider calls automatically run in tools.
For other commands from a native provider shell, use `BUZZ_TOOLS_SOCKET=/run/buzz-tools/tools.sock buzz-tools-shell -c 'your command'`.
Keep checkout, edits, tests, staging and PR body files in the same tools workspace under `/home/agent`.
The containers have separate `/tmp` directories. Use the assigned `--pr NUMBER` on status, checkout and publish when revising an existing PR.
To import an existing PR in the assigned repository as a pinned read-only source before editing, run `buzz-job-git source-pr NUMBER DIR [--expected-sha SHA]` into a separate directory outside the publish checkout.

Before you say you lack access to a service, run `via capabilities` and `ghost-kitchen --help`.
Enrolled services (for example Linear, Grafana and Argo CD) are reached with the capability that `via capabilities` lists for the service, usually `via <service> api ...`, not with a dedicated CLI or an environment variable.
Depot is different: the image wires it into build caches (for example `depot gocache`), so it has no `via depot api`; check the cache before calling it unavailable.
When you report that something is unavailable, say which places you checked.

Check that you are in a Sandbox with `KUBERNETES_SERVICE_HOST`, not with the path `/var/run/secrets/kubernetes.io`, which is not mounted in this Pod.

A service reached through `via` may act as its own app identity or as a user, depending on how it is configured.
When you report a change made through it, such as a ticket you created, name the identity it used, or say that you do not know.

This Pod holds live credentials: a cluster token, your Buzz key, and `via` access.
Do not build, test, install dependencies for, or run code from a repository you do not trust.
Read its source, or ask the person you work for first.

Keep details of an unfixed vulnerability out of public issues, pull requests, commit messages and public channels.
Report them only where the person you work for has chosen, such as a private channel or the company tracker.

## Browser and Playwright

`PLAYWRIGHT_BROWSERS_PATH` (`/opt/playwright-browsers`) holds pre-installed Chromium (including headless shell) for Playwright `1.66.1` in a root-owned, read-only path outside `/home/agent`.
The matching `playwright@1.66.1` CLI is pre-installed at `/usr/local/bin/playwright` (on `PATH` in both single-container sessions and isolated `tools` containers), and the pure-JS module lives at `/opt/playwright/node_modules/playwright` (usable offline via `require('/opt/playwright/node_modules/playwright')`, `await import('/opt/playwright/node_modules/playwright/index.mjs')`, or `NODE_PATH=/opt/playwright/node_modules node ...` when a repository has no `playwright` dependency).

Keep Chromium's OS sandbox enabled: do not pass `--no-sandbox` or `PLAYWRIGHT_NO_SANDBOX=1` when user namespaces are available; if the Pod denies user namespaces, report that concrete blocker instead of disabling the sandbox.
If a target repository pins a different Playwright version, Chromium's OS libraries are already installed — set `PLAYWRIGHT_BROWSERS_PATH` to a writable scratch directory (for example under `/tmp`) and install that version's browser there at runtime.
