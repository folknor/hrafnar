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
    `docs/sessions.md`, `docs/session-log.md`, `docs/tree.md`,
    `docs/claude-token.md`, `docs/deadline.md`, `docs/message.md`,
    `docs/deliver.md` and `docs/launches.md` where their behaviour changes,
    `--help`, `CHANGELOG.md`, and the fixtures in "Design".

How each point is met is the "Design" section, agreed in a spar with codex
(five exchanges, 2026-12-19, ending with no remaining correctness
objection).

Out of scope, to be filed in `bz`: any shared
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
  dm6's quota run has no `credential` field. That rules out only the
  recorded token-command policy: it may have used dm6's saved login, an
  ambient token, or a profile-supplied token or `ANTHROPIC_API_KEY`, and
  the record cannot say which.
- [ref claude.md] On 2.1.353 a login session resumed with a made-up
  `ANTHROPIC_API_KEY`, or a made-up `CLAUDE_CODE_OAUTH_TOKEN`, got an
  ordinary 401, and resumed on the login afterwards. Claude's changelog
  says `claude -p` stops before continuing a session of another account;
  that stop has not been seen, so its output and exit status are unknown.

How the design treats the token command is under "Design", sections 2, 4,
5 and 7.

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
  also moved hrafnar's global config, so plantasjen's config was copied
  into the empty home's `.config/hrafnar/config.toml`; that is how the
  command stayed configured. It also moved the `~/.folk.zshrc` the command
  reads, so the empty result says nothing about the real token setup; it
  shows only the path where the command yields no token. What the child
  actually received was not recorded.

### codex 0.179.0

- [probe] Not logged in (plantasjen, empty `CODEX_HOME`): codex exits 1
  before any session. Its stderr, in order: "Reading prompt from stdin...",
  then "Error: Not logged in. Run `codex login` or set CODEX_API_KEY.",
  then a stack backtrace. hrafnar: no session, `run died without a final
  answer`, and it filed an incident. The reason appears only in the quoted
  stderr.
- [verified] The "Reading prompt from stdin..." line is codex's notice for
  a prompt it reads from stdin without being told to: hrafnar passes no
  prompt and no `-` (`src/harness/codex.rs`), which selects
  `RequiredIfPiped`. An explicit `-` selects `Forced`, which prints no
  notice; `exec resume SESSION_ID -` takes the same path
  (`exec/src/cli.rs`, `exec/src/lib.rs`). With a managed worktree the login
  branch can append " Could not remove unused checkout at ..." to the same
  line.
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
- [read] hrafnar sets `RUST_BACKTRACE=1` on the codex child by default
  (`src/harness/codex.rs`); a profile's env is applied after and can
  override it. That explains the probe's backtrace. It is not guaranteed:
  codex's direct error exits, such as `enforce_login_restrictions`, print
  no backtrace at all.
- [verified] Usage limit: codex prints `thread.started` before any turn, so
  there is a session; `error` plus `turn.failed` set the stated reason,
  `stated_failure` holds, and auto-resume is refused with "not
  auto-resuming: codex stated a reason". A reason beside a captured answer
  would veto nothing.

From the codex source, `research/codex`: HEAD 640a5d9e (2026-12-12), crate
version `0.0.0`. [verified] It is an ancestor of the `rust-v0.179.0` tag
(commit def35dcf), 176 commits behind and none ahead, by the GitHub compare
`openai/codex` 640a5d9e...def35dcf; the tag is not in the local checkout.
A search of the commits between them touching the paths below found one
relevant change: 0.179.0 adds a never-retried auth kind for an access
program requiring stronger sign-in (`daybreak_red_strong_session_required`,
on 403 and stream errors). That search covers commit lists and patch text,
not a full read of 0.179.0, so it does not prove nothing else changed. All
facts below are [verified] against the snapshot:

- Not logged in: `exec/src/lib.rs` checks auth before the thread starts
  and bails with the literal "Not logged in. Run `codex login` or set
  CODEX_API_KEY."; `cli/src/main.rs` prints it to stderr as `Error:
  {err:?}` and exits 1. Nothing on stdout. The check runs only for the
  built-in OpenAI provider with no `base_url` override, no workload
  identity, and not fork-only. A second pre-session exit,
  `enforce_login_restrictions`, prints its error with no `Error:` prefix
  and no backtrace, and exits 1. [verified] Its texts are in
  `login/src/auth/manager.rs`: two forced-login-method mismatches (fixed
  strings, no ids), a workspace mismatch and a missing workspace id (both
  embedding ids), a credential loading failure, and an optional
  logout-failure suffix; some of these log the user out.
- [verified] `GatewayLoginRequired` (`model-provider/src/gateway_auth.rs`)
  is a credential needing user action, never retried, but it maps to the
  catch-all `CodexErrorInfo::Other`, so nothing structured tells it apart.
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
  status: 429 Too Many Requests", optionally with a request id. It is
  retried only when the server sent retry advice. When retries end, the
  text ends ". Try again at YYYY-mm-dd HH:MM:SS UTC." only if the remaining
  advised delay is positive, else ". Try again later. If this keeps
  happening, check your provider's rate limits." That "Try again at" is a
  rate limit, not quota. `flex_unavailable` on a 429 is its own
  never-retried kind, outside `is_usage_limit`. In release builds the first
  quick WebSocket reconnect prints no notice, so a retry need not show a
  `Reconnecting...` line.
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
- [read] A complete payload as recorded, its id shortened:
  `{"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached.
  Please upgrade your subscription to increase your limits. Resets in
  2h50m40s.","status":"RESOURCE_EXHAUSTED","error_code":429,"code_kind":"http","retryable":true,"error_id":"c91a9221-..."}`.
  The status, the code, the quota literal and the duration are all in one
  payload.
- [read] Today's adapter takes the first `AGY_ERROR` payload, truncated to
  2,000 characters, from an 8 MiB stderr head decoded lossily
  (`src/harness/agy.rs`), and clears the answer whenever a payload exists,
  even beside a nominal success.
- [verified] One fresh run (session `d10fe1f1`) hit it mid-turn after 148k
  input tokens. The other three were resumes that failed at once; [read]
  their rows say `usage_unreported: true`, and the adapter cannot know a
  failed resume's own spend (`AgyStream::own_usage`, `src/harness/agy.rs`),
  so their spend is unknown, not zero.
- [verified] The reset is relative: across the four rows it counts down
  2h50m40s, 2h49m56s 44 seconds later, 2h49m50s six seconds after that,
  then 2h47m47s about two minutes later; each row time plus its duration
  lands near 12:43Z. [read] A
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
- [verified] grok's source (`research/grok-build`, a shallow checkout at
  2bdd1d6a) gives a rate-limited request its own ACP code, -32003, but the
  headless typed error drops that code; it can carry usage beside the
  message. The message is the provider's detail when there is one, else one
  of two fixed fallbacks (OAuth, API key), and an API-key upsell can be
  rewritten to fixed team copy; the formatted text is sanitized before
  emission. Free usage running out is marked by the provider code
  `subscription:free-usage-exhausted`, which the formatter replaces with a
  fixed `FREE_USAGE_USER_MESSAGE`; the same message slot can also carry
  provider detail, so that copy is weaker evidence than the code. In-turn
  auth failures (`SamplingError::Auth`, HTTP 401) become ACP
  `auth_required`, which the headless error path also drops; those paths
  are untested. The missing-login message is fixed in `headless.rs`.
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
- Whether claude 2.1.352, the oldest version on these hosts, carries the
  same quota fields: they were seen on 2.1.353 only.
- The output and exit status of claude's account-switch stop on resume.
- A live sample of codex's `enforce_login_restrictions` exits; their texts
  are known from source only.

## Design

Agreed in two spars with codex: five exchanges after the first review, and
three after the second, each ending with no remaining correctness
objection. Names are provisional; behaviour is not.

### 1. Where the verdict lives

`blocked: Option<Blocked>` on `HarnessResult` (`src/harness/result.rs`),
beside `session_id` and `output`, whatever `output` is. One accessor for
launch policy, recording and rendering. `output` keeps its meaning: `Err`
for a turn never established, `Ok` when one was. Codex not logged in moves
from today's `Ok` with no session id to `Err`, since it never established a
turn. `Blocked` holds the kind (auth or quota), the harness's own text, and
`resets_at` with its basis. `auth_inputs` is an invocation fact of its own
(point 7), not part of `Blocked`.

Rejected: a `StopKind` (`stopped` means "message it to continue", and an
interrupt clears it), and a typed `Err` for pre-turn plus an `Outcome` fact
for in-turn (one verdict across two interfaces, lost from `outcome_of` and
`summary_of`).

Turn establishment is three states: confirmed turn, confirmed no turn, and
unknown (a lost or truncated `thread.started`, a child that may have taken
work). A process that spawned but established no turn returns its process
evidence (exit code, signal, a stderr excerpt) through a changed adapter
boundary, so the record keeps a digest for it: captured false, usage
unreported, and turns 0 only for confirmed no turn. `error` keeps the
pre-turn error text, `turn_error` the in-turn stated text; `blocked` is a
separate field.

Raw refusal evidence is captured before anything clears it (claude and agy
clear `stated` on interruption today). It is promoted to `blocked` only
after the invocation's own answer and stop rules have run (`Outcome::ended`,
codex's answer arbitration), and only when the invocation has no accepted
answer (`has_answer()`, captured or recovered), never judged by retained
text. A refusal and a hrafnar stop are both recorded when both are
established; no ordering between them is needed or claimed, because the
stop's rules govern the status, the interrupted bit and the handoff (point
4), and the matchers never match a cancellation record or an error produced
by cancellation. A refusal reported before hrafnar later reaped the process
(the codex watchdog after a terminal error) stands.

Attribution is vetoed when: claude went on after its last result, or the
result is unreadable; a codex classification drawn from the rollout has no
sealed span for this invocation (pre-turn codex needs no rollout); agy
stdout shows a protocol fault, or a payload or result names another
conversation.

Adapter-internal continuations: classification is per process, and the
invocation's verdict is the last process's terminal evidence, vetoed by the
invocation's accepted-answer state. A grok wake that fails while the
earlier answer stays accepted is not blocked. An agy denial continuation
that is refused carries its own refusal and reset separately from the
session it preserves, so the session survives without losing the verdict.

### 2. What classifies

Only the harness's own classification, only by positive match.

| harness | auth | quota |
|---|---|---|
| claude | today's predicate in full (`auth_error`, a stated reason, `terminal_reason: api_error`, a readable last result, no work after it), except a result whose `api_error` is the string `usage_limit_reached`; that field is read by a tolerant decoder separate from `ClaudeResult`, so a non-string value changes nothing | a positively failed terminal result (`is_error: true`, `terminal_reason: api_error`) with `api_error` the string `usage_limit_reached`; it wins over a latched auth event, clears `auth` entirely, and bars the auth fallback |
| codex | pre-turn: exit 1, `thread.started` absent on a complete read, and stderr's first line exactly `Error: Not logged in. Run `codex login` or set CODEX_API_KEY.`, alone or followed only by codex's own ` Could not remove unused checkout at ` continuation, with or without a backtrace after; in-turn: the terminal record (below) with `codex_error_info: unauthorized`; the forced-login-method mismatches of `enforce_login_restrictions` (fixed strings, no ids), as their own subtype | the terminal record with a `codex_error_info` among the five wire strings `usage_limit_exceeded`, `gateway_spend_limit_exceeded`, `api_key_spend_limit_exceeded`, `project_spend_limit_exceeded`, `organization_spend_limit_exceeded` (a provider `usage_not_included` arrives as `usage_limit_exceeded`) |
| agy | the adapter's existing "did not start a turn" detail exactly the "authentication required" line | at least one `AGY_ERROR` payload, and every one has `status: RESOURCE_EXHAUSTED`, `error_code: 429`, and a `short_error` that after the `RESOURCE_EXHAUSTED (code 429): ` prefix starts with "Individual quota reached." |
| grok | the anchored startup shape grok's headless mode emits for a missing login (`headless.rs`), not a bare "Not signed in." prefix | unclassified |

`auth` means this invocation needs a different or renewed sign-in; `quota`
means the provider refused it on usage or plan limits.

hrafnar invokes codex with an explicit `-` on fresh runs and resumes, so
codex reads the prompt from stdin as `Forced` and prints no "Reading prompt
from stdin..." notice before the login error; the argv is a test.
`thread.started` is tracked as its own three-state fact (observed, absent on
a complete read, unknown), not inferred from `session_id`, which a resume
pre-fills.

Codex's terminal record: the last `event_msg` whose `payload.type` is
`task_complete`, bound to this invocation's top-level turn by the
`root_turn_id` and `turn_id` of its `task_started`, read from
`payload.error.codex_error_info` and `payload.error.message`. The matched
turn must remain the final top-level turn attributable to the invocation:
a later top-level `task_started`, completed or not, means no
classification. Completions or aborts of other turns, and later bookkeeping
such as `token_count`, may coexist. The verdict needs a complete suffix
after the matched record. It decides over stdout's `turn.failed`, and a
rollout-only refusal is enough.

Agy's payloads: every marked record parsed from complete original lines,
dropped bytes accounted for, and the read boundary kept separate from EOF;
a malformed payload, a truncated line or a read that did not complete
leaves the run unclassified. On stdout only a protocol fault or a result
naming another conversation vetoes; a nominal `SUCCESS` beside an otherwise
valid quota payload is still quota, as the adapter already trusts stderr
over that flag.

Unclassified, and so stated as today: transient 429s and capacity (with
classification independent of reconnect notices, their count, the retry
suffix and any request id), `flex_unavailable`, codex's backoff-path 401s,
transient refresh failures, workspace and access-program denials,
`enforce_login_restrictions`'s workspace cases, `GatewayLoginRequired`
(it maps to `CodexErrorInfo::Other`), grok's in-turn auth paths, a death
with 401 noise, and a claude resume refused after an account switch, whose
shape is unknown. That list is bounded to the inspected source and
observations. No substring search of `response`, stderr or transcripts
beyond the exact shapes above.

Exit 9 promises only "the provider refused this request on usage or plan
limits". It covers plans that never reset and per-model limits, so it never
promises that waiting helps unless a reset is known.

### 3. Reset time

`resets_at` (UTC epoch seconds) and `basis`, persisted together; absent
means unknown.

- claude, basis `exact`: the candidate is an `assistant` event with
  `parent_tool_use_id` null, `message.model == "<synthetic>"`, top-level
  `api_error == "usage_limit_reached"`, and
  `api_error_params.rate_limit_info.status == "rejected"`, between the
  previous result and the terminal one; the reset is its
  `api_error_params.rate_limit_info.resetsAt`. Exactly one candidate gives
  a reset; none or several give unknown. Coverage is tracked over the
  terminal result's own event interval, malformed envelopes included, and
  a stream that did not reach EOF makes the reset unknown. Reset trouble
  never touches the quota verdict, which the terminal result alone decides.
- agy, basis `estimated`: "Resets in" then at least one of `Nh`, `Nm`,
  `Ns` in that order, then ".", with checked arithmetic, from the last
  matching payload, anchored at the instant hrafnar read that payload's
  line, captured in the reader, never recomputed. A missing or unparsable
  duration: unknown, quota kept.
- codex: unknown. No rollout field ties a reset to the failure. On Dec 8
  the last `token_count` before `task_complete` is `limit_id: premium`,
  `primary: null`; it is inferred, not established, to be the snapshot
  written from the error itself. Codex's text names the time in its
  process's local zone with no offset, and its short form drops the date
  relative to an unrecorded "now", so it is not parsed; it is shown
  verbatim.

Rendered as an absolute time with an explicit UTC offset, or `unknown`. A
row from before this feature has no `blocked` at all.

### 4. Exit status

8 for auth, 9 for quota. Three facts are kept apart: the selected invocation
(what is displayed), the recovery disposition (what recovery did, or why it
did not run), and the command status, sealed after settlement and
supervisor arbitration as today.

Precedence, for the command whose supervisor owns the status: a
supervisor-owned exit (signal, overdue) first, [read] since
`Lifecycle::settle` returns it whatever the command reports; then 3 (left
running); then 7 when the deadline is why there is no accepted result; then
8 or 9 when the selected invocation is blocked; then 1. An interrupt keeps
its status. A watchdog reaping a process after an established refusal is
not a supervisor stop: 8 or 9.

The deadline promotes 8 and 9 to 7 as it does 1 today (`TaskOutcome::exit`
promotes only `Failed` now). Causality is a typed `recovery_stopped` set at
the cancellation boundary, never a late `stop_requested()` snapshot, so the
token helper's stop is no longer flattened to a string. Confirmation of
entry decides selection, cancellation decides exit: every boundary where
the deadline stops the fallback (before settling, during the helper or the
lock, before entry, the replacement itself) gives 7; a fallback that had
already failed on its own before the deadline gives 8; a deadline arriving
after a replacement's accepted refusal leaves that refusal's status.

`-H` and nested commands decode 8 and 9; an older client reads them as 1.
The `-H` caller's status keeps the relay's own uncertainty verdict (3 for
an unconfirmed admitted launch), so it can differ from the remote seal. A
sender whose queued message a running launch took keeps today's delivery
status 0. `hrafnar message` that runs its own turn and is blocked exits 8 or
9. A launch inspector reads the sealed status and says unconfirmed when
there is none, never reconstructing it from a digest.

### 5. Multi-attempt launches

- Claude token fallback: the `StatedFailure` branch stays and the fallback
  runs inside it first. The first attempt's `blocked: auth` is a fact from
  when it is observed, written by `settle_abandoned`; "provisional" applies
  only to the launch verdict. A replacement is selected only on evidence
  that it entered the harness: a recognized harness protocol event, or a
  recognized pre-init refusal. A profile wrapper's banner, the keeper's
  `Spawned` alone (it is also sent for a child killed before `exec`), a
  pre-exec death or a lost acknowledgement leave the first selected and the
  replacement's execution uncertain, with its record and settlement
  obligations kept. No token, a failed helper or a refused lock leave the
  first selected with the reason the fallback did not happen.
- Recovery is journaled per source attempt, with a checked append, not the
  best-effort journal note: an intent event before a replacement is
  admitted, an outcome event once entry is confirmed or fails. If the
  intent cannot be written, the replacement is not admitted. If the outcome
  cannot be written after the replacement entered, the replacement keeps
  and settles its actual result and the recording failure is surfaced. An
  inspector with the intent only reports the outcome as unrecorded. A
  launch that later took a message keeps its recovery events; the
  message's turn is a new attempt. The launch's final record names the
  selected attempt.
- Codex auto-resume: a blocked resume wins the launch; the first death keeps
  its incident and row; the launch view shows both. A resume blocked as an
  `Err` writes no session row, so the original death stays the session's
  latest row: that is the contract. The audit record keeps the requested
  session id even when no turn was established, and `sessions ID` adds a
  line naming any later blocked audit-only attempt of the same session,
  project and harness, in invocation order.
- Queued messages: "closed" means declining the current take only, when the
  selected or the last launched invocation is blocked; no
  `launches::Closure` is published, so a successful replacement stays
  messageable. Otherwise `take_message`'s existing requirements apply,
  keeping the distinction between the selected result and the receipt run.
  The message returns to its sender, whose own command continues under its
  existing rules: `--no-continue` still refuses, admission gates apply, and
  a turn it starts that is blocked exits 8 or 9.
- Receipts carry the message's delivery disposition separately from the
  sidecar disposition, with both the targeted run's and the final run's
  identities. An intentional audit-only refusal is distinguished from a
  recording failure: a waiting sender gets not-delivered (exit 4) with the
  refusal as the reason, not today's "no recorded handoff" exit 1, and
  `--no-continue`, `--launch` and `hrafnar interrupt` report it the same
  way. `interrupt` reports its own interruption and the refusal
  independently.
- No incident and no auto-resume for a blocked invocation; `after_run`
  vetoes resume on `blocked` itself, independently of `stated`.

### 6. Where it shows

- Live: printed once, on stdout, as a digest, for `Ok` and `Err` alike, by
  one renderer that owns a blocked invocation. `blocked: auth` or `blocked:
  quota` replaces `turn failed:` as the first outcome line, the harness's
  text after it, then `resets:` (time and basis, or `unknown`), then the
  next move (below). Interim model text, refusal text and process
  diagnostics stay separate fields through recording and rendering, so
  none leaks into another; interim text from a mid-turn refusal is printed
  labelled as interim. Suppressed for a blocked invocation:
  `claude_auth_retry`'s bare stated-failure line (the fallback disposition
  line replaces it), `run_launch`'s "not auto-resuming", the "run died"
  note, the generic stderr error line of a pre-turn refusal, codex's
  fallback text with its stderr and backtrace, and the stall hint. Kept:
  `run_message`'s warning that another turn was interrupted, the claude
  warning that a prompt may have been recorded, teardown warnings, and
  `render_result`'s unresolved-claim warning (its parameter renamed off
  `blocked`).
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
  session, or a claude `BeforeWork` auth refusal, gets no session row. A
  quota verdict clears `auth`, so a claude quota refusal is written as a
  row where session identity and recording policy permit one: the session
  holds the prompt, and resuming it after the reset is legitimate.

### Next move

Rendered from typed evidence and receipt facts in priority order, so
overlapping cases cannot tell a caller to replay while execution is
uncertain:

1. Settlement: exit 3 or an unconfirmed status leads, and the provider
   advice after it is conditional.
2. Execution uncertainty: a replacement whose entry is unknown, or possible
   earlier work. Tool activity proves possible work, not edits attributable
   to this invocation, so the advice says the run may have acted and not to
   replay blindly.
3. Receipt facts: a message that already interrupted another turn; a
   message not delivered because of the refusal.
4. Provider advice. Auth: missing login (log in to that harness); refresh
   permanently rejected (log out and sign in again); forced-method mismatch
   (use the required sign-in method); token helper missing, failed or
   printed nothing (fix `claude_token_command`); replacement refused (the
   token is rejected too); credential variables present but refused (the
   advice names them as present, never as the one the provider rejected);
   an unclassified resume failure with changed inputs. Quota: exact reset
   (another harness now, or this one after the time); estimated reset
   (likewise, saying it is approximate); no reset (another harness, or
   check the plan or spend limits, which may not reset).

### 7. Claude credentials

`credential` on the session row stays the session's inheritance policy.
Per invocation, `auth_inputs` records the credential variables
(`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`) that hrafnar's fallback
predicate counts as usable in the child's effective environment, each with
its origin: `ambient`, `profile` or `token_command` (the token injected for
this invocation). It is documented as exactly that, not as what claude
selected. An explicit empty or whitespace-only override is recorded as its
own entry, flagged empty. The usable test is one predicate shared with the
fallback's ambient-token check. It is an invocation fact on the session
row, the audit entry (which also starts copying `credential`) and the
journal attempt. Serialized with a custom (de)serializer keeping three
states: `[]` observed empty, rendered "no tracked credential variables
supplied"; `null` when no spawn was requested; absent on older rows. It is
recorded from the environment hrafnar built for any spawn it requested. A
token command that yielded nothing is a fallback outcome, not an input.
hrafnar never claims which credential ran out.

Privacy: the guarantee covers the new metadata. `auth_inputs` holds
variable names and origins, never values. Redaction is applied to
output-bound strings before truncation, on every new copy (the refusal
text, the stderr excerpt, journal fields), with classification and stop
types kept typed rather than collapsed into strings; the redactor learns
`ANTHROPIC_API_KEY` as well as the OAuth token. Provider text is otherwise
kept as today: it can carry account or workspace ids, and sanitizing it is
out of scope.

### 8. Required fixtures

Built from complete wire records, the real outputs above where they exist:

- claude: a latched auth event with a `usage_limit_reached` result (quota,
  no fallback, `auth` cleared, row written); an auth event closed by a
  non-API stop (no auth, no fallback); a non-string `api_error` (today's
  answer unchanged).
- codex: the logged-out stderr with immediate EOF and with a backtrace,
  fresh and resume, and the `-` argv; a refused resume with a known session
  id and no `thread.started`; a quota refusal only in the rollout with a
  stale retry notice on stdout (no incident, no resume); the Dec 8 order,
  the earlier `codex` window with a valid reset, then the `premium`
  snapshot, then `task_complete` (quota, reset unknown, not borrowed); a
  snapshot after `task_complete` (bookkeeping); a provider
  `usage_not_included` arriving as `usage_limit_exceeded` (quota) and a
  literal `usage_not_included` wire value (not quota); a refusal for turn A
  then a later top-level `task_started` (unclassified); a refusal followed
  by a watchdog reap (exit 9); an answer kept beside a post-turn compaction
  quota error (not blocked).
- agy: one payload, two agreeing, two disagreeing, a truncated line, an
  incomplete read, a duration with no component, a nominal `SUCCESS`
  beside a valid quota payload (quota), and a denial continuation refused.
- grok: a wake that fails while the earlier answer stays accepted (not
  blocked).
- launches: a claude replacement killed before `exec` that still sends
  `Spawned` (first selected); a replacement that never entered, the first
  refusal selected, ending on the deadline (exit 7, selected attempt,
  recovery events and status all shown by `--launch`); a successful
  fallback followed by a queued message; an intentional audit-only refusal
  with waiting senders (`message`, `--no-continue`, `--launch`,
  `interrupt`); a refusal racing interrupt, deadline, signal and leftover
  processes (exit, seal, digest and handoff agree); a remote launch that
  seals a refusal while the caller cannot confirm settlement.
- history: every projection, live and persisted, old rows included, with
  absent, `null` and `[]` kept apart; provider text containing either
  tracked credential (no new disclosure).

## Implementation chunks

Landed one after another, each by an Opus agent, each depending only on
the ones before it. Each ends in a commit the orchestrator gates with
`brokkr check` and audits before the next starts. A chunk that changes
user-visible behaviour carries its own docs, `--help` and `CHANGELOG.md`
entry.

6. Exit status and recovery policy: 8 and 9 in `src/exit.rs` and their
   precedence; the deadline promoting them through a typed
   `recovery_stopped`; `after_run` vetoing resume on `blocked`; decoding
   over `-H` and nested commands; the watchdog-reap case exiting 9.
7. Multi-attempt launches: replacement selection on evidence of entry;
   recovery journaled per source attempt, intent and outcome, with a
   checked append; `settle_abandoned` writing the first refusal; a blocked
   codex auto-resume winning; the audit record keeping the requested
   session id.
8. Messages and handoffs: `take_message` declining after a blocked
   invocation, no closure published; receipts carrying delivery apart from
   the session row; a refused audit-only handoff reaching a waiting sender
   as not delivered (exit 4); `interrupt` reporting interruption and
   refusal independently.
10. Rendering and views: one renderer owning a blocked invocation, with the
    listed suppressions, kept warnings and labelled interim text; the
    next-move advice in its priority order; `sessions ID`, `--run`,
    `--launch` and their JSON forms, the transcript substitution suppressed
    for a blocked row, the supplement line for later blocked attempts; a
    final reconciliation of the docs.

## Lateral findings, to file in `bz`

These are [verified] against bygg's records, except where marked.

- [probe] bygg's PATH for an ssh command lacks `~/.npm-global/bin` and
  `~/.cargo/bin`; only its `~/.zshrc` adds them, so codex runs over `-H`
  fail there until the operator moves the PATH setup into `~/.zshenv`.
  Host configuration, not hrafnar's; the refusal now says so.
- `hrafnar message` reads the session log with its text once, after the
  claim, though it shows none: `resume_record` hands the row to
  `harness::InheritedSettings::from_record` (`src/harness/launch.rs`),
  which takes a `SessionRecord`. Make it generic over the row's text and
  that read goes `Elided` like the others. Flipping `Snapshot`'s default to
  `Elided` was refused: the remaining full-text readers show the text, and
  `SessionRow`'s default stays `String`, the type rows are written as.
- `hrafnar message ID --dry-run`, with or without `--no-continue`,
  previews none of the refusals the session-addressed `steer` makes on the
  run in flight before publishing (a relay cycle, an uninterruptible
  harness, an owner without the mailbox, a launch closed to messages); the
  `--launch` dry run now does, through `message_launch::run_refusal` and
  `refuse_cycle`, which the session `steer` could share.
- The `--dry-run` broker probe (run and message alike) creates
  `<data>/broker` and sweeps dead sockets there, as a real start does;
  harmless housekeeping, but a dry run is not quite write-free. Not
  documented in `docs/run.md` beyond "starts one and stops it".
- `hrafnar sessions ID` and `--run` still read every project's audit file
  whole (about 96 MB on plantasjen, under 0.5 s); only lines the session log
  does not already hold are parsed whole. A lazy index that parses only the
  nodes a command shows would cut the rest, at the cost of finding a damaged
  line only when it is shown.
- The claude 429 row stores the error text as `response`, with `error` null
  and `cost_usd` -0.0.
- Codex usage-limit rows record every token count as 0 and `turns` as 0,
  though the run can have done real work first.
- The persisted digest views (`print_digest_summary`, and the `--launch`
  and `--run` JSON through `AttemptView` and `sessions::tree::Node`) do not
  yet read the row's `blocked`; `--help`'s digest legend and
  `docs/failures.md` do not list the `blocked:` and `resets:` lines. Both
  are chunk 10's, noted so it does not miss them.
- One caller (same `parent_run`) resumed agy session `5526c978` into a
  quota wall at 09:53:07Z and again at 09:55:16Z, after being told it reset
  in nearly three hours.
- claude_compat puts a started turn's stderr `detail` into `Turn::text`,
  the answer slot, where agy now keeps a death's stderr on
  `Digest::stderr`. One place for a turn's stderr evidence across
  adapters (claude, maki, codex, grok deaths) would make the digest and
  `jq 'select(.digest.stderr)'` cover every harness.
- `Spawned::excerpt` keeps the first 2000 characters of stderr: a long
  run's warnings ahead of a crash trace push the trace out of the excerpt.
  A head-and-tail excerpt would keep both.
- [read] `contained::Contained::launch` runs `self.finish(&status)` on a
  failed `go()` (a lost `Spawned` acknowledgement, a post-fork failure)
  and drops the `Finished` it returns, status and leftovers both. An
  adapter can then only report `NotEstablished::before_spawn`, so a
  process that was forked before its launch failed records no digest and
  no leftovers; only the ledger's teardown verdict reaches the record.
  Return the `Finished` with the error so the adapter can build a
  `Spawned` from it.
- [read] `RecordCtx::row` (`src/app/launch.rs`) records `error` with
  `to_string()`, the outermost context only. claude_compat and agy build a
  no-turn error as `write_err.context(e.to_string())` when the prompt
  write failed, so the row keeps the no-turn detail and drops the write
  failure under it; `{:#}` would keep both.
- [read] The live view of an `Err` (`render_result`) does not print the
  digest a no-turn process now carries; that is chunk 10's one renderer.
- [read] Codex's blocked auth carries no typed subtype: a missing login,
  a forced-login-method mismatch and a rejected refresh (`unauthorized`)
  differ only by `Blocked.text`, so chunk 10's next-move advice must either
  match those fixed texts or `Blocked` gains a subtype then.
- [read] A codex stopped by hrafnar (stall watchdog, interrupt, signal)
  before `thread.started` keeps the `Ok` path, since its termination and
  `quiet_secs` live only on the `Outcome`; only a codex that ended on its
  own is an `Err` with `no_turn`. A no-turn `Err` writes no incident bundle,
  because `Spawned` has no `incident_path` to record it; the stderr head is
  the only evidence kept.
- [read] Until chunk 6 vetoes auto-resume on `blocked`, a codex refusal
  seen only on the rollout (stdout carried no `turn.failed`) auto-resumes
  once; real usage-limit runs also print `error` plus `turn.failed`, which
  already vetoes. The fixture for a refusal followed by a watchdog reap
  (exit 9) is chunk 6's.
- [read] agy's `interpret` (`src/harness/agy.rs`) promotes stdout's
  nominal `SUCCESS` to an answer without checking that stderr was read
  whole (`AgyStderr::whole`): only `first_payload` vetoes it, and a stderr
  read that ends on an error, its torn tail now reported skipped rather
  than offered, sets no payload. Gate the promotion on `stderr.whole()`,
  and reword the `AgyStderr::eof` doc, which still says the unterminated
  tail is offered as a line after a read error. The `refusal`
  attributability check on `AgyStream` has the same missing `eof` key.
- [unverified, from a spar partner's read] claude's
  `ClaudeMetrics::conclude` (`src/harness/claude_stream.rs`) returns an answer or a blocked verdict without requiring
  `results_read.eof`; only `work_after_result`, set by `skipped`, vetoes a
  stale result when unread bytes follow it. A stream that ends on a read
  error with nothing pending after the last result still concludes
  answered. Whether that should be unverified is open.
- [read] agy's `interpret` (`src/harness/agy.rs`) builds the pre-`init`
  detail with `truncate(head.trim(), AGY_DETAIL_MAX)` from raw stderr, and
  `invoke` redacts that no-turn error only afterwards, whole; a credential
  straddling the cut keeps its head beside the `...` mark. Hand `interpret`
  the redactor `run_agy_process` already builds, or the head redacted.
- [read] Outside claude, only the copies hrafnar adds are redacted (the
  refusal text, a no-turn error and stderr excerpt, agy's quoted payload).
  Answers and stated reasons (codex `turn.failed` and the stderr codex's
  fallback text appends, grok's stated failure, agy's `result.error`), the
  live lines of a failed agy or grok continuation, and maki's denials pass
  as the harness gave them, so a credential a profile hands one of those
  children is recorded if it echoes it.
- [read] `Harness::withheld_env` (`src/harness/kind.rs`) withholds only
  `CLAUDE_CODE_OAUTH_TOKEN`; an ambient `ANTHROPIC_API_KEY` reaches every
  harness's child.
- [unverified] Which of `ANTHROPIC_API_KEY` and `CLAUDE_CODE_OAUTH_TOKEN`
  claude uses when both are set is not probed. The token fallback no longer
  runs beside either, on policy: the child's own explicit credential was
  what failed.
- `auth_inputs` is on the session row, audit line and journal row; no
  view prints it yet, nor the audit line's `credential`. The JSON forms
  carrying it are chunk 10's.
- [read] The agy matchers rest on one host's agy 1.6.1 (two logged-out
  runs, four quota rows); the grok one on grok-build's 1.0.45 source and a
  1.0.116 probe whose full text was not recorded. A wording change in
  either harness turns the verdict off silently (it falls back to today's
  stated failure). A `scripts/` probe re-recording the logged-out output of
  both after an upgrade would keep them testable.
