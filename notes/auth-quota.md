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
3. The next move, stated. For auth, what was tried and what to fix. For
   quota, when it resets where a harness says so reliably, else `unknown`,
   and that another harness is the way on now.
4. Dedicated exit statuses, 8 for auth and 9 for quota, so a calling agent
   never parses text to learn it should switch harness or wait.
5. The same answer whether or not a turn was established. When not logged
   in, codex, agy and grok fail before any turn, and claude inside one. Out
   of usage can land mid-turn, after work, on claude, codex and agy.
6. No incident, no auto-resume, no retry, no queued message taken for a
   blocked run. The claude token fallback on an auth failure stays: it is a
   credential fix, not a retry.
7. Persisted on the invocation's records and shown by every view that shows
   its digest. The record lists the credential inputs hrafnar supplied to a
   claude run, never the account, email or token itself.
8. The same line and exit status through `-H` and nested commands.
9. Never inferred from noise: only a positive match on the harness's own
   terminal evidence classifies, and a run with an answer is never blocked.
10. Documented and tested: `docs/failures.md`, `docs/run.md`,
    `docs/sessions.md`, `docs/session-log.md`, `docs/claude-token.md`,
    `docs/message.md` and `docs/launches.md` where their behaviour changes,
    `--help`, `CHANGELOG.md`, and fixtures built from the real outputs
    below.

How each point is met is the "Design" section, agreed in a spar with codex
(five exchanges, 2026-12-19, ending with no remaining correctness
objection).

Out of scope, to be filed in `bz`: runs whose caller has died, any shared
record of "this harness is blocked until X" that callers could consult before
launching, sanitizing account or workspace ids out of provider text, and a
claude token fallback on quota.

## The claude token command

Each fact is tagged with its source: [ref] a `reference/` page, named,
[read] read directly in code, config or a record, [probe] observed in a run
on 2026-12-19, [operator] the operator's word, [verified] reported by one
agent and confirmed by a second from the quoted record or code, with spot
checks by hand.

- [ref claude.md] On a fresh run, an auth failure classified
  `AuthFailure::BeforeWork` is retried once as a new session with the token
  `claude_token_command` prints, when the command is configured and the
  child has no ambient token. `Unknown` is never retried.
- [read] The order is: claude runs, its auth verdict is read, the failed
  attempt is settled and audited, and only then is the token command run
  (`claude_auth_retry` in `src/app/launch.rs`). Its diagnostic can print
  before the failed attempt's own output does.
- [ref claude.md] A message or resume never replays. A session's credential
  source is fixed when the session is created.
- [read] The fallback fires only on a main-agent `authentication_failed`
  event closed by a result; it does not look at the HTTP status
  (`src/harness/claude_stream.rs`). [probe] The weekly-limit 429s on bygg,
  dm6 and speilegg triggered no fallback. Other limit types are unobserved.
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

How the design treats the token command is under "Design", points 2, 5
and 7.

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
- [verified] The interactive session's message of the same limit, a day
  earlier, read "resets Dec 20, 3am (Europe/Oslo)". Two observations, so
  the text's form varies; what makes it vary (mode, distance to the reset,
  version) is not established. Both carried the same `resetsAt` field.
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
  login. That is consistent with the operator's belief that they are one
  account, but a shared reset schedule would look the same.
- [probe] A run with usage left (kdbrain) emitted no `rate_limit_event` at
  all: system events, the assistant message, the result.
- [probe] Not logged in (plantasjen, `HOME` moved to an empty directory):
  `turn failed: claude reported an error (terminal_reason: api_error): Not
  logged in`, "Please run /login", exit 1, a session id, zero usage. The
  token command's "printed nothing" line printed above it. Moving `HOME`
  also moved the `~/.folk.zshrc` the command reads, so that empty result
  says nothing about the real token setup; it shows only the path where
  the command yields no token.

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
  incident filed.
- [read, verified] Three different measures, not one loss. `turns` counts
  completed turns, so 0 is right for a failed one. The digest's token
  counts are zero because usage is unknown on a non-zero exit; the Dec 8
  row says so with `usage_unreported: true`, the older rows predate that
  flag. The current adapter also builds a `usage_ledger` from the rollout
  span, which can keep the spend the digest cannot
  (`src/harness/codex/ledger.rs`). Whether these rows carry one is not
  checked.
- [verified] The text drifts: rows up to 2026-10-06 link
  `chatgpt.com/codex/settings/usage`, later ones `chatgpt.com/settings/usage`;
  the three oldest use an ASCII apostrophe, later ones U+2019. The
  2026-11-22 row says only "try again at 11:23 PM."
- [verified] In 6 of the 11 rows `response` holds a mid-turn progress
  message, not the error, though `captured` is false. [read] Whether a run
  answered is `Outcome::has_answer()`, which counts an answer captured or
  recovered from the rollout (`src/harness/outcome.rs`); a row needs both
  `captured` and `recovered_from_transcript` read. Never a non-empty
  `response`.
- [verified] 9 rows on bygg have `Reconnecting...` notices in `turn_error`;
  the sampled ones are codex runs from 2026-08 to 2026-10 that answered
  (`captured` true, exit 0).
- [read] The current adapter routes a bare notice (prefix `Reconnecting...
  `) to `retry_notice` instead: `is_retry_notice` in
  `src/harness/codex/rollout.rs`. A well-formed `turn.failed` sets
  `turn_error` whatever its text; one whose `error.message` is not a string
  leaves the previous value. [verified] Codex fills a `turn.failed`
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
- Other auth failures: a ChatGPT login whose refresh is permanently
  rejected ends with fixed texts in `login/src/auth/manager.rs`: refresh
  token expired, reused or invalidated, the generic "Your access token
  could not be refreshed. Please log out and sign in again.", and an
  account mismatch ending "Please sign in again." That maps to
  `RefreshTokenFailed`, never retried, `codex_error_info: unauthorized`,
  and can happen mid-turn as `error` plus `turn.failed`. [read] A transient
  refresh failure is retried instead, and a policy failure becomes
  `Fatal` (`core/src/client.rs`). A 401 that is not recovered (a bad API
  key) becomes `UnexpectedStatus`, retried with backoff and
  `Reconnecting...` notices, then "unexpected status 401 Unauthorized:"
  with the provider's message where one can be extracted; url, cf-ray and
  request id suffixes are optional. 403 `invalid_workspace_selected` and
  `codex_workspace_access_denied` share one never-retried kind,
  `access_program_not_enabled` has another. Workspace-restriction messages
  embed workspace and account ids. Runtime assertion failures and paused
  or revoked instances can also 401 or 403 without a retry.
- [ref codex.md] An older codex was seen dying mid-turn with stderr full of
  WebSocket `401 Unauthorized`, from an API key missing a scope: no stated
  reason, so a death. Whether current codex still does that is unknown.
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
- [read] Before any of that, `parse_terminal_provider_error`
  (`codex-api/src/error.rs`) catches three codes on a 429 or a stream
  error: `api_key_spend_limit_exceeded`, `project_spend_limit_exceeded`
  and `organization_spend_limit_exceeded`, each persisted as a
  `codex_error_info` of the same name. Codex's own
  `CodexErrorInfo::is_usage_limit` (`protocol/src/protocol.rs`) is true
  for exactly five values: `usage_limit_exceeded`, those three, and
  `gateway_spend_limit_exceeded`.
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
- [read] The rollout's reset is not guaranteed. The persisted
  error carries a message and an optional `codex_error_info`, no reset;
  the rate-limit snapshot, each of its windows, and each window's reset
  are optional, and the session records a snapshot on a usage limit only
  when it has one. So codex can format a reset into its text and persist
  none, or have neither.
- [read] Codex deliberately keeps an already completed answer when an optional
  post-turn compaction hits a usage limit (`core/src/session/turn.rs`): a
  quota error beside an answer.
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

- The turn did real work first: 11 tool calls and 419k input tokens over
  about 66 seconds. So the limit can land mid-turn, after work.
- It ends with `task_complete` carrying `last_agent_message: null` and
  `error: {"message": "You've hit your usage limit. ... try again at Dec
  10th, 2026 8:49 AM.", "codex_error_info": "usage_limit_exceeded"}`
  (snake case; the message has U+2019).
- Every `token_count` but the last carries `rate_limits` with `limit_id:
  codex`, `primary: {used_percent: 100.0, window_minutes: 10080,
  resets_at: 1796888996}`, `credits: {has_credits: false, balance: "0"}`,
  `plan_type: prolite`. 1796888996 is 2026-12-10 07:49:56Z, 08:49 in Oslo,
  the text's minute.
- The last `token_count`, 3 ms before `task_complete`, is a different
  limit: `limit_id: premium`, `primary: null`. Its token totals equal the
  previous `token_count`'s, so no model response produced it. Inferred:
  it is the snapshot codex records from the usage-limit error itself
  (`update_rate_limits` on `UsageLimitReached`, `core/src/session/turn.rs`),
  and that snapshot carried no reset. The full `codex` window with
  `resets_at` came from ordinary responses before it, so nothing in the
  rollout ties a reset to the failure. [read] hrafnar's rollout reader
  keeps only the latest non-null `rate_limits` across the whole read,
  surviving `task_started` (`src/harness/codex/rollout.rs`).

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
  input tokens. The other three were resumes that failed at once; [read]
  their rows say `usage_unreported: true`, and the adapter cannot know a
  failed resume's own spend (`AgyStream::own_usage`, `src/harness/agy.rs`),
  so their spend is unknown, not zero.
- [verified] The reset is relative: across the four rows it counts down
  2h50m40s, 2h49m56s 44 seconds later, then 2h47m47s about two minutes
  after that; each row time plus its duration lands near 12:43Z. [read] A
  row's time is stamped after the process ended and was torn down, not
  when agy measured the duration, so that sum is approximate.

### grok 1.0.116

- [probe] Logged in, it answers (bygg, run directly since no profile
  carries grok).
- [probe] Not logged in (bygg, empty `GROK_HOME`, run directly): stdout `{"type":"error","message":"Not signed in. To
  authenticate without a browser, run: grok login --device-code ..."}`,
  the same text on stderr after `Error:`, exit 1, no session id.
- [ref grok.md] Every prompt error is that same typed error line with no
  session id, and a rate limit on the first request prints the same shape
  as a missing login. The error line's lack of a session id does not show
  that no session started: hrafnar decides that from grok's `events.jsonl`
  (`src/harness/grok/mod.rs`).
- [read] grok's source (`research/grok-build`, at 559751fd) gives a
  rate-limited request its own ACP code, -32003, but the headless JSON
  error carries only the message. The message is the provider's detail
  when there is one, else one of two fixed fallbacks (OAuth, API key).
  Free usage running out is marked by the provider code
  `subscription:free-usage-exhausted`, which the formatter turns into its
  own wording. So on stdout grok's rate limit and its quota differ only
  in text, and the text is the provider's.
- Out of usage: not observed live.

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
installed"), except where marked. "Not installed" means not found on the
PATH of an interactive shell on that host; bygg's codex shows that the
PATH a `-H` run gets can differ.

| Host | claude | codex | agy | grok |
|---|---|---|---|---|
| plantasjen | works, through the token command (the row's `credential`) | works | works | not installed |
| bygg | out of weekly usage until 03:00 Oslo | works, but not through `-H` (see below) | not logged in | works (in no profile) |
| dm6 | out of weekly usage; token [operator] | works | not installed | not installed |
| speilegg | out of weekly usage | not installed | not installed | not installed |
| kdbrain | works | not installed | not installed | not installed |

[operator] The operator believes bygg, dm6 and speilegg share one claude
account, dm6 reaching it through a token. [probe] All three hit the same
weekly limit with the same reset, which is consistent with that.

## What we do not know

- Which account each claude credential belongs to. `claude auth status` does
  not say for a token, and nothing found on the CLI does. The design does
  not need it: it records the inputs hrafnar supplied, not whose they are.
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
- The full 0.179.0 source for these paths: it was checked by commit list
  and patch search, not read.
- Agy's out-of-usage output for any limit other than "Individual quota".
- Grok out of usage live. Its source shows the quota marker does not
  survive its headless formatter, so grok quota stays unclassified until a
  live sample shows a usable discriminator.
- The text of codex's second pre-session exit, `enforce_login_restrictions`;
  it stays unclassified.

## Design

Agreed in the spar. Names are provisional; behaviour is not.

### 1. Where the verdict lives

`blocked: Option<Blocked>` on `HarnessResult` (`src/harness/result.rs`),
beside `session_id` and `output`, whatever `output` is. One accessor for
launch policy, recording and rendering. `output` keeps its meaning: `Err`
for a turn never established, `Ok` when one was. Codex not logged in moves
from today's `Ok` with no session id to `Err`, since it never established a
turn. `Blocked` holds the kind (auth or quota), the harness's own text,
`resets_at` and its basis, and for claude `auth_inputs`.

Rejected: a `StopKind` (`stopped` means "message it to continue", and an
interrupt clears it), and a typed `Err` for pre-turn plus an `Outcome` fact
for in-turn (one verdict across two interfaces, lost from `outcome_of` and
`summary_of`).

Set when a positive match on this invocation's terminal evidence states a
refusal and the invocation has no answer (`has_answer()`, captured or
recovered). Vetoed when hrafnar's own interrupt, signal or deadline ended
the turn before that evidence, or when an unverified condition undermines
attribution: claude went on after its last result or it is unreadable; no
sealed codex rollout span for this invocation; agy lines naming another
conversation. A refusal reported before hrafnar later reaped the process
(the codex watchdog after a terminal error) stands. A refusal and a hrafnar
stop, both established, are recorded as two observations whatever their
order; the matchers never match a cancellation record or an error produced
by cancellation.

### 2. What classifies

Only the harness's own classification, only by positive match.

| harness | auth | quota |
|---|---|---|
| claude | main-agent `authentication_failed` closed by a result whose `api_error` is not `usage_limit_reached`, after the token fallback settled | terminal result `api_error: usage_limit_reached`; it wins over a latched auth event and bars the auth fallback |
| codex | pre-turn: exit 1, no `thread.started`, stderr's first line exactly `Error: Not logged in. Run `codex login` or set CODEX_API_KEY.`; in-turn: terminal `task_complete` with `codex_error_info: unauthorized` | terminal `task_complete` with a `codex_error_info` among codex's five `is_usage_limit` values, `usage_not_included` included |
| agy | the adapter's existing "did not start a turn" detail exactly the "authentication required" line | every `AGY_ERROR` payload in the run has `status: RESOURCE_EXHAUSTED` and "Individual quota reached." in its own `short_error` |
| grok | the typed error line's message starting "Not signed in." | unclassified |

Everything else stays as today: transient 429s and capacity, codex's
backoff-path 401s, transient refresh failures, workspace and access-program
denials, `enforce_login_restrictions`, a death with 401 noise. No substring
search of `response`, stderr or transcripts beyond the exact shapes above.

Exit 9 promises only "the provider refused this request on usage or plan
limits". It covers plans that never reset and per-model limits, so it never
promises that waiting helps unless a reset is known.

### 3. Reset time

`resets_at` (UTC epoch seconds) and `basis`, persisted together; absent
means unknown.

- claude, basis `exact`: from `rate_limit_info.resetsAt` on the one
  main-agent synthetic message with `api_error: usage_limit_reached` and
  `status: rejected` between the previous result and the terminal one.
  None or several such messages: unknown, quota kept.
- agy, basis `estimated`: the duration in the last matching payload's
  `short_error`, anchored at the instant hrafnar read that payload's line,
  captured in the reader, never recomputed.
- codex: unknown. No rollout field ties a reset to the failure: on Dec 8
  the snapshot written from the error itself is the last `token_count`,
  `limit_id: premium`, `primary: null`. Its text names the time in the
  codex process's local zone with no offset, and its short form drops the
  date relative to an unrecorded "now", so it is not parsed; it is shown
  verbatim.

Rendered as an absolute time with an explicit UTC offset, or `unknown`. A
row from before this feature has no `blocked` at all.

### 4. Exit status

8 for auth, 9 for quota. Three facts are kept apart: the selected invocation
(what is displayed), the recovery disposition (what recovery did, or why it
did not run), and the command status, sealed after settlement and
supervisor arbitration as today. The command status is 8 or 9 when the
selected invocation is blocked and nothing outranks it: 3 (left running)
outranks everything as today, 7 applies when the deadline is why there is
no accepted result, signals as today, an interrupt keeps its status. A
watchdog reaping a process after an established refusal is not a
supervisor stop: 8 or 9. `-H` and nested commands decode 8 and 9; an older
client reads them as 1. A sender whose queued message a running launch took
keeps today's delivery status 0. `hrafnar message` that runs its own turn
and is blocked exits 8 or 9. A launch inspector reads the sealed status and
says unconfirmed when there is none, never reconstructing it from a digest.

### 5. Multi-attempt launches

- Claude token fallback: the `StatedFailure` branch stays and the fallback
  runs inside it first. The first attempt's `blocked: auth` is a fact from
  when it is observed, written by `settle_abandoned`. A replacement that
  spawned is selected, whatever it then did; one that did not spawn (no
  token, helper failed, lock refused, spawn failed) leaves the first
  selected, with the reason the fallback did not happen and the
  replacement's error kept on the launch. The deadline stopping it gives 7.
- Codex auto-resume: a blocked resume wins the launch; the first death keeps
  its incident and row; the launch view shows both.
- Queued messages: the queue is closed when the selected or the last
  launched invocation is blocked; otherwise `take_message`'s existing
  requirements apply, keeping the existing distinction between the selected
  result and the receipt run. The message returns to its sender, whose own
  command continues under its existing rules: `--no-continue` still refuses,
  admission gates apply, and a turn it starts that is blocked exits 8 or 9.
- No incident and no auto-resume for a blocked invocation.

### 6. Where it shows

- Live: printed once, on stdout, as a digest, for `Ok` and `Err` alike.
  `blocked: auth` or `blocked: quota` replaces `turn failed:` as the first
  outcome line, the harness's text after it, then `resets:` (time and basis,
  or `unknown`), then the next move. No "run died" note beside it, no
  generic stderr error line for a pre-turn refusal, no codex backtrace (that
  is hrafnar's own `RUST_BACKTRACE=1` default).
- `sessions ID`: when the blocked invocation is the row displayed; a later
  invocation displaces it as any row does. The codex transcript answer
  substitution is suppressed for a blocked row.
- `sessions --run ID` and `sessions --launch ID`: the history guarantees
  once their records are written. `--launch` names the selected attempt,
  stored explicitly on the launch record, and the sealed status, and lists
  earlier blocked attempts.
- JSON forms of those views carry `blocked` (kind, text, `resets_at`,
  `basis`) and, for claude, `auth_inputs`.
- Session-log eligibility is unchanged: a refusal that established no
  session, or a claude `BeforeWork` refusal, gets no session row.

### 7. Claude credentials

`credential` on the session row stays the session's inheritance policy.
Per invocation, `auth_inputs` lists the credential variables present and
non-empty after trimming in the child's effective environment
(`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`), each with its provenance:
`ambient`, `profile` or `token_command` (the token injected for this
invocation). The non-empty test is one predicate shared with the fallback's
ambient-token check. Serialized: `[]` observed empty, rendered "no tracked
credential variables supplied"; `null` for an invocation that never
spawned; absent on older rows. A token command that yielded nothing is a
fallback outcome, not an input. hrafnar never claims which credential ran
out.

### 8. Required fixtures

From the real outputs above, plus: a claude result with a latched auth
event and `usage_limit_reached` (quota, no fallback); a codex rollout with a
terminal quota error and a later `premium` snapshot (quota, reset unknown);
a codex refusal followed by a watchdog reap (exit 9); a claude launch whose
replacement never spawned, the first refusal selected, ending on the
deadline (exit 7, all three facts in `--launch`); agy runs with one, two
agreeing and two disagreeing payloads; a codex answer kept beside a
post-turn compaction quota error (not blocked).

## Lateral findings, to file in `bz`

The first is [probe, read]; the rest are [verified] against bygg's records.

- `hrafnar -H bygg --harness codex` says codex is not installed. The relay
  runs `hrafnar __serve` under whatever PATH the host gives an ssh command
  (`REMOTE_COMMAND` in `src/remote/client.rs`). bygg's lacks
  `~/.npm-global/bin`, where codex lives; dm6's has it. The same run from an
  interactive shell on bygg works.
- A run outlived its dead caller. hrafnar has caller-loss handling
  (`StopCause::CallerLost`, the remote lifeline); why it did not apply to
  this caller, a Claude Code subagent, is not established. The agy run of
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