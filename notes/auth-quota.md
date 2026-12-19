# A harness that is not logged in, or out of usage

When a harness cannot run because it has no valid credential, or because the
account behind its credential has run out of usage, `hrafnar` should say so
the same way on every harness. Today it says it four different ways, and in
one case (codex, not logged in) calls it a death.

Scope: claude, codex and agy. Grok when it can be tested. Maki is out.

## Desired end state

1. One answer per failure on every in-scope harness: not logged in, or out
   of usage, in the same words whatever the harness.
2. A classified digest line a caller can branch on: `blocked: auth` or
   `blocked: quota`, followed by the harness's own text.
3. The next move, stated. For auth, what to log in with or fix (for claude,
   what was tried: the login, the token command). For quota, when it resets,
   as an absolute time or `unknown`, and that another harness is the way on
   now.
4. A dedicated exit status for a blocked run, so a calling agent never parses
   text to learn it should switch harness or wait.
5. The same answer whether or not a session started. When not logged in,
   codex, agy and grok fail before any session, and claude inside one. Out
   of usage can land mid-turn, after work, on claude, codex and agy.
6. No incident, no auto-resume, no retry for a blocked run. The claude token
   fallback on an auth failure stays: it is a credential fix, not a retry.
7. Persisted: the classification and `resets_at` are in the session record,
   and `hrafnar sessions` prints what the run printed. The record names the
   auth method a claude run used (saved login, ambient token, or the token
   command; today it marks only the token command), never the account,
   email or token itself.
8. The same line and exit status through `-H` from another host.
9. Never inferred from noise: a run with an answer is never blocked, and
   codex's reconnect notices never trigger it.
10. Documented and tested: `docs/failures.md`, `docs/run.md`, `--help`,
    `CHANGELOG.md`, and fixtures built from the real outputs below.

Out of scope, to be filed in `bz`: runs whose caller has died, and any shared
record of "this harness is blocked until X" that callers could consult before
launching.

## The claude token command

Each fact is tagged with its source: [ref] `reference/claude.md`, [read]
read directly in code or config, [probe] observed in a run on 2026-12-19,
[operator] the operator's word, [verified] reported by one agent and
confirmed by a second from the quoted record or code, with spot checks by
hand.

- [ref] On a fresh run, an auth failure classified `AuthFailure::BeforeWork`
  is retried once as a new session with the token `claude_token_command`
  prints, when the command is configured and the child has no ambient
  token. `Unknown` is never retried.
- [ref] A message or resume never replays. A session's credential source is
  fixed when the session is created.
- [ref, probe] A quota failure (429) is not `authentication_failed`, so it
  never triggers the token fallback. The bygg, dm6 and speilegg probes
  showed no fallback attempt.
- [read] The configured command reads an `export CLAUDE_CODE_OAUTH_TOKEN=`
  line from `~/.folk.zshrc`. Its `sed` pattern requires the line to start
  with optional whitespace and `export`, so a line starting with `#` is
  skipped. [operator] On bygg that line is commented out.
- [ref, probe] Claude Code does not pass `CLAUDE_CODE_OAUTH_TOKEN` to the
  commands it runs: `claude auth status` from this session on plantasjen
  showed the same saved login with and without `env -u` of the variable,
  and the logged-out probe reached the token command.
- [probe] `claude auth status` names the account of a saved login, but for
  a token (dm6) says only `Auth token: CLAUDE_CODE_OAUTH_TOKEN`.
- [read] A session row carries `credential: token_command` when the
  session was created with the token command's token, and no `credential`
  field otherwise (`src/sessions.rs`). So the record already tells the
  token command apart, but not a saved login from an ambient token.
  `hrafnar sessions` does not print it.
- [probe] Today's claude run on plantasjen has `credential: token_command`.
  dm6's quota run has no `credential` field: it used dm6's saved login or
  an ambient token, and the record cannot say which.

Intended behaviour:

- Auth on a fresh run: the token fallback runs as today. `blocked: auth` is
  reported only when it has nothing left: no command, the command printed
  nothing, the token was rejected, or the verdict was `Unknown`. The line
  names what was tried.
- Auth on a message or resume: `blocked: auth` naming the session's
  credential source, never replayed.
- Quota: `blocked: quota`, naming which credential ran out (login or token).
  No fallback to the token by default, because that moves work to another
  account without anyone choosing it, and on a message or resume would move
  the session's history there. An opt-in for fresh runs only is an open
  decision below.

## Observed output, per harness

Tags as above. Probes were one-word prompts on 2026-12-19, with the build at
f33288d. Logged-out states were made with an empty home (`CODEX_HOME`,
`GROK_HOME`, or `HOME` for claude, since hrafnar refuses a set
`CLAUDE_CONFIG_DIR`).

### claude 2.1.352 and 2.1.353

- [probe] Out of usage (bygg, dm6, speilegg through `hrafnar -H`): result
  error with `terminal_reason: api_error`, API status 429, text "You've hit
  your weekly limit" and "resets 3am (Europe/Oslo)", no date. hrafnar:
  `turn failed:` with that text, exit 1, `not auto-resuming`.
- [verified] bygg's row for that run stores the text as `response` and in
  the digest's `turn_error`; the top-level `error` is null and `cost_usd` is
  -0.0.
- [verified] The "no date" holds for `claude -p` only. The interactive
  session's message of the same limit read "resets Dec 20, 3am
  (Europe/Oslo)". The text's form depends on the mode; the fields do not.
- [probe] The stream hrafnar reads (`claude -p --output-format stream-json
  --verbose`, 2.1.353 on bygg, 2026-12-19) classifies it in fields, in
  three places:
  - a `rate_limit_event` before the assistant message, with
    `rate_limit_info.status: rejected`, `resetsAt` (epoch seconds),
    `rateLimitType: seven_day`, `overageStatus: rejected`;
  - the synthetic assistant message (`model: <synthetic>`), with
    `error: rate_limit`, `api_error_status: 429`, `api_error:
    usage_limit_reached`, `api_error_type: rate_limit_error`, and
    `api_error_params` carrying the same `rate_limit_info`, `limit_kind:
    weekly` and the English `plan_limit_line`;
  - the `result`: `is_error: true`, `terminal_reason: api_error`,
    `api_error_status: 429`, `api_error: usage_limit_reached`,
    `api_error_type: rate_limit_error`, and also `credential_expires_at`.
  [probe] The transcript of the bygg run through hrafnar keeps the same
  `resetsAt`, `rateLimitType` and `apiError`. So quota and its reset time
  are readable from fields, with no text parsing.
- [verified] The operator's interactive transcript of the 2026-12-18 cutoff
  (line 4226, 22:55:48.780Z) carried the same fields, plus
  `overageDisabledReason: org_level_disabled` and a `quotaLimits` object.
- [probe] The `init` event's `apiKeySource` is `none` both for bygg's login and
  for dm6's ambient `CLAUDE_CODE_OAUTH_TOKEN`, so it cannot tell hrafnar the
  auth method. hrafnar must record it from what it set up itself: the token
  command's token, an ambient token, or neither.
- [probe] dm6's token got the same `resetsAt` (1797732000) as bygg's
  login, which supports the operator's belief that they are one account.
- [probe] A run with usage left (kdbrain) emitted no `rate_limit_event` at
  all: system events, the assistant message, the result.
- [probe] Not logged in (plantasjen, empty home): the token command ran first and
  printed nothing, and hrafnar said so. Then `turn failed: claude reported an
  error (terminal_reason: api_error): Not logged in`, "Please run /login",
  exit 1, a session id, zero usage.

### codex 0.179.0

- [probe] Not logged in (plantasjen, empty `CODEX_HOME`): codex exits 1 before any
  session with stderr "Error: Not logged in. Run `codex login` or set
  CODEX_API_KEY." and a stack backtrace. hrafnar: no session, `run died
  without a final answer`, and it filed an incident. The reason appears only
  in the quoted stderr.
- [verified] Out of usage (bygg's `sessions.jsonl`, 11 rows from
  2026-08-13 to 2026-12-08, on older codex builds): stated failure "You've
  hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase
  more credits or try again at Dec 10th, 2026 8:49 AM." (the latest). All
  11: exit 1, `captured` false, `turns` 0, every token count 0, and an
  incident filed. The Dec 8 run's rollout, read below, shows 419k input
  tokens, so these rows lose the usage as well as the turns.
- [verified] The text drifts: rows up to 2026-10-06 link
  `chatgpt.com/codex/settings/usage`, later ones `chatgpt.com/settings/usage`;
  the three oldest use an ASCII apostrophe, later ones U+2019. The
  2026-11-22 row says only "try again at 11:23 PM."
- [verified] In 6 of the 11 rows `response` holds a mid-turn progress
  message, not the error, though `captured` is false. Whether a run
  answered must come from `captured` and the stated failure, never from a
  non-empty `response`.
- [verified] 9 rows on bygg have `Reconnecting...` notices in `turn_error`;
  the sampled ones are codex runs from 2026-08 to 2026-10 that answered
  (`captured` true, exit 0).
- [read] The current adapter routes a bare notice (prefix `Reconnecting...
  `) to `retry_notice` instead: `is_retry_notice` in
  `src/harness/codex/rollout.rs`. A `turn.failed` always sets
  `turn_error`, whatever its text. [verified] Codex fills a `turn.failed`
  that has no error of its own with the last error notification, which can
  be a retry notice, else the literal "turn failed" (codex source, the exec
  processor's `last_critical_error`).

From hrafnar's code:

- [read] The incident gate is `suspicious && !interrupted`, with
  `suspicious = !captured || !status.success()`, and the comment says "A
  stated failure is still bundled" (`src/harness/codex.rs`). So both a
  not-logged-in run and a usage-limit run file an incident on the current
  build.
- [verified, probe] Not logged in returns `Ok`, not `Err`: no
  `thread.started`, so no session id, and nothing on stdout, so no stated
  reason. The text is the placeholder "(codex produced no final answer)"
  plus the stderr, the only place the reason appears. The digest calls it
  a death because nothing is stated and the exit is non-zero. No resume:
  `after_run` in `src/app/launch.rs` reports a run with no session id
  without a "not auto-resuming" line. The probe's output matches.
- [read] hrafnar sets `RUST_BACKTRACE=1` on the codex child
  (`src/harness/codex.rs`), so a codex that exits through an error prints
  its backtrace on every hrafnar run. That explains the probe's backtrace.
- [verified] Usage limit: codex prints `thread.started` before any turn, so
  there is a session; `error` plus `turn.failed` set the stated reason,
  `stated_failure` holds, and auto-resume is refused with "not
  auto-resuming: codex stated a reason". A reason beside a captured answer
  would veto nothing.

From the codex source, `research/codex`: HEAD 640a5d9e (2026-12-12), crate
version `0.0.0`. [verified] It is an ancestor of the `rust-v0.179.0` tag,
176 commits behind and none ahead (GitHub compare). The commits between
them touching the paths below change none of the facts here, except one:
0.179.0 adds a never-retried auth kind for an access program requiring
stronger sign-in (`daybreak_red_strong_session_required`, on 403 and stream
errors). That rests on commit lists and patch searches, not a full read of
0.179.0. All facts below are [verified] against the snapshot:

- Not logged in: `exec/src/lib.rs` checks auth before the thread starts
  and bails with the literal "Not logged in. Run `codex login` or set
  CODEX_API_KEY."; `cli/src/main.rs` prints it to stderr as `Error:
  {err:?}` and exits 1. Nothing on stdout. The check runs only for the
  built-in OpenAI provider with no `base_url` override, no workload
  identity, and not fork-only. A second pre-session exit,
  `enforce_login_restrictions`, prints its error with no `Error:` prefix
  and no backtrace, and exits 1.
- Other auth failures: a ChatGPT login whose refresh fails ends with fixed
  texts in `login/src/auth/manager.rs`: refresh token expired, reused or
  invalidated, the generic "Your access token could not be refreshed.
  Please log out and sign in again.", and an account mismatch ending
  "Please sign in again." Never retried; can happen mid-turn as `error`
  plus `turn.failed`. A 401 that is not recovered (a bad API key) becomes
  `UnexpectedStatus`, retried with backoff and `Reconnecting...` notices,
  then "unexpected status 401 Unauthorized: {body}" with url, cf-ray and
  request id suffixes. 403 `invalid_workspace_selected`,
  `codex_workspace_access_denied` and `access_program_not_enabled` are
  their own never-retried kinds.
- Out of usage: a 429 whose body has `error.type == "usage_limit_reached"`
  becomes `UsageLimitReached` with `resets_at` (epoch seconds),
  `plan_type`, `limit_window_minutes` and the rate-limit snapshot. Under
  that type, `error.code == "spend_limit_reached"` becomes
  `GatewaySpendLimitExceeded` instead. Type `usage_not_included` becomes
  `UsageNotIncluded`; `insufficient_quota` (type or code),
  `credit_balance_exhausted` and `organization_usage_limit_exceeded`
  (codes) become `QuotaExceeded`. All are never retried.
- `codex_error_info`: `UsageLimitReached`, `QuotaExceeded` and
  `UsageNotIncluded` all map to `usage_limit_exceeded`, the value the Dec 8
  rollout shows. `GatewaySpendLimitExceeded` has its own value.
- A `usage_limit_reached` body that fails to deserialize falls through to
  the transient rate-limit kind, so a quota-out could then read as a rate
  limit.
- The text varies by plan: Plus gets an upgrade hint, Team and Business
  "send a request to your admin", Free and Go "Upgrade to Plus", Pro,
  ProLite and ProMax the "Visit https://chatgpt.com/settings/usage to
  purchase more credits" wording seen on bygg, Enterprise, Edu and unknown
  plans a plain form. Also a promo variant, a per-model variant ("You've
  hit your usage limit for {limit_name}. Switch to another model now"), and
  four workspace texts, two "out of credits" and two "spend cap", none
  saying "usage limit". It uses U+2019 in "You've". Most variants end " or
  try again at X." or " or try again later."; the plain form ends " Try
  again at X." or " Try again later."
- The reset in the text is the codex process's local time, no zone:
  "11:23 PM" on the same day, else "Dec 10th, 2026 8:49 AM".
- None of that structure reaches the exec JSONL hrafnar reads: its error
  event is `{"type":"error","message":...}` only, and the processor drops
  `codex_error_info` and `will_retry`. The rollout, not stdout, is the
  structured route.
- A 429 without those body types becomes "exceeded retry limit, last
  status: 429 Too Many Requests". It is retried only when the server sent
  retry advice, then ends ". Try again at YYYY-mm-dd HH:MM:SS UTC.";
  without advice it fails at once, ending ". Try again later. If this keeps
  happening, check your provider's rate limits." That "Try again at" is a
  rate limit, not quota.
- Exec exits 1 for any failed or interrupted turn, and for any error
  notification that will not be retried, so the exit status separates
  nothing.

From the rollout of the Dec 8 quota-out run on bygg, all [read]
(`~/.codex/sessions/2026/12/08/rollout-2026-12-08T19-33-27-01a256ee-...`):

- The turn did real work first: 11 model requests and 419k input tokens
  over about 66 seconds, every one at `used_percent: 100`. So the limit
  can land mid-turn, after work, and the row's `turns 0` undercounts it.
- It ends with `task_complete` carrying `last_agent_message: null` and
  `error: {"message": "You've hit your usage limit. ... try again at Dec
  10th, 2026 8:49 AM.", "codex_error_info": "usage_limit_exceeded"}`
  (snake case; the message has U+2019).
- Every `token_count` carries `rate_limits` with `limit_id: codex`,
  `primary: {used_percent: 100.0, window_minutes: 10080, resets_at:
  1796888996}`, `credits: {has_credits: false, balance: "0"}`,
  `plan_type: prolite`. 1796888996 is 2026-12-10 07:49:56Z, 08:49 in Oslo:
  the same instant as the text.
- The last `token_count` before `task_complete` is a different limit,
  `limit_id: premium` with `primary: null`. The reset must be taken from
  the snapshot of the limit that ran out, not from the last one.

### agy 1.6.1

- [probe] Not logged in (bygg, twice): "Error: authentication required. Run
  'agy' to log in, then retry." hrafnar: `agy did not start a turn`, no
  session, exit 1. [read] hrafnar's `agy did not start a turn` prefix comes
  from `src/harness/agy.rs`; the rest is agy's own text.
- [verified] Out of usage (bygg's `sessions.jsonl`, four rows 2026-12-17
  09:52:23Z to 09:55:16Z): "Individual quota reached. Please upgrade your
  subscription to increase your limits. Resets in 2h50m40s." plus
  `AGY_ERROR` with `status: RESOURCE_EXHAUSTED`, `error_code: 429`,
  `retryable: true`. Stated failure. The digest records agy's own exit 3 as
  `exit_code 3` on all four.
- [verified] One fresh run (session `d10fe1f1`) hit it mid-turn after 148k
  input tokens. The other three were resumes that hit it at once, with no
  usage.
- [verified] The reset is relative: across the four rows it counts down
  2h50m40s, 2h49m56s 44 seconds later, then 2h47m47s about two minutes
  after that. An absolute time is the row's time plus the duration.

### grok 1.0.116

- [probe] Logged in, it answers (bygg, run directly since no profile
  carries grok).
- [probe] Not logged in (bygg, empty `GROK_HOME`, run directly): stdout `{"type":"error","message":"Not signed in. To
  authenticate without a browser, run: grok login --device-code ..."}`,
  the same text on stderr after `Error:`, exit 1, no session id.
- [ref] `reference/grok.md`: every prompt error is that same typed error line
  with no session id, and a rate limit on the first request prints the
  same shape as a missing login. So for grok the message text is the only
  thing telling auth from quota.
- Out of usage: not observed.

### Where the bygg evidence lives

Worth reading again for the lateral tickets.

- The interactive session that ran out of claude usage on 2026-12-18 around
  22:55Z, while working on hrafnar:
  `bygg:~/.claude/projects/-home-folk-Programs-hrafnar/f7f60cca-f6fb-4b5f-ae15-ab74e76da734.jsonl`.
- `bygg:~/.local/share/hrafnar/sessions.jsonl` and the launch journal under
  `bygg:~/.local/share/hrafnar/launches/journal/`, for example
  `spar-102-103-partner-h4v9x2kq7ruz.jsonl`.
- The codex usage-limit incident:
  `bygg:~/.local/share/hrafnar/incidents/2026-12-08T18-34-35Z-codex-01a256ee-...`.

All four paths exist (verified).

## Harness state per host, 2026-12-19

Every cell is [probe] (a one-word run, or `hrafnar list` for "not
installed"), except where marked.

| Host | claude | codex | agy | grok |
|---|---|---|---|---|
| plantasjen | works, through the token command (the row's `credential`) | works | works | not installed |
| bygg | out of weekly usage until 03:00 Oslo | works, but not through `-H` (see below) | not logged in | works (in no profile) |
| dm6 | out of weekly usage; token [operator] | works | not installed | not installed |
| speilegg | out of weekly usage | not installed | not installed | not installed |
| kdbrain | works | not installed | not installed | not installed |

[operator] The operator believes bygg, dm6 and speilegg share one claude account, dm6
reaching it through a token. That fits all three hitting the same weekly
limit. Until it resets, any of them reproduces claude out of usage.

## What we do not know

- Which account each claude credential belongs to. `claude auth status` does
  not say for a token, and nothing found on the CLI does. hrafnar does not
  need to know it: it reports which credential ran out, not whose it is.
- Whether the dm6 quota run through `hrafnar -H` used dm6's ambient token
  or its saved login: its row has no `credential`, which rules out only the
  token command.
- Claude's fields for limits other than `seven_day` (a five-hour session
  limit, an organisation limit), and whether `resetsAt` is always present.
- Whether `rate_limit_event` appears on a run that is allowed but near its
  limit (a warning), which must not read as blocked. It is absent on a run
  well within it. Classify from `status: rejected` and the result's
  `api_error`, never from the event's presence.
- Whether a 0.179.0 rollout of a usage limit looks the same as the Dec 8
  one, which came from an older codex. The source says it should; no
  0.179.0 rollout of one has been seen.
- Whether `usage_not_included` (a plan without codex) should read as auth
  rather than quota: codex maps it to `usage_limit_exceeded`, so the
  rollout field alone cannot tell them apart; the text can.
- The full 0.179.0 source for these paths: it was checked by commit list
  and patch search, not read.
- Agy's out-of-usage output for any limit other than "Individual quota".
- Grok out of usage, and the exact text of its rate-limit error. Its
  not-logged-in output is known; `research/grok-build` may hold the rest.
- How a blocked run's exit status interacts with exit 3 (processes left
  running) and 7 (deadline): which outranks which.
- How `-H` carries a new exit status and record field today.

## Open decisions

- One exit status for blocked, or one each for auth and quota. Free today:
  4, 5, 6.
- Whether `blocked` is its own fact on `Outcome` beside `stated` and
  `stopped`, or a `StopKind`. It must survive the summary round trip, which
  `AuthFailure` today does not (it is never persisted).
- How the no-session failures produce the same output and record as an
  in-session one. Today they take two different paths: agy's is the `Err`
  of a turn that never started, codex's an `Ok` run with no session id.
- An opt-in to fall back to the claude token on a quota failure, fresh runs
  only. Recommended: not by default.
- The form of `resets_at` when a harness gives only text (agy's relative
  duration). Claude and codex do not need it: claude's epoch is in its
  stream, codex's in its rollout.

## Lateral findings, to file in `bz`

The first is [probe, read], the last [verified] by reading the code; the
rest are [verified] against bygg's records.

- `hrafnar -H bygg --harness codex` says codex is not installed. The relay
  runs `hrafnar __serve` under whatever PATH the host gives an ssh command
  (`REMOTE_COMMAND` in `src/remote/client.rs`). bygg's lacks
  `~/.npm-global/bin`, where codex lives; dm6's has it. The same run from an
  interactive shell on bygg works.
- Runs whose caller has died run to completion unread. The agy run of
  launch `spar-102-103-partner-h4v9x2kq7ruz` (session `a08a040c`) ran 4m50s
  in all, 4m10s of it after its caller, a claude subagent, was killed by
  the weekly limit. The run used 3M input tokens in total; how many came
  after the caller died is not recorded.
- `sessions.jsonl` holds both prompts in every row, and the response when
  there is one: 128.6 MB and 13,818 rows on bygg, the largest row 96 KB.
- The claude 429 row stores the error text as `response`, with `error` null
  and `cost_usd` -0.0.
- Codex usage-limit rows record every token count as 0 and `turns` as 0,
  though the run can have done real work first.
- agy's own exit 3, recorded as the digest's `exit_code`, reads like
  hrafnar's exit 3.
- One caller (same `parent_run`) resumed agy session `5526c978` into a
  quota wall at 09:53:07Z and again at 09:55:16Z, after being told it reset
  in nearly three hours.
- A comment in `src/harness/codex.rs` names "Codex 0.147.0" as a fact about
  the current codex: a hard-coded version that has gone stale.
