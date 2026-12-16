# Ghost Kitchen Setup for Paseo

This plugin runs on the developer's personal host. It manages the local
identity and helps pair a client with a hosted daemon.

Operators must review the [trusted enrollment target](shared/chatgpt-target.json)
and the corresponding CLI allowlist before distributing a build. The sample
target is deliberately unreachable. Package the plugin with a compatible CLI
from the same revision. The installer expects a separately published release
bundle. A checkout alone does not provide one.

See [developer onboarding](../onboarding.md) and the
[operator checklist](../remote-agents.md).
