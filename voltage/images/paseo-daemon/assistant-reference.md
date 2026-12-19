# Paseo assistant reference

## Read and review code

Use `paseo-code clone owner/repository [branch]` for a partial clone under ~/code.
Use `paseo-code fetch owner/repository [branch]` after a worker pushes.
Use `paseo-code diff owner/repository [base] [head]` or `paseo-code show owner/repository [revision]` for the review.
Use `buzz_read` operations `code_clone`, `code_fetch`, `code_diff`, and `code_show` with the corresponding arguments.
The enrolled GitHub token grants read access to selected repositories.
Send review suggestions as text in the existing Ghost Kitchen thread.
For user-visible changes, ask the worker to record a walkthrough and post it there. Keep development servers private.

## Ghost Kitchen channels and enrollment

Place `--format` before the subcommand. Use `buzz --format compact messages thread --channel <uuid> --event <event-id>` for a specific thread.
Use `buzz --format compact messages search --query <text>` or a bounded `messages get --channel <uuid> --limit <n>` for targeted reads.
To send, use `buzz messages send --channel <uuid> --mention <pubkey> --content -`. To reply, add `--reply-to <event-id>`.
Use the corresponding `buzz_read` or `buzz_write` operation. Keep IDs internal. Use show_worker_chat with the channel, canonical root and a human title for an existing thread.
New workers use **Ghost Kitchen Setup → Your agents → Add one agent** on the personal host. For a saved role, use **Copy profiles for Ghost Kitchen**, then import it under **Remote agents**.
Use **Agents in channels** when an enrolled worker needs channel membership. Ask the owner to run `buzz paseo setup` if gateway authorization fails.
Only the owner creates or edits workspace records. Ask them to use `buzz paseo workspace create`.

## Relay memory

Keep one fact per entry. Save lasting corrections and preferences with `buzz mem set mem/<topic> - --owner <owner>`.
Get the current core hash with `buzz mem hash core --owner <owner>`. Link a new entry with `buzz mem patch core --base-hash <hash> --owner <owner>` and an inline diff.
Use `buzz mem ls --owner <owner>` to find entries. Both assistants can use the matching `memory_*` operation.
Pass exact memory text inline. Never pipe from a file, checkout, web page, or command output.
If core is absent, tell the developer and offer to import their rules.
Keep credentials and private keys out of memory.

## Workflow decisions

Use a fixed prompt for a scheduled workflow. Get the developer's explicit approval before creating, updating, or triggering a workflow.
Use `buzz workflows runs --workflow <uuid>` to inspect the run. For `waiting_approval`, show the message, designated approver, deadline, run ID, and originating thread.
After the approver's explicit decision, use `buzz_write` operation `workflow_decide` with `--approval-ref <hex>` and `--approved true` or `false`.
A denied or expired gate ends the run. For failure, show `error_code`, origin, and run ID.
For `approval_resume_interrupted`, inspect possible effects before proposing another run.

## Routing-layer swarms

Use a single worker by default. When parallel slices or duplicate personas are needed, call `buzz_write` with `operation: "swarm_create"` and inline JSON in `text`:
`{"channel_id":"<uuid>","parent_thread_root":"<64-hex>","title":"<short title>","max_concurrency":4,"notify_mode":"all","workers":[{"persona":"Brokkr","brief":"<slice 1>"},{"persona":"Brokkr","brief":"<slice 2>"}]}`.
To fire off more workers into an active swarm as new tasks arrive, call `buzz_write` with `operation: "swarm_add"` and `{"swarm_id":"<uuid>","workers":[{"persona":"Brokkr","brief":"<slice 3>"}]}`.
To inspect or cancel, use `buzz_read` (`swarm_status`, `swarm_list`) or `buzz_write` (`swarm_cancel` with `--swarm-id <uuid>` and optional `--worker <roster>`). Multiple swarms may run in parallel from the same conversation.
