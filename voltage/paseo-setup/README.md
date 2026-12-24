# Ghost Kitchen Setup for Paseo

This plugin runs on the developer's personal host. It manages the local
identity and helps pair a client with a hosted daemon.

## Install or update

For Voltage, use the private installer on your personal host. It selects
the reviewed release, checks the bundle checksum and source revision, and
preserves your existing connection settings.

1. Start Paseo 0.19.x through 0.22.x on an Apple Silicon Mac or Linux
   (x86_64 or ARM64). Install Bash, `jq` and the GitHub CLI (`gh`).
2. Sign in to GitHub in your browser and with `gh auth login`. Both need
   read access to the private releases repository. If GitHub shows a 404,
   check which account you used and ask your operator for access.
3. Open [install.sh](https://github.com/voltagecloud/ghost-kitchen-releases/blob/main/install.sh),
   choose **Download raw file**, then run the following from the download folder.

   ```bash
   bash install.sh
   ```

When the installer reports that Ghost Kitchen Setup is running, open it in
Paseo. New users can [enroll their host](../onboarding.md#first-enrollment).
For updates, replace the old script with a fresh download. If your browser
renames the file, run it by its new name, for example `bash "install (1).sh"`.

For other deployments, use [your operator’s bundle](../onboarding.md#other-deployments).

## Prepare a deployment

Operators must review the [trusted enrollment target](shared/chatgpt-target.json)
and the corresponding CLI allowlist before distributing a build. The sample
target is deliberately unreachable. Package the plugin with a compatible CLI
from the same revision. The installer expects a separately published release
bundle. A checkout alone does not provide one.

See [developer onboarding](../onboarding.md) and the
[operator checklist](../remote-agents.md).

## Release a bundle

A release manifest binds a bundle to one enrollment destination and one
approved sign-in helper. It is nonsecret, but it names your deployment, so
keep it out of this public repository. Start from
[the sample](../../scripts/paseo-setup-manifest.sample.json):

- `target`: the relay URL and manager public key, copied from the deployment's
  reviewed configuration (for example its Terraform and manager values). Never
  copy them from what a live relay reports.
- `codex`: the official Codex release version, the SHA-256 of each platform's
  release archive, and the SHA-256 of its `LICENSE` and `NOTICE`. Take them
  from the upstream release and review them like code.
- `status`: `sample` (sign-in stays disabled), `proposed` (review builds
  only), or `approved`. Only the operator who owns the deployment sets
  `approved`.

The [Setup release workflow](../../.github/workflows/setup-release.yml) is the
supported build path. In this public repository it builds only the sample.
Release from a private repository that calls it, so the manifest, run logs,
artifacts, caches and releases stay private:

```yaml
on: workflow_dispatch
jobs:
  setup:
    uses: voltagecloud/ghost-kitchen/.github/workflows/setup-release.yml@<full-sha>
    with: { revision: <full-sha>, publish: false }
    secrets: { manifest: "${{ secrets.GHOST_KITCHEN_SETUP_MANIFEST }}" }
    permissions: { contents: write }
```

Use the same reviewed 40-character commit in both places. GitHub checks the
publish job's permissions even when it will skip that job. The caller must
allow `contents: write`. The build jobs use only `contents: read`.
With `publish: false`, the workflow uploads artifacts and skips publication.
It accepts only sample or approved manifests. Verify proposed builds offline on a trusted
private host with `package --allow-unapproved` and `verify --codex-archive`.
Only after operator approval may a separate release run use an `approved`
manifest and `publish: true`.

Store the manifest as that repository's
`GHOST_KITCHEN_SETUP_MANIFEST` secret; the repository needs at least one
commit to hold the release tag. Enable release immutability in its settings. Each platform job builds the CLI with
`GHOST_KITCHEN_CHATGPT_TARGET` from the manifest, fetches the helper at its
approved digest, then packages and verifies the bundle. Publishing verifies
every bundle again and creates the `buzz-cli-<first-12-hex>` prerelease. It never
overwrites an existing one. A `proposed` manifest packages review bundles
whose sign-in works once installed; never distribute them.

Every check also runs offline on any host:

```bash
python3 -I scripts/package-paseo-setup.py target --manifest manifest.json
python3 -I scripts/package-paseo-setup.py verify --require-approved \
  --codex-archive codex-aarch64-apple-darwin.tar.gz \
  --manifest manifest.json --archive buzz-setup-macos-arm64.tar.gz \
  --revision <full-sha> --platform darwin --arch arm64
python3 -I scripts/test_package_paseo_setup.py
```

`verify` checks the archive against its `.sha256` file, the CLI and helper
against `release.json`, and the plugin target against the manifest. It also
checks that the CLI was compiled for that target, that both executables match
the platform, and that the helper version and notices are the approved ones.
For publication, supply the official helper archive so verification can compare the executable byte for byte.
From a checkout, `bash voltage/paseo-setup/install.sh` with no flags finds and downloads the newest published buzz-cli Setup bundle for this platform from `voltagecloud/ghost-kitchen-releases`. Set `BUZZ_SETUP_REPO=<mirror>` to use another repository. To pin a release, run
`BUZZ_SETUP_REPO=<repo> install.sh --tag buzz-cli-<first-12-hex> --revision <full-sha>`.

## Permissions journey

A returning user opens **Channels and agents → Review permissions**, which
renders the guarded form inline under that button (so it is not far below
expanded channel and agent panels on a phone; the button then reads **Hide
permissions**). **Credentials & API keys → Edit enrollment and credentials →
Hosted channel permissions** holds the same form. The save button reads **Save
permissions**, **Save credentials and permissions** or **Save credential
changes** to match the draft, and **Run setup** only for first enrollment or
renewal. `test-credential-form.mjs` covers each label, untouched-grant
preservation and unknown versus none; `test-channel-members.mjs` covers the
hosted recovery text; `test-onboarding-guide.mjs` checks the guide's button
labels against the plugin. See [developer onboarding](../onboarding.md#review-and-save-hosted-permissions).

## Phone-viewport check

`test-channel-members-phone.mjs` mounts the real Accounts, Routing & personas and
People in channels sections at 390x844 in headless Chromium, hosted and personal.
Paseo's host UI components are plain React DOM with the browser's own text layout
(no forced wrapping or button size); the rpc is a disposable fixture that validates
replies with the real contracts and records every non-read call. It checks fit and
clipping, a successful Refresh after a simulated grant, unchanged seeded routes and
zero writes. It skips unless `PASEO_PHONE_PLAYWRIGHT` points to an installed
`playwright-core` with `chromium-headless-shell`; the test prefix also needs
`react-dom`. Set `PASEO_PHONE_SHOTS` to keep screenshots.

## Journey check

`test-onboarding-journey.mjs` bundles the real Ghost Kitchen Setup, Agents in
channels and People in channels in headless Chromium at a 390x844 phone and a
1280x800 desktop viewport, with a disposable in-memory rpc and plain React DOM
host UI. It runs (1) a brand-new owner from **Create identity** through **Run
setup**, pairing, **Refresh Ghost Kitchen access and channels** for an unknown
read, **Open channels and agents**, **Deploy starter team**, **Prepare a
workspace** and **Ready**; then, from the workspace and agent that Ready names,
the hosted chat: **Open** the workspace in a list with decoy workspaces, choose
the agent among decoy agents, type a unique message, **Send**, **Close thread**,
reopen and check the persisted sender and the matching reply; and (2) hosted
**Missing permission**, then on the personal host, with the keyboard only,
**Manage channels and agents** → **Review permissions** → Tab to **Manage channel
members** → Space → Tab to **Save permissions** → Enter, and hosted **Refresh**
recovering. The check never calls `focus()`, scrolls or uses a locator action in
that section; after every keypress it reads `document.activeElement` and asserts
the right element with nonzero bounds inside the viewport on both axes, including
the checked switch immediately after Space and **Save permissions** before Enter. Screenshots come after the
assertions.

Both opens use the real Channels `WorkspaceScreen` and `Destination`. The host
fixtures supply discovery and role RPCs and apply the component’s workspace
predicate to another directory, a wrong-host match, archiving and background
copies, then the prepared workspace. The test checks both calls to
`navigation.openWorkspace` for the exact server and workspace IDs. The simulated
host resolves those IDs to start agent selection. Its chat transport records
the send and derives a `SIMULATED` reply from the submitted workspace, agent
and text.
Negative controls prove that a wrong Open destination, a wrong agent, an inert
Send and a daemon that drops the message each fail. No relay, daemon, provider or
agent is involved, so the check proves labels, order, layout, focus and request
shape, not delivery. It skips without `PASEO_PHONE_PLAYWRIGHT`. Set
`PASEO_JOURNEY_EVIDENCE` to a directory to rewrite `evidence/` (sanitized
`onboarding-journey.json` and focused screenshots). The prefix needs
`react-dom`, `esbuild`, `zod` and `@getpaseo/plugin`.

```sh
PASEO_TEST_PREFIX=<prefix> PASEO_PHONE_PLAYWRIGHT=<playwright-core> \
  PASEO_JOURNEY_EVIDENCE=$PWD/voltage/paseo-setup/evidence \
  node --test voltage/paseo-setup/test-onboarding-journey.mjs
```

## GitHub resource owners

In **Edit enrollment and credentials**, enter the GitHub organization or
personal account that owns the repository, for example `example-org`.
Enter a fine-grained token and save. Repeat for `example-user`. Use the
same owner to replace a token, or enter a listed owner and choose **Remove**
to delete its token. Owner matching ignores case. The listed owners describe
stored credentials, not a guarantee of access to every repository.

The worker and the daemon have separate lists. Under **Show read-only
credentials**, use a separate read-only token. Hosted Setup can change
only the daemon list. Start a new worker session or restart the daemon
to load saved changes.

A blank owner selects the default. Existing single tokens stay defaults
without migration. Git and repository REST requests prefer an exact owner
match. A known repository owner without a named token uses the default
if present. Removing an owner restores that fallback. With named tokens,
the worker refuses repository requests whose owner is missing or ambiguous,
even when a default exists. Set `GH_REPO=OWNER/REPO` for commands that
use repository context, including `gh api graphql`. Remove the default for
strict isolation. A rejected owner token is never retried with another token.

For structured CLI setup input, pair `github_owner` with `github_token`
or `paseo_github_owner` with `paseo_github_read_token`. Send one edit per
list through the existing private stdin channel. On update, `CLEAR` removes
the selected entry. Omission preserves other entries. Upgrade readers
before saving owner entries. Older readers only understand single tokens.
