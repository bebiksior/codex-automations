---
name: codex-automations
description: Manage local scheduled Codex tasks through the codex-automations CLI on Linux. Use when the user asks to create, inspect, update, pause, resume, manually run, delete, troubleshoot, or review history and logs for Codex automations or recurring Codex jobs on this machine.
---

# Codex Automations

Use `codex-automations`; do not edit its JSON state or systemd units directly.

1. Run `codex-automations list --json` to inspect existing tasks when relevant.
2. Use `COMMAND --help` before constructing an unfamiliar operation.
3. For creation, establish the durable prompt, RFC 5545 RRULE, IANA timezone, project, and execution mode. Prefer `read-only`; grant writes, network, or full access only when required.
4. Use `--execution worktree` only for a Git project and when changes should be isolated. Otherwise use `project`.
5. Use global `--json` for reliable reads and report the task/run UUID and outcome.
6. Test new prompts with `codex-automations run TASK --json`, then inspect `history` or `logs` when useful.

Common operations:

```text
codex-automations add --name NAME --prompt-file FILE --rrule RULE --timezone ZONE --project DIR --sandbox read-only --json
codex-automations show TASK --json
codex-automations update TASK ... --json
codex-automations pause|resume|run TASK --json
codex-automations history TASK --json
codex-automations logs TASK [RUN_UUID] --json
codex-automations delete TASK --json
```

Ask before deletion unless the user already requested it. Never invoke hidden `__tick` or `__run` commands. Do not claim ChatGPT Scheduled inbox, notification, existing-chat continuity, or private-API integration; this tool provides local history and logs only.
