# Nested runs through a broker (hrafnar#18)

Design agreed in a spar with codex (session 01a22b9a-0b46-79e3-93d3-e55840fafb11,
review profile). Transient: this note dies when the work lands; the rules move
onto the code that enforces them.

## Problem

A session launched by hrafnar inside a codex sandbox cannot launch a nested
hrafnar run. Measured, not assumed (probes in `notes/probe_*`):

- The first failure is hrafnar's own audit entry and invocation markers under
  `$XDG_DATA_HOME/hrafnar`.
- Granting that only moves the failure. The inner codex needs `~/.codex`
  writable as a whole: `installation_id` is opened `O_RDWR|O_CREAT` on every
  start and a writable root must be a directory. That grant exposes
  `config.toml`, `hooks.json`, `auth.json` and `rules/`, which turns the
  sandbox off for the operator's interactive codex. Not acceptable.
- A nested claude run answers but never writes its transcript, so it cannot be
  resumed. Same class of problem.

So the nested run must not execute inside the caller's sandbox at all.

## Shape

The outer hrafnar process is unsandboxed and alive for the whole run. It
serves a broker; a nested `hrafnar` inside the session is a client that asks
the broker to run the launch, message or interrupt on its behalf.

Rejected: granting harness homes (the escape above); a separate `CODEX_HOME`
per nested run (auth refresh diverges); a file-drop spool (needs a grant, no
read-only callers, no liveness); a host-wide daemon (outlives runs); a FIFO
channel (works, but only as a transferable bearer capability whose secret
leaks through shell snapshots, rollouts and incident files).

## Transport and authentication

- hrafnar runs codex with network enabled at both levels (`src/harness/codex.rs`
  says why), so no seccomp filter blocks AF_UNIX `connect`. Measured: a client
  in hrafnar's exact read-only sandbox reaches a socket outside every writable
  root, and `SO_PEERCRED` names its host pid.
- One `SOCK_SEQPACKET` listener per outer hrafnar process, in a host-private
  `0700` directory under hrafnar's data directory. Its path is exported to the
  harness and is not a secret.
- Authentication is by process ancestry, per packet: `SO_PASSPIDFD`, and each
  authority-bearing packet's `SCM_PIDFD` names its sender. A connected fd
  passed to another process therefore carries no authority of its own. Missing
  or truncated credentials refuse the packet; unexpected fds are closed.
- The sender is walked up its parent chain to a registered keeper. Each hop
  reads the child's PPid while holding the child's pidfd, opens a pidfd for the
  parent, rereads the PPid and checks both are still live. The keeper is
  matched by the pidfd registered at spawn, never by number.
- Keepers are siblings under the hrafnar process (an invariant). The first
  keeper found is the boundary; a run that has closed admission authorizes
  nothing even while its keeper tears down leftovers.
- Stated residual: an authorized process can deliberately relay for another.
  That is equivalent to it acting itself.

## Placement

- The `$XDG_DATA_HOME/hrafnar` writable grant is removed.
- Root derivation and the root filter refuse any grant at, under or above the
  broker directory, against the complete write view (implicit workspace,
  `/tmp`, `$TMPDIR`), for every harness.
- Pre-authorization work is bounded: pending accepts, credential walks, packet
  sizes, idle connections.

## Policy

Each run carries a delegation record, written host-side at launch from the
arguments actually passed. A broker is offered only where that policy is fully
representable:

- Outer codex: hrafnar-generated sandbox args only, and raw profile `config`
  keys from a non-permission allowlist. Outer claude (unsandboxed): any
  representable codex child. Outer grok: no broker in this version.
- Children are codex only (grok is uninterruptible as a target). The child's
  level is not above the outer's, network equal, writable roots a subset by
  entry of the outer's resolved list, never a root nested inside another
  writable root or inside the workspace, implicit roots included, all existing
  and resolved. Refused outright if the project lies inside any outer write root.
- Raw `config` keys and profile env from an allowlist. The child env is built
  the way the outer harness env was.
- The codex install root and interpreter lie outside the caller's write view.
- The child codex loads no project layer: project trust lives in the user
  config, which `--ignore-user-config` drops.

## Execution and ownership

- A typed operation layer under the CLI (explicit inputs, output sink,
  preauthorized policy, cancellation scope). Never CLI dispatch in-process.
  No broker path writes `.hrafnar.toml`.
- Brokered keepers register in the outer `Lifecycle`; leftovers count toward
  the outer exit status.
- A brokered session's durable owner is the session that immediately launched
  it. A separate root invocation identity scopes capacity and shutdown. B may
  steer what B launched, never its sibling C.
- A request from a caller whose session id is not yet bound waits, bounded, or
  gets a retryable refusal; it never falls back to the root.
- Resume passes explicit project cwd and a full root replacement.

## Steering and shutdown

- A steering operation commits after target validation and successor
  reservation, before its first visible mutation (the interrupt marker). The
  outcome is recorded; staleness keys on the operation id and the observed
  predecessor.
- The target's capacity transfers to its successor. Recursion beyond the limit
  is rejected at once, never queued.
- Admission closure and keeper `go` are one serialized step.
- Shutdown order: close admission, cancel each request's subtree (graceful
  interrupt, then keeper teardown), record, join, then the outer verdict.

## Related, fixed alongside

- codex's `-o` last-message file is created in `temp_dir`, writable by any
  concurrent workspace-write sandbox, before codex opens it. It moves to a
  host-private directory.

## Second spar: the message path and host-side trust

Agreed in codex session 01a22bcf-84f2-7c41-b63b-e9a7494691ea.

- `hrafnar message` starts a broker through the same helper as a fresh run.
  The message-time config is a valid snapshot: the child is bounded by the
  delegation from the resumed plan, never by config.
- Host-side execution is trusted separately from sandbox permissions:
  - A brokered child execs codex's native binary directly: a static ELF
    (no `PT_INTERP`), from one of two fixed npm candidates under the
    wrapper's package root, or given directly. No node, no module
    resolution. The wrapper's two env vars are set as it would.
  - That unit is checked against `host_view`: the union of every
    ancestor's write view, so a grandchild cannot trust what its
    grandparent can write.
  - The child's host env keeps only `PATH` entries passing the secure-path
    test (the directory and every ancestor root-owned and not writable by
    this uid). `git` and `bwrap` must resolve through them with every
    traversed symlink and directory passing it. `LD_*` and `NODE_*` are
    removed. Tools inherit that `PATH`: no user-installed binaries in a
    nested run.
  - hrafnar's own `git_watch` for a brokered invocation runs that pinned
    `git` with the same env.
  - The child's `TMPDIR` is its caller's exact `TMPDIR`.
- One gate: `Lifecycle` scopes know their ancestors, and closure of any
  ancestor refuses spawn and `go` under the registry lock. The broker owns
  scope B; a caller scope sits under B (top-level run) or under the run's own
  request scope (brokered run); requests sit under their caller's scope.
  Revocation and shutdown are each one locked transition.
- A request's drain permit is taken in the same locked check, released when
  the executor returns, after recording and handoff, before any reply I/O.
- Bounded escalation (interrupt, then terminate the scope subtree) starts on
  any closure: caller revocation, client disconnect, shutdown.
- The drain owner is `harness::invoke`: it awaits its callers' descendants,
  bounded, before returning. Unsettled descendants become
  `leftovers.unknown` and set a fence of unconfirmed settlement on the
  handoff and the session row, which `hrafnar message` honours. It clears on
  a positive settlement result; if its owner dies first, it stays as an
  explicit recovery state.
- The lock wait is a cancellable non-blocking loop; transport shutdown
  aborts handshakes and reply I/O at once.

## Acceptance

- A read-only codex outer launches and steers a read-only codex child that
  persists and resumes.
- A transferred connected fd whose connector stays alive cannot submit.
- A parent exiting mid-walk is refused.
- A peer whose keeper outlives its run is refused.
- A second sandbox cannot submit.
- A hostile `.hrafnar.toml` edit cannot widen a child.
- B steers D, never its sibling C, including after B resumes.
- Shutdown racing keeper `go` never starts a harness after admission closes.
