#!/bin/bash
set -euo pipefail

# A recreated Sandbox Pod has a new emptyDir. Its original credentials cannot
# silently launch a new consumer with an empty workspace.
if [[ -n "${BUZZ_SANDBOX_POD_UID+x}" || -n "${BUZZ_SANDBOX_INITIAL_POD_UID+x}" ]]; then
    if [[ -z "${BUZZ_SANDBOX_POD_UID:-}" || "${BUZZ_SANDBOX_POD_UID}" != "${BUZZ_SANDBOX_INITIAL_POD_UID:-}" ]]; then
        echo 'Sandbox workspace changed; explicit recovery is required' >&2
        exit 1
    fi

    # The bound Kubernetes Pod supplies isolation for these adapters. Keep
    # explicitly configured modes, including narrower ones.
    if [[ ! -v BUZZ_ACP_PERMISSION_MODE ]]; then
        case "${BUZZ_ACP_AGENT_COMMAND:-}" in
            codex-acp) export BUZZ_ACP_PERMISSION_MODE=agent-full-access ;;
            claude-agent-acp) export BUZZ_ACP_PERMISSION_MODE=bypassPermissions ;;
            agy|*/agy) export BUZZ_ACP_PERMISSION_MODE=auto ;;
        esac
    fi
fi

# Keep the original job settings for the harness, including an empty pin
# that it must reject. Setup commands run with the entire namespace removed.
setup_helper() (
    unset "${!BUZZ_JOB_EVENT_@}"
    exec "$@"
)

# Tools run in a separate container (pod_options.tool_isolation). Files this
# container writes stay group-writable for the tools UID, and Claude Code's
# in-process tools, which would run beside the login, are denied. When tool
# isolation is off, restore any prior isolation edits on persistent account dirs.
if [[ -n "${BUZZ_TOOLS_SOCKET:-}" ]]; then
    umask 002
fi

# Select the hosted guide unless the launch supplied its own base prompt policy.
if [[ -z "${BUZZ_ACP_BASE_PROMPT_FILE:-}" && -z "${BUZZ_ACP_NO_BASE_PROMPT:-}" ]]; then
    export BUZZ_ACP_BASE_PROMPT_FILE=/etc/buzz-agent/remote-base.md
    for option in "$@"; do
        if [[ "$option" == --no-base-prompt ]]; then
            unset BUZZ_ACP_BASE_PROMPT_FILE
            break
        fi
    done
fi

if [[ -n "${BUZZ_DEVELOPER_PROFILE_ARN+x}" || -n "${BUZZ_DEVELOPER_ID+x}" || -n "${BUZZ_DEVELOPER_PROFILE_FILE+x}" ]]; then
    # profile.py applies tool_isolation in-process after stripping BUZZ_JOB_EVENT_*,
    # avoiding a redundant Python interpreter startup on profile-backed Sandboxes.
    exec /usr/local/bin/buzz-agent-profile run -- "$@"
fi

setup_helper python3 /usr/local/bin/buzz-agent-tool-isolation
setup_helper /usr/local/bin/buzz-agent-account init

# Restore an explicitly requested checkpoint once, before the harness starts.
# The developer-profile path does the same after its bootstrap.
if [[ -n "${BUZZ_CHECKPOINT_RESTORE_KEY:-}" ]]; then
    if ! setup_helper /usr/local/bin/buzz-agent-checkpoint restore-once --key "$BUZZ_CHECKPOINT_RESTORE_KEY" --workspace /home/agent >&2; then
        echo 'Checkpoint restore failed; refusing to start with an empty workspace' >&2
        exit 1
    fi
fi

# buzz-acp owns ephemeral Git setup for both native and MCP shells.
# The image init forwards termination to this direct harness child.
exec /usr/local/bin/buzz-agent-cache buzz-acp "$@"
