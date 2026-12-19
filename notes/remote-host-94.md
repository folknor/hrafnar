# hrafnar#94: run hrafnar on another tailnet host (-H)

Transient working report: everything known so far, and the current
position, for the next spar round. Nothing durable cites this file.

## The item

`bz show 94`. A `--host HOST` / `-H HOST` flag that runs hrafnar on another
host of the tailnet. hrafnar must already be installed there, and the binary
there must match the local one; a mismatch is refused. Undecided in the
ticket: what "match" compares; which commands take the flag; which project
directory is used there and how `-C` resolves; the transport and what a
dropped link or a local Ctrl-C does; where the run is recorded.

Comment 2: the harness version check runs in the hrafnar that launches the
harness, against that host's binaries, and its result is data
(`VersionCheck`), so a caller can show a remote refusal and ask a host what
it has before sending work. The bounds are compiled in, so matching
binaries also means matching bounds. This landed in 4e94fb9.

Comment 3: bz, cowbell, deploy and kvakk already talk over the tailnet and
are worth reading first.

## Sources this report draws on

- The scout report from bygg, `.plans/swarm/scout-94.md` there (Sonnet,
  2026-12-18, at 839ceba): footprint, history, siblings, 12 lateral
  findings. Summarised below where it bears.
- An implementer on bygg (Opus) sparred two rounds with an agy partner
  (session 48c4306a) and stopped on a usage limit before any edit. Its
  briefs and agy's answers are summarised under "Prior spar".
- One codex round here (session 01a28db0), under "Codex round 1".
- Facts checked in this tree, marked as such.

## Facts

### hrafnar

- Version is the constant `0.1.0`; there is no build id compiled in, no
  build.rs and no `--version` flag (scout L2).
- `brokkr install` stamps an ELF section `.brokkr.build_info` with
  `sha COMMIT clean y|n`. bz reads it with a std-only ELF parser, cowbell
  with objcopy (scout 7.5, 12.1, 12.2).
- `config::hostname()` is raw `gethostname`, not lowercased or shortened.
  It keys `[_projects.HOST]` and `[_sandbox.HOST]` and is compared by
  equality on rows, receipts and `message --launch` (scout 7.7, 7.8, L1).
  Every sibling normalises host names (lowercase, first label).
- Records, claims, in-flight markers, fences, the launch lock
  (`/tmp/hrafnar.lock`), the keeper tree, the broker socket, caller hook
  observations, `claude_token_command` and writable-root derivation are all
  host-local state (scout 7.7, 7.9; reference/steering.md).
- The broker relays a nested hrafnar's whole command to the outer hrafnar
  on the same host: a unix SOCK_SEQPACKET socket, the command's stdio passed
  as descriptors, peer authentication by pidfd and keeper ancestry. It
  cannot cross hosts. `nested()` runs first in `app::run`, so `-H` typed
  inside a session is executed by the outer hrafnar (scout 7.3, L5).
- Broker client signal rules: first SIGINT/SIGTERM forwarded and graceful,
  second forced, third or the deadline ends the client with 128+n; SIGKILL
  cannot be forwarded and the broker stops the command on disconnect
  (c3cd2a7).
- Checked here: hrafnar handles SIGINT and SIGTERM only; SIGHUP is on its
  default action (src/supervisor.rs `install_signal_supervisor`,
  src/process.rs).
- Checked here: `run_out` (src/supervisor.rs) is entered only by
  `install_deadline`, takes a `&Launch`, and has no single-entry guard. A
  second non-signal stop cause would enter it twice.
- Checked here: `StopCause` is `Signal | Deadline { secs }`; its text is
  what an ended turn is recorded with, and `Termination::parse` must learn
  any new one or it reads back as `Other`.
- The deadline (`src/deadline.rs`) is an absolute CLOCK_MONOTONIC instant,
  host-local by construction.
- A run reads all of stdin (capped at 20000 bytes) before it launches.
- Exit codes (src/exit.rs): 0 ok, 1 failed, 2 usage, 3 processes may still
  run, 4/5 message not delivered, 6 not yet, 7 deadline, 128+n signalled,
  101 panic.
- Launch ids: `--launch-id` or minted; `app::admit` prints `launch: ID`
  only for a minted one; a supplied id is also the key admission uses to
  find the Claude Code hook observation naming the calling agent.
- `brokered::relay` disarms its unconfirmed guard on any successful reap of
  the relayed process; broker settlement (`server.rs`) and claim settlement
  (`launches.rs` `children_settled`) read only the local store.
- `supervised` folds local stdout delivery into the exit status before
  sealing.

### The footprint at HEAD 990754d (Explore map, this host)

- `src/main.rs`: keeper dispatch first, then `broker::capture_relay_context`
  (reads and removes the relay variables, which must happen before any
  thread exists, so a server sets them on its child, as brokered.rs does),
  `process::own_signals`, `out::init`, the runtime, `app::run`.
- `app::run`: parse; `hook` short-circuit; the deadline only for a launch
  verb with `--deadline-secs`; `nested()` (gated on `HRAFNAR_BROKER`);
  `supervised()` (data dir, `admit`, `ensure_hook`, signal supervisor,
  `install_deadline`, `dispatch`, settle, seal); the stderr drain. A `-H`
  hand-off sits after `nested()` and before `supervised()`, so a sandboxed
  session's `-H` is relayed to the outer hrafnar first, which then has ssh.
  It skips exactly what a nested call skips; the far child does them.
- `relay()` sends `args_os().skip(1)` (no argv0) and cwd through
  `to_string_lossy`, silently changing non-UTF-8 values.
- Broker wire: `Hello { args, cwd, deadline }`; lineage, parent run and
  caller are not in it but stamped by the server from the registration
  ("rather than from anything in the request"). A remote hello carries them
  explicitly. `ServerPacket` carries only the broker's own stderr text; the
  command writes to passed fds, which a remote hand-off replaces with pumped
  pipes. `brokered::run_to_exit` and `Leader` (process group, SIGINT then
  SIGTERM then SIGKILL 30s apart) can serve `__serve` almost as they are.
- `cli.rs`: no `version =` on the command; global flags `-C`,
  `--launch-id`, `--label`, `--deadline-secs`; scopes: run, `list`, `init`,
  plain `sessions` Selected; `message`, `transcript`, `sessions ID` Asserted;
  `interrupt`, `incidents`, `ps`, `man`, `hook`, `sessions --all`,
  `sessions --launch` Unscoped. The bare-help shortcut reads raw
  `args_os().len() == 1`, which a stripped `-H` reproduces on the far side.
- `input.rs`: a terminal stdin reads as none; otherwise up to 20000 bytes of
  UTF-8 on a thread a stop can abandon. The far side always sees a pipe, so
  the hello must say "no stdin" for a local terminal.
- `deadline.rs`: an absolute CLOCK_MONOTONIC value, per boot. The existing
  relay deadline cannot cross hosts.
- `exit.rs`: `from_code(255)` gives `Signalled(127)`, so ssh's own failure
  status must be handled before it.
- `launches.rs`: `callers::hold` only for a supplied `--launch-id`; caller
  scope `Run` under a parent run else `Root` from `CLAUDE_CODE_SESSION_ID`;
  `Seal { schema, exit_code, settled, ended_epoch, refusal }`,
  `certifies() = schema == 2 && settled`. `callers.rs` and `provision.rs`
  are host-local; `admit` runs `ensure_hook` when there is no parent run, so
  a forwarded `CLAUDE_CODE_SESSION_ID` would edit the far host's settings.
- Hostname uses: live-launch scan, `message --launch` refusal ("a message is
  delivered on the host the launch runs on", the natural `-H` hint),
  claude token-command continuations, rows, the audit dir name, the two
  per-host config tables.
- Stale comments found: brokered.rs ("`main` prints `{:?}`"), app/mod.rs
  (supervisor "forward to codex process groups"), wire.rs (the client sends
  a signal "for each signal it receives"; it forwards two).

### The hosts and the transport

- Port 22 on the tailnet hosts is Tailscale SSH (1.106.4). `ssh HOST cmd`
  runs under the user's shell, non-login, without a pty. On one host neither
  the login nor the non-login PATH holds `~/.cargo/bin`, where hrafnar is
  installed. Seen this session: `ssh bygg orchestrate` is "command not
  found" until PATH is set by hand.
- On a lost connection tailscaled closes the session's pipes and leaves the
  processes to exit by themselves; OpenSSH sshd without a pty does the same.
- ssh from a host to itself is refused on this tailnet (prior spar).
- Tailscale SSH sets no XDG_RUNTIME_DIR (reference/sandbox.md); its SFTP
  lacks `expand-path@openssh.com` (whistle#42).
- deploy#8: the operator's router IPS blocked port 22 per destination after
  several ssh sessions in quick succession.
- Hosts build from synced checkouts with their own toolchains, so equal
  source is not equal bytes. On bygg the installed binary is stamped
  `clean n` (untracked notes only), on two other hosts `clean y`.

### Siblings (scout section 12)

- shepr: the closest analogue. Remote side is a `shepr` bridge subcommand
  relaying stdio to a local server socket; build identity is an FNV-1a
  fingerprint of the source tree plus cargo profile, exchanged in a raw
  preamble on every connection, a mismatch refused ("Install the same shepr
  build on both sides"); ssh through a generated config including
  `~/.ssh/config`, ControlMaster per destination, host keys never accepted
  automatically; "does not retry by itself" after refused logins, since
  repeated attempts get the address banned.
- cowbell: system ssh, `BatchMode`, `ConnectTimeout`, `ServerAliveInterval
  15`, `CountMax 4`, a `sh -s` script on stdin, scrubbed env with sshd's
  default PATH; exit 255 is unreachable with partial output kept; budget
  overrun kills ssh and says the far end may still be going; the local
  child is setsid'd so ^C does not reach it.
- deploy: two ssh lifetimes, short for read-only calls and about TCP's own
  for scripts that change the server, because giving up mid-change is the
  hazard; Ctrl-C recorded and acted on only between steps.
- whistle: ssh with `ControlMaster=no`, `ControlPath=none` so a dead
  connection cannot hang later calls; Absent, Overran, Broken classes.
- tvr `same_host`: case-insensitive, trailing dot ignored, a short name
  matches an FQDN by its first label, an alias or IP never matches.
- bz and kvakk use HTTP to `tailscale serve` or a tailnet listener, with
  identity from tailscaled WhoIs (kvakk) or the tailnet policy (bz). Neither
  is an ssh tool.

## Candidate shapes

- A. `ssh HOST hrafnar ARGS` after a version probe. No signals without a
  pty, a check/use gap, a truncated stdin launched on a lost link, shell
  quoting, an ambiguous 255.
- B. A with `-tt`: signals and HUP, but merged and mangled streams and a tty
  stdin.
- C. One ssh connection to a hidden `hrafnar __serve` speaking a framed
  protocol, which runs an ordinary hrafnar as its child. The link's loss
  stops the far run.
- C2. C, with the far server outliving the link: output spooled with
  offsets behind a per-launch socket and an attach verb.
- C3. C, with a bounded orphan grace on caller loss and the session record
  as the only way back.
- D. A per-host daemon on the tailnet, authorised by tailscaled WhoIs. Not
  the operator's login environment, a permanent service that starts
  agents, a new thing to install and keep on one build.
- E. Orchestrate locally and run only the harness remotely. Rewrites every
  host-local mechanism for a worse result.

## Settled in the prior spar (accepted here unless noted)

1. Match is a fingerprint of the source the binary was built from, computed
   by build.rs over the compiled inputs (src `.rs`, `docs/*.md` since they
   are `include_str!`, Cargo.toml, Cargo.lock, build.rs), as sorted,
   length-prefixed (path, content) records, with `rerun-if-changed` on each
   directory (cargo scans a directory whole). `hrafnar --version` prints
   it. Codex round 1 adds: name it source identity, not behaviour; a test-only
   or unreferenced file refuses equal builds, and cargo config can build the
   same files differently.
2. Transport: system ssh, `BatchMode`, `-T`, `RequestTTY=no`,
   `RemoteCommand=none`, `ClearAllForwardings`, `ControlPath=none`, the
   operator's ssh config. Codex round 1 adds: validate the host operand and
   end ssh option parsing with `--`.
3. A fixed sh wrapper (`exec /bin/sh -c '...'`, whatever the login shell)
   finds hrafnar on PATH else `~/.cargo/bin` (appended to PATH so nested
   calls and claude hooks find it), and prints its own not-found marker.
   The server writes a newline-led greeting with its fingerprint; the client
   skips bounded noise before it, compares, and sends nothing on a mismatch.
   ssh 255 is a failed connection; no greeting is "did not answer as this
   build does". Codex round 1 adds: machine framing on one channel only,
   ssh diagnostics off it.
4. Every command takes `-H`, handed over whole, except `hook`. The client
   removes the parsed `-H` occurrence (not a textual match). `-H` naming this
   host (a bare label, no dot, no user@, equal to own hostname) runs
   locally, so one command line works unchanged everywhere.
5. Project: `-C` names resolve in the far registry; without `-C` the caller's
   cwd as the same absolute path there. Missing there: a run, init, the
   project-scoped sessions list and any relative `-C` are refused naming
   `-C`; `list` falls back to the far home and says so (only when the path
   is missing). `HRAFNAR_CONFIG_FILE` refuses `-H`.
6. The client reads stdin only for a run or message, with the local deadline
   and signals able to end the read and the connect (exit 7 or 128+n,
   nothing started); then one hello frame holding args, cwd, stdin,
   deadline, relay lineage, Claude Code session id, the caller resolved
   from local hook observations, and the launch id beside argv. Nothing runs
   before a whole hello. Frames back: stdout, stderr, refused, exit. Local
   EPIPE drains and discards; heartbeats and signals run apart from the
   stdout writer; a post-hello backstop as in the broker client's `Limit`.
7. Signals as the broker client: the ssh child in its own session; first
   forwarded graceful, second forced, third ends the client.
8. Caller attribution resolves on the calling host; `ensure_hook` runs only
   there; the far side never sees `CLAUDE_CODE_SESSION_ID`.
9. Recorded on the far host only; far rows carry the parent run id, which
   `ParentView` renders as not recorded.
10. Settlement: a relayed `-H` command whose client ends unconfirmed marks
    the broker's caller `exit_unconfirmed`.

agy's correctness findings against C, all accepted: the `run_out` double
entry and its `Option<&Launch>`; the `Termination::parse` branch; a far
forced exit (`settled:false`, 130) and a client panic (101) both read as
settled by the relay; SIGHUP unhandled; relay hello args omit argv0.

## The dispute, and where it stands

What the far side does when it loses its caller.

- C: EOF stops at once, silence after 10 minutes. Keeps the local
  contract that a run never outlives the hrafnar whose caller waits for it.
- C2 (agy): keep running and reattach. agy's cases against C: a TCP RST
  or a SIGHUP on the caller reads as a clean EOF and kills a long run at
  once; grok is uninterruptible; C already lets a far run outlive its caller.
- C3 (my first position): EOF and silence alike start one bounded grace G;
  a run finishing inside G is recorded and read with `-H HOST sessions
  --launch ID`.

### Codex round 1 against C3 (session 01a28db0)

- Nested settlement. A worker on A runs `hrafnar -H B`; B admits; the link
  drops; A's client exits 3 and A's relay marks `exit_unconfirmed`. B then
  finishes and seals settled. A's unconfirmed flags are sticky and
  `children_settled` reads only A's store, so A's parent can hold its
  session claims for good. The record on B has no way back into A's
  settlement. Only reconnection by the original client, inside the
  broker's wait, saves it; a separate attach verb would not.
- The bound is per hop. A loses B; B starts C just before its grace ends;
  B's stop cannot reach C over a partitioned link; C starts its own grace.
  A subtree bound needs leases bounded by the ancestors' authority to
  continue; otherwise document a per-hop bound measured from far-side
  detection.
- One loss policy, one budget, counted from the last verified heartbeat:
  10 minutes of detection plus 10 of grace is 20 for a blackhole and 10 for
  an EOF. Once loss is declared, expiry is irreversible without a reconnect
  protocol.
- Client patience and far-side lifetime are different quantities; do not
  equate them. Application heartbeats for the serving process, with a
  bounded output path so a blocked ssh write cannot starve them.
- grok: the supervisor owes a graceful recording wait only to interruptible
  harnesses, so "stop gracefully at G" kills a grok turn.
- The record is not the stream: a consumer of stdout loses the rest of the
  response when the link drops; and `supervised` folds stdout delivery into
  the exit status before sealing, so a far side writing into a discard sink
  reports success for an answer the caller got half of. Retained bytes and
  acknowledged offsets save that. The agy cache point is weak: an active
  turn does not go cold because ssh went silent.
- Settlement must be an observed protocol outcome. A relayed ssh client can
  be killed (SIGHUP, SIGKILL, broker escalation) or panic before it can
  return 3, and the relay disarms on any reap. A seal looked up by launch
  id alone can be an old one after a duplicate-id refusal: bind it to this
  admission. A refusal before admission is its own positive outcome.
- A whole hello gates admission, not cancellation: Ctrl-C can cross the last
  hello bytes; a buffered hello with "two seconds remaining" read thirty
  seconds late gets a fresh two seconds. Define cross-host deadline
  semantics; a client that may have sent a whole hello reports unknown until
  it gets a terminal reply.
- Attribution: carry an authoritative absence (`None` must not mean "look
  it up there"), and whether the launch id was supplied or minted. Route a
  nested `-H` only after the local broker has stamped lineage and chosen
  its store.
- `list` must keep the project layer when the far path exists (my report
  already limits the home fallback to a missing path). The capability probe
  the ticket wants is `-H HOST list --json`.
- Scope line: remote execution with follow-up (what #94 asks) versus a
  distributed launch tree (what nested settlement and subtree bounds need).

## Codex round 2 against C4 (session 01a28db3)

- C4 makes the forwarding client's survival the only path by which A
  learns B settled. Claim correctness then depends on a process happening
  to live. Two coherent contracts exist: an independent remote submission
  (B owns the run; A's settlement says nothing about B; a lost link is an
  explicit unknown), or a durable distributed obligation (A persists the
  child before any hello can commit and reconciles it later against B's
  durable result; a permanently lost B stays uncertain until an operator
  abandons it). C4's middle ground is neither.
- Reconnection, if built: a request identity known before commit; a
  generation per attachment so a half-open old channel loses authority on
  takeover; acknowledgements only after a successful local write; absolute
  per-stream positions; control requests with admission-scoped sequence
  numbers, deduplicated before acting; an explicit spool-quota policy (end
  the command and report incomplete output); terminal outcome retained
  separately from the running lease; a late client may still read the final
  outcome after expiry.
- P <= L compares durations with different origins. One authoritative far
  monotonic cutoff; renewal, takeover, expiry and stop admission serialized
  under it. Suggested starting values: heartbeat 5s, far lease 120s, client
  retry 45s from local detection. The outer broker's 30s escalation can cut
  a client's reconnect window short.
- Settlement evidence: a typed result channel, not an exit-code allowlist
  (exit 130 can be settled or not); non-launch verbs need a typed
  completion too.
- Far storage: spool and outcome under the far data directory, resolved
  absolute before any chdir; the socket at a short private path that fits
  `sun_path`, or abstract with peer-UID checks.
- Inherited points: define match as source identity, including the
  compiled bounds; freeze the accepted deadline to far monotonic time once,
  reject an already expired hello before `admit` or `ensure_hook`; the seal
  is written before final stderr, so final offsets come after the pipes
  close; SIGHUP must be decided; the self-host shortcut by hostname can
  contradict an ssh config alias, so let ssh interpret the operand; the
  admission's minted-or-supplied distinction must be carried, not inferred
  from argv; the capability probe is a deliverable.
- Scope: host-addressed execution with follow-up is what #94 asks; replay,
  forwarded attribution and distributed child settlement are additional
  promises.

## Previous position C4 (answered by round 2)

C4: C with transparent reconnection by the original client, and a lease.

1. The far side runs the command under `hrafnar __serve`, which detaches
   from the ssh session at once (its own session, stdio on pipes it owns),
   so a dying ssh channel does not take it down. It holds the child's
   stdout and stderr in a bounded on-disk spool per admission, under the
   far data directory, with byte offsets.
2. The connection carries application heartbeats both ways on their own
   task. Output frames carry offsets; the client acknowledges them; the
   spool keeps everything after the last acknowledgement.
3. On a lost link the client reconnects by itself with bounded backoff (a
   fixed number of attempts, mindful of the IPS in deploy#8), to
   `hrafnar __attach ADMISSION TOKEN OFFSETS` over a fresh ssh, which
   connects to the server's per-admission unix socket. The token is a
   random secret from the first greeting, so only the original client can
   reattach. Signals that arrived while disconnected are sent after
   reattaching. There is no user-facing attach verb.
4. The far side keeps the run under a lease: L minutes from the last
   verified client heartbeat, the same budget for EOF and silence. At expiry
   the run is stopped through the single stop orchestrator with
   `StopCause::CallerLost`, and the lease is irreversible: a late
   reconnection after expiry is refused. An uninterruptible harness (grok) is
   killed at expiry; documented.
5. The client's patience is its own bound P (P <= L, so the far run is still
   reachable while the client still tries). After P it gives up and exits 3
   naming `hrafnar -H HOST sessions --launch ID`.
6. Settlement is positive: the exit frame carries the far seal of this
   admission (bound to an admission nonce, not the launch id alone). The
   client emits a settled status only after receiving it; every other
   ending is 3. For a relayed `-H` command, `brokered::relay` treats any
   status but the confirmed ones (and any death by signal or 101) as
   unconfirmed. A complete refusal before admission is a positive "nothing
   started".
7. ssh's 255 and the not-found marker are classified before
   `exit::from_code`; args and cwd travel as bytes or are refused when not
   UTF-8, never lossily; a local terminal stdin travels as "no stdin".
8. Deadline across hosts: the hello carries the absolute wall-clock deadline;
   the far side converts it to its monotonic clock on receipt. Slack is the
   hosts' clock offset (NTP), not transit delay.
9. Attribution: the hello carries the caller as `known(...)` or `absent`, and
   the launch id with its origin (supplied or minted); the far side never
   resolves either from its own hook store.
10. Bounds are per hop and documented as such; a far run's own nested `-H`
    calls get their own lease. No subtree lease.
11. Points 1-10 of the prior spar otherwise stand, with the codex round 1
    additions noted inline above.

## Current position C5 (for round 3)

`-H` is an independent remote submission. B owns the run; A observes it.

1. B owns execution, claims, deadline, records and follow-up. A records
   nothing about it beyond what its own launch already records. A's
   settlement makes no claim about B, documented: a `-H` call made inside
   a session is like the operator typing `ssh B hrafnar ...` there. A
   relayed `-H` command is settled for A's broker when its client process
   is reaped, as any relayed command is. An operation on the same external
   resource can race B; the cure is to check B (`-H B sessions --launch ID`).
2. The client owns the observation. It mints or takes the launch id before
   it sends the hello, so it can always name the launch. It reports the far
   outcome when it receives the typed terminal result (status, settled,
   seal bound to this admission); when it loses the link after the hello
   could have committed, it exits 3, saying the outcome is unknown and
   naming `hrafnar -H B sessions --launch ID`.
3. No reconnection in #94. The record already carries the answer, and a
   replay that cannot hold for a replacement process is a promise only half
   kept; a follow-up ticket can add replay for a surviving client with the
   round 2 requirements.
4. B's caller-loss policy, one budget: the serving process heartbeats with
   the client on its own task (every 5s); EOF or no verified heartbeat for
   L = 120s from the last one starts the single stop orchestrator with
   `StopCause::CallerLost` (the deadline's path: turns ended and recorded,
   keepers terminated, `DEADLINE_SETTLE`), which gains a single-entry guard
   and an `Option<&Launch>`. A grok turn is killed; documented. Output
   written after the loss is drained and discarded; the record keeps the
   answer.
5. Deadline: the hello carries the remaining time measured at send; B
   freezes it to its monotonic clock on receipt (once), and refuses before
   `admit` a hello whose remaining time is gone. Slack is transit time,
   documented.
6. Signals: forwarded frames with sequence numbers, applied in order, as
   the broker client's rules. The client handles SIGHUP like SIGTERM (a
   closed terminal stops the far run gracefully, as Ctrl-C would).
7. Self-host: decided by `ssh -G HOST` (the resolved hostname, first
   label, lowercased, compared with this host's normalised name; user equal
   to the local user), not by string equality of the operand.
8. Match: source identity, the build.rs fingerprint over the compiled
   inputs; named as such in `--version` and the refusal. Equal fingerprints
   mean equal compiled bounds, since the bounds are source.
9. Attribution: the hello carries the caller as known or absent and the
   launch id with its origin; B's admission takes both as given.
10. The capability probe is `hrafnar -H B list --json`, which already holds
    the harness checks with versions and verdicts (docs/versions.md).
11. The rest of the prior spar's points stand, with rounds 1 and 2's fixes.

## Codex round 3 and the converged shape (C6)

Round 3 accepted independent submission without reconnection, withdrew its
objection to `list --json` as the probe, and corrected C5 into this:

1. `-H` always goes through ssh. No self-host shortcut: `ssh -G` prints
   configuration, not destination identity, and a local path would turn an
   independent submission into a local child with lineage and claims. A
   refused self-ssh is reported as the ssh failure it is.
2. SIGHUP is handled at the outermost hrafnar process, like SIGTERM, on
   every command (the signal supervisor and the broker client both), so a
   closed terminal is one cancellation event, forwarded once. After a hello
   may have committed, an undelivered cancellation is an unknown outcome.
3. Caller loss on B: EOF stops at once (prompt cancellation); silence stops
   at most 120s after the last verified heartbeat. That bound is the latest
   moment B initiates the stop, not when teardown is confirmed. The client
   has its own receive timeout, so a dead B behind a half-open link ends
   in exit 3 too.
4. Heartbeats belong to the serving control loop, not a side task; writes
   to the ssh channel are bounded so output backpressure cannot hold up
   control frames. One stop arbiter serializes caller loss, deadline,
   signal escalation and completion; guarding `run_out` alone is not enough.
5. The broker relay carries argv and cwd losslessly or refuses them at the
   first boundary. The forwarded deadline is the effective local one,
   including an inherited relay bound; its slack is the time between
   measurement and acceptance, documented as unbounded in principle.
6. Non-launch commands get typed terminal results; an early end reports
   partial output. For launch verbs the far command's outcome and local
   delivery of its output are separate, and the seal alone never means the
   output was complete.
7. No parent lineage or ancestry crosses hosts. B's claims and ancestry
   are its own. Attribution travels as metadata only: the caller (known or
   absent) and the launch id with its origin, visible before the hello can
   commit; the terminal result names the admission it belongs to.
8. The greeting carries the source fingerprint and the compiled harness
   bounds, and the client compares both.
9. (Round 4.) A launch id cannot identify a submission: a duplicate-id
   refusal lost with the link would make `sessions --launch ID` show an
   older settled run as this one. The hello carries a submission nonce the
   client makes before sending; B records it on the admission; the exit 3
   message names both and says a record is evidence about this attempt only
   when the nonce matches. No matching record leaves the attempt unknown.
10. (Round 4.) A bounded channel write either completes its frame within
    the connection budget or abandons the connection and reports incomplete
    output; it never skips the rest of a frame.

Converged with codex (session 01a28db3) after round 4.

## Implementation status

Steps 1, 2 and 4 landed as their own commits; step 3 (the stop arbiter and
`StopCause::CallerLost`) landed with step 5, which is the first to produce
the cause. A codex review of step 5 (session 01a28dcb) found 13 defects;
all but one were fixed before the commit:

- Left open: the signal supervisor and `run_out` still run separate
  teardowns when a signal arrives while a deadline or a lost caller is
  running the command out. The deadline already had that interplay; it is
  not new with `-H`.
- Mitigated, not closed: two signals sent close together can reach the far
  command as one. `__serve` spaces forwarded signals 250ms apart and holds
  them until the command says its handlers are in place.

Not yet done: a run across two real tailnet hosts. It needs the same build
installed on both.

## Implementation order

1. SIGHUP handled as SIGTERM by the signal supervisor and the broker
   client.
2. The broker relay carries argv and cwd losslessly.
3. One stop arbiter for every stop cause; `StopCause::CallerLost` and its
   `Termination::parse` branch.
4. build.rs source fingerprint; `hrafnar --version`.
5. The remote transport: `-H`, the ssh client, `__serve`, the frames,
   admission metadata (caller, launch id origin, submission nonce), typed
   terminal results, docs and tests (a stand-in ssh for the suite).

## Open questions left from round 2's brief (kept for the record)

Whether C4's reconnection is sound (token,
spool bound, duplicate clients, a client that reattaches while the old ssh
is half-open); values of L and P; whether the per-admission socket lives in
the far data directory or the runtime directory (Tailscale SSH sets no
XDG_RUNTIME_DIR); the SIGHUP decision for the client; and whether anything
in the scope line says nested settlement is out of #94.
