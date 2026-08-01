# codex-automations

Codex currently does not let you create and manage local scheduled tasks from the CLI on a headless remote Linux server. This project fills that gap by combining `codex exec` with systemd user timers.

It provides task management, RFC 5545 schedules with timezone and DST support, isolated Git worktrees, run history, JSON output, and a global Codex skill. It uses public Codex CLI behavior only. It does not imitate the ChatGPT Scheduled inbox or use private APIs.

## Setup

Requires Linux with systemd, Rust 1.85+, Git, and an authenticated Codex CLI.

```console
sh -c "$(curl -fsSL https://raw.githubusercontent.com/bebiksior/codex-automations/v0.2.0/scripts/install.sh)"
```

Setup installs the CLI, enables the timer, and asks whether to install the global Codex skill. Start a new Codex task afterward. For unattended setup:

```console
curl -fsSL https://raw.githubusercontent.com/bebiksior/codex-automations/v0.2.0/scripts/install.sh | sh -s -- --yes
```

If timers must survive logout, an administrator may need to run `loginctl enable-linger "$USER"`.

## Usage

```console
codex-automations add \
  --name weekly-review \
  --prompt-file weekly-review.md \
  --rrule 'FREQ=WEEKLY;BYDAY=MO;BYHOUR=9;BYMINUTE=0' \
  --timezone Europe/Warsaw \
  --project /srv/example \
  --sandbox read-only
```

Manage tasks by name, UUID, or unique UUID prefix:

```console
codex-automations list
codex-automations show weekly-review
codex-automations run weekly-review
codex-automations pause weekly-review
codex-automations resume weekly-review
codex-automations history weekly-review
codex-automations logs weekly-review --stderr
codex-automations delete weekly-review
```

Add global `--json` for machine-readable output. Use `COMMAND --help` for all options.

## Behavior

- Minute-precision RRULE scheduling; `FREQ=SECONDLY` is unsupported.
- Model, reasoning, and sandbox inherit Codex defaults unless overridden.
- Overlap defaults to `skip`; missed runs default to `run-once`; timeout defaults to one hour.
- Worktree mode creates and retains a detached worktree per run.
- Prompts are passed through stdin. Start with `read-only` and grant more access only when needed.

State lives under `${XDG_STATE_HOME:-$HOME/.local/state}/codex-automations`. The project owns only `codex-automations.service`, `codex-automations.timer`, and its transient run units. Deleting a task retains its history and worktrees.

## Limitations

- Runs are independent; existing-chat continuity is unavailable.
- No ChatGPT inbox, notifications, uploads, or connected-service synchronization.
- Worktrees use committed `HEAD`; app snapshots, handoff, ignored-file copying, and automatic cleanup are unavailable.
- Runs request `approval_policy = "never"` and fail if policy rejects it.

See the official [Scheduled tasks](https://learn.chatgpt.com/docs/automations?surface=app) and [`codex exec`](https://learn.chatgpt.com/docs/non-interactive-mode) documentation.

MIT licensed.
