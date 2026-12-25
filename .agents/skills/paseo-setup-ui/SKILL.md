---
name: paseo-setup-ui
description: Evidence, journey-test and copy rules for the Paseo Setup plugin (voltage/paseo-setup, voltage/onboarding.md). Read before changing Setup UI, its onboarding guide, or its journey tests.
---

# Paseo Setup UI

Reviewers repeatedly block Setup changes for the same reasons. Check each
before you hand in.

## Evidence (product contract)
- Record desktop (wide) and phone (390x844) walkthroughs from fresh
  enrollment through the first reply, plus a returning edit and a recovery
  path. Component fixtures cannot show whether a control scrolls into view.
- Use disposable fixtures; cover hosted and personal hosts.
- Screenshots show only the relevant panel (for example People in channels),
  with the reason, path and Refresh visible. A full-page image with two
  screens of unrelated sections does not count.
- State plainly in the PR if no walkthrough was run; never imply one.

## Journey tests (`test-onboarding-journey.mjs`)
- Drive the product screen. A host shell that sets a fixture slug directly
  hides a wrong workspace ID or a dropped `navigation.openWorkspace` call.
  Open the workspace through the real Destination/Workspaces control, and
  keep a wrong-destination fault that the assertions must catch.
- Exercise hosted workspace selection, agent selection, send and thread
  reopen on both viewports.
- Focus: assert `document.activeElement` right after activation (do not call
  `focus()`, which masks lost focus), then check viewport bounds with
  `inView` immediately after Space/Enter and again after Tab. Use a real
  viewport height; a distance check alone passes for offscreen controls.
- Derive evidence lists (decoy workspaces) from the fixture refs, not
  hardcoded labels.

## Behavior and copy
- Keep recovery reachable: a prepared workspace with zero listed agents keeps
  the posting-provider alternative and the add/import path. Confirm an
  available agent, not just channel and slug.
- A "Refresh status" action must render in every state that tells the user
  to refresh.
- Review permissions must bring its target (switches, save) into view on a
  phone, including with channel tools expanded.
- Keep drafts above conditional rendering: a failed refresh or changed
  snapshot must not unmount editors and lose local drafts.
- Distinguish unknown from empty; derive current state from `current` only
  and describe proposed edits separately.
- Scope offline/permission text to channel management. A live gateway still
  authorizes agent prompts and other operations
  ([docs/agent-gateway-key.md](../../../docs/agent-gateway-key.md)).
- Single-agent path: do not show bulk Review team once a pending edit exists;
  say that Add an agent stages Shared with channel, and that Apply changes
  submits all pending edits across channels. Verify guide labels against the
  rendered UI (add a guide check, for example routed agent level lives under
  Routing & personas, not Remote agent settings).
- The guide's first-run path must start at the Ghost Kitchen status sequence
  through Open channels and agents, not jump to an existing workspace.
- Paseo Desktop runs plugins on Electron Node, which has no secp256k1: do not
  use `node:crypto` EC in plugins (see `voltage/paseo-setup/server/identity.ts`
  and `test-identity.mjs`).
- Before designing host fixtures, search the hosted plugin for `openWorkspace`
  and its screen registration.
