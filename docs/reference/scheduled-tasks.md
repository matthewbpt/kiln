# Scheduled tasks

How T3 runs prompts on a schedule, and what this server and app do about it. Source: T3's
`packages/contracts/src/scheduledTask.ts`, `apps/server/src/scheduledTasks/*`,
`apps/web/src/components/settings/ScheduledTasksSettings.tsx`. Wire frames:
`docs/reference/fixtures/ws/oracle/scheduled-tasks.json`, captured with the ignored test
`crates/kiln-server/tests/scheduled_tasks_oracle.rs` against a real `t3 serve` in a temp base dir (no
model is ever asked: the one `runNow` uses a project that does not exist).

## 1. The task

`ScheduledTask`: `id` (`scheduled-task:<uuid>`, or `scheduled-task:<commandId>` when a create carries
a `commandId`, so a replay rewrites the same task), `title`, `prompt`, `enabled`, `schedule`,
`projectId`, `threadId`, `threadMode`, `workspaceStrategy`, `modelSelection`, `runtimeMode`,
`interactionMode`, `createdBy`, `creationSource`, `createdAt`, `updatedAt`, `nextRunAt`, `lastRunAt`,
`lastRunStatus` (`never|running|succeeded|failed`), `lastRunError`, `runCount`, and for webhooks
`webhook {path, url, hasSecret}`.

Schedules: `interval {everyMs}` (saves need ≥ 60000; older sub-minute ones still load and run no
faster than a minute), `fixed_time {timeOfDay, weekdays?}` (`H:MM` or `HH:MM`, 0 = Sunday, absent or
empty = every day), `once {runAt}` (stored in UTC), `webhook {signature, maxDeliveryAgeMinutes,
dedupe?, filters?}`.

Thread modes: `new_thread` (each run launches a thread), `continue` (the first run launches one and
binds it; later runs queue a message into it), `fresh_session` (as `continue`, each later run with
`freshContext`). A bound thread belongs to its project; moving the task to another project leaves it
for a new one.

## 2. RPCs

| Method | Scope | Answer |
| --- | --- | --- |
| `scheduledTasks.subscribe` | read | stream of `{tasks, timeZone}`: the whole list now and after every change (webhook endpoints only for sessions with operate scope) |
| `scheduledTasks.upsert` | operate | `{task}` |
| `scheduledTasks.setEnabled {id, enabled}` | operate | `{task}` |
| `scheduledTasks.delete {id}` | operate | `{id}` (also for an unknown id) |
| `scheduledTasks.runNow {id}` | operate | `{task}`: a run that fails to dispatch is an answer (`lastRunStatus: failed`), not an error |
| `scheduledTasks.rotateWebhookToken {id}` | operate | `{task}` |
| `scheduledTasks.listWebhookDeliveries` / `getWebhookDelivery` | operate | `{deliveries}` / not found |

Failures are `ScheduledTaskError {message, taskId?}` (`Failure → Fail`). Words captured from the
oracle: `Schedule task not found.`, `The run time has passed. Pick a time in the future.`, `Only
webhook tasks have a URL token.`, `Webhook tasks run when their URL receives a request.`, `Webhook
delivery not found.`, and for a run on a missing project `Thread launch <commandId> failed during
resolve-project.`. An interval under 60000 is a *defect* from payload decoding (`Expected a value
greater than or equal to 60000\n  at ["schedule"]["everyMs"]`), not a `ScheduledTaskError`.

Things the oracle showed that the TypeScript alone does not:

- `upsert` does **not** check the project exists; the runs fail instead.
- A `worktree` strategy on a project that is not a git repository is saved as `root`.
- A saved fixed time keeps its spelling (`9:05`); the list's `timeZone` is the server's IANA zone
  (`Europe/Berlin` there).
- A webhook task's schedule is stored with `signature: null, maxDeliveryAgeMinutes: null`.

## 3. Semantics

- **Tick.** Every 5 s the server looks for enabled tasks with `nextRunAt <= now` that are not
  `running`, soonest first, one at a time.
- **Catch-up.** An interval or one-time task that is late runs once, then counts forward: an
  interval from the run's *end* (`completedAt`), a one-time task from its *start*, so a manual run
  before its time does not use it up. A fixed-time run more than 10 minutes late (`MISSED_FIXED_TIME_GRACE`)
  is not run: `nextRunAt` moves to the next occurrence and `lastRunStatus` becomes `failed` with
  `Missed a scheduled run because the server was not running at that time.` (run count unchanged).
- **Time zone.** Fixed times are read in the server's local zone. A time a daylight-saving jump
  skips runs just after the jump; a repeated time runs at its first occurrence.
- **Edits.** Saving without a schedule or enabled change keeps `nextRunAt` (a rename does not postpone
  a due run); changing either restarts the clock from now. A save never overwrites run state or a thread
  a first run bound meanwhile. `requireExisting` refuses a task deleted since the form opened.
  Enabling a past one-time task is an error; pausing clears `nextRunAt`.
- **A run** reserves the task (a second manual run: `Schedule task is already running.`), marks it
  `running`, then launches a thread (`commandId` `scheduled-task:<id>:<epochMs>:<trigger>`) or queues
  a message (`explicitQueue`) into the bound thread; either way the message carries `scheduledTaskId`.
  It records `succeeded`/`failed` and the next run in one step guarded by the start time, so a
  task deleted and recreated mid-run is not stamped. A scheduled run of a non-one-time task whose
  bound thread still holds the previous occurrence queued is skipped (`held` ones record *A previous
  occurrence is held in the thread queue…*).
- **After the run.** The dispatched turn is followed: a failed, interrupted or cancelled turn turns
  `lastRunStatus` to `failed` with the provider's error or `The run failed.` / `was stopped.` /
  `was cancelled.` / `was rolled back.`; a completed turn of a one-time task whose run started at or
  after its time deletes the task (its thread stays).
- **Recovery.** At startup a task left `running` is failed with `Run was interrupted by a server
  restart.` and its next run recomputed.
- **Cleanup.** Deleting a thread deletes the tasks bound to it.

## 4. Where it lives here

- `kiln-protocol/src/scheduled_task.rs`: wire types.
- `kiln-domain/src/schedule.rs`: `next_run_at`, `is_same_schedule`, `is_missed_fixed_time_run` (pure,
  zone passed in; DST cases tested with `chrono-tz`).
- `kiln-store/src/scheduled_tasks.rs` + migration 3: the table and its guarded writes.
- `kiln-server/src/scheduled_tasks/`: `ScheduledTaskService` (options: clock, `ScheduleZone`, tick),
  RPCs. Tests (`tests/scheduled_tasks.rs`) run with the scripted fake provider and a manual clock and
  call `RunningServer::scheduled_tasks().run_due()` themselves.
- `kiln-client/src/scheduled.rs`: the subscription state. `kiln-app`: `model/scheduled.rs` (rows, labels,
  the form draft and its validation), `model/task_environments.rs` (which environment a task can be
  created or changed on, and the project and model a draft comes to there), `ui/scheduled_tasks.rs`,
  demo data in `demo.rs`. `tests/real_t3_scheduled_tasks.rs` (ignored) creates and manages a task on
  a real T3 server through the app's backend.

## 5. The page (T3: Settings → Scheduled tasks)

![list](img/scheduled-tasks-list.png) ![form](img/scheduled-tasks-form.png)

Row: title, two-line prompt, `<schedule> · Next run in 13h` (or `Paused`, `Listening`, `Not scheduled`,
a policy message), last-run badge, a link to the bound thread of a one-thread task, the error text; a
switch pauses and resumes; the menu has Edit and Run now (not for webhook tasks) and Delete, which asks
first. Labels follow `scheduleLabel`: `Every N min`, `Daily at 09:00`, `Weekdays at …`, `Mon, Wed at …`,
`Once, <date>`, `On webhook`; fixed times show the server's zone name. Relative times: `in under a
minute`, `in Nm`, `in Nh`, `in Nd`. Validation messages are T3's (`Add a title, prompt, project, and
model.`, `Enter an interval of at least one minute.`, `Pick a time.`, `Enter the path of the checkout to
run in.`).

### Runs on

*Runs on* is a menu of the connected environments. **New task** starts on the first of them (this
computer when it is connected) whose session may create tasks. Editing shows the task's environment,
disabled: a task belongs to one server.

- **Switching** keeps the name, prompt, schedule, enabled state and kind of workspace. It resets the
  project, model, base branch, checkout path and bound thread, and the destination goes back to a new
  thread each run.
- **Defaults.** Until one is picked, the project is the environment's first (pinned first) and the
  model is the project's default, else the app's, else the first default model listed
  (`scheduledTaskDefaultModel`), each only when an enabled, installed, signed-in provider there has
  it. They are worked out as the form is shown and saved, so a catalogue that arrives late counts.
  A model picked or stored stays while its provider is there and enabled, as in T3.
- **Connection.** While the environment is disconnected the form says *Reconnect this environment
  before saving.* and keeps everything typed.
- **Permission.** Every change needs `orchestration:operate`. Where the app's session is known to lack
  it (`GET /api/auth/session`), the environment is disabled in the menu and its tasks are read-only,
  with the reason; until the scopes are read, the server decides.
- **Capabilities** (`environment.capabilities`, absent = unsupported): *Once* is offered where
  `oneTimeSchedules` is true, or for a task that already is one-time; the one-thread destinations where
  `scheduledTaskThreadModes` is true (`threadMode` is left out of the save elsewhere). A *Once* chosen
  before switching to an older server stays selected, and cannot be saved there. This server
  advertises both.

Not checked with `agent-desktop` (macOS Accessibility permission denied); `kiln-app/tests/ui/scheduled_tasks.rs`
drives the picker by accessible name and from the keyboard instead.

## 6. Deferred

- **Webhook triggers**: the `/api/hooks/<id>/<token>` route, HMAC signatures, replay/coalesce keys,
  filters, rate limits, the delivery log and relay proof. Webhook tasks can be created by other clients,
  are stored, listed (with their endpoint path), rotated, paused and deleted, and never fire here;
  `listWebhookDeliveries` is always empty. The form does not create them.
- **MCP tools** `schedule_task`, `list_scheduled_tasks`, `run_scheduled_task_now` and
  `delete_scheduled_task` (and `scheduledTasks` in `orchestrator_capabilities`, which stays `false`):
  their definitions need capturing from a real `tools/list` (see `mcp-and-peers.md` §5.1) and the tool
  layer needs a schedule call in `T3Api`. The service already offers what they need
  (`ScheduledTaskService::{upsert, list, run_now, delete}`).
- `moveThreadTasks` (tasks follow a thread moved to another project), managed policy
  (`blockedByPolicy`, runtime-mode ceilings), `secretRef` for webhook secrets, `requestSecret`.
- A thread picker to bind an existing thread from the form (the form keeps a stored binding and
  offers the three modes).
- Time-zone suffix in T3's short form (`CET`); the page shows the IANA name.
