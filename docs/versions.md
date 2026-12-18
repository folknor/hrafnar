# Supported harness versions

This page covers which versions of each harness `hrafnar` runs, when it
checks, what a refusal looks like and what to do about it, and
`hrafnar list --json`, which reports the versions this host has.

## The supported range

`hrafnar` refuses a harness older than the first version below, or at or
past the second:

| Harness | First supported | Refused from |
|---|---|---|
| `claude` | `2.1.352` | `2.2.0` |
| `codex` | `0.178.0` | `1.0.0` |
| `grok` | `1.0.40` | `2.0.0` |
| `maki` | `0.7.4` | none |
| `agy` | `1.6.0` | `2.0.0` |

Only the three numbers count. A prerelease is judged as the version it
leads to, so `2.2.0-beta.1` is refused as `2.2.0` is. The range belongs to
the `hrafnar` you have: another release can support another one.

The check is about compatibility: versions outside the range are known to
misreport results, or have not been checked with `hrafnar`. It protects
against nothing else. There is no setting that turns it off.

## When it is checked

A run asks its harness `--version` once, before it starts the harness for
the first time. This spends nothing. It runs the command a run would, from
the project, with the profile's `env`. Everything the same `hrafnar` then
runs goes by that answer: an automatic recovery, a claude token retry, an
agy turn continued past a denial, and every message the run takes. So a
harness that updates itself while a run is going never has the run, or a
message it accepted, refused on its version. What the new version does is
another matter: a harness replaced mid-run can still fail.

Agy updates itself from any run, so `hrafnar` turns that off for the agy it
starts, with `AGY_CLI_DISABLE_AUTO_UPDATE=true`. Run `agy update` yourself.
An agy you start yourself still updates, and can replace the binary while a
run is going. To let `hrafnar`'s runs update it too, set the variable to
`false` in the profile entry's `env`.

`hrafnar message` checks before it interrupts anything, for the turn it may
have to start itself, so a refusal interrupts and sends nothing. With
`--no-continue` or `--launch` it starts no turn and checks nothing.

## When a harness is refused

The command exits 1 and starts no harness. It names the harness, the version
found, the range and what to do. `hrafnar` never moves the run to another of
the profile's harnesses; pass `--harness` to pick one yourself.

- **Too old**: update the harness.
- **Too new**: pin or downgrade it, or wait for a `hrafnar` that supports it.
- **The version could not be established**: the command did not start, did
  not finish within 30 seconds, exited with an error, printed something other
  than its version, or left something running. Run `HARNESS --version`
  yourself, in the same project, to see what is wrong. A wrapper around a
  harness must print what the harness prints, and nothing else on stdout.
  What the command printed is shown on stderr, as `HARNESS --version
  printed:`, with the secrets `hrafnar` can recognise removed. It is recorded
  nowhere.

`--dry-run` starts no harness, so it warns instead.

## The check as data

The same record stands wherever a check is reported:

- `harness_version` on a session row (`hrafnar man session-log`) and on each
  invocation in the JSON views (`hrafnar man tree`, `hrafnar man launches`)
- `harness_version` in a launch's `refusal`, whose `reason` says which kind
  of refusal it was (`hrafnar man launches`)
- `version` of each harness in `hrafnar list --json`

Its fields are:

- **`harness`**: the harness
- **`version`**: the version it printed, prerelease included; null when it
  could not be established
- **`checked_epoch`**: when it was checked, in seconds
- **`minimum`**, **`refused_from`**: the range it was held to;
  `refused_from` is null when there is no upper end
- **`verdict`**: `supported`, `below_minimum`, `not_yet_supported` or
  `unavailable`
- **`cause`**: for `unavailable`, one of `could_not_start`, `timeout`,
  `nonzero_exit`, `malformed_output`, `output_too_long` and
  `teardown_unknown`
- **`exit_code`**: for `nonzero_exit`, the exit status; absent when it ended
  on a signal

`verdict` and `cause` read `unknown` when a newer `hrafnar` wrote a value this
one does not know.

Claude also states its own version when it starts. That is recorded apart, as
`reported_version`. The two can differ, when claude is replaced in between or
a wrapper answers `--version` for another claude than it starts, for example.
Neither says which happened.

## What this host has

`hrafnar list` shows each installed harness with its version, and marks one a
run would be refused on `NOT SUPPORTED`, or `VERSION UNKNOWN` with why.
`hrafnar list --all` shows the same beside everything else.

`hrafnar list --json` prints one object:

- **`hostname`**, **`project`**: where it was asked; `project` is null outside
  one
- **`harnesses`**: every harness `hrafnar` can run, each with `harness`,
  `installed` and `version`, the record above, null when it is not installed
- **`archetypes`**: each with its `name` and a `preview` of its prompt
- **`default_profile`**, **`prefer`**: the two `[_defaults]` settings
- **`profiles`**: each with its `name`, `comment`, `nested_required`, `pick`
  (the harness a plain `-p NAME` runs on, null when none can be picked) and
  `entries`, each with `harness`, `installed`, `model`, `effort` and
  `sandbox`
- **`projects`**: the `-C` registry, name to path; null when
  `HRAFNAR_CONFIG_FILE` pins the config

It holds no env names, raw `config` entries or token command;
`hrafnar list --all` shows those as text. It takes neither `--all` nor
`--projects`, since it holds the registry already. `-C` selects the project,
as for the text.

The versions are a snapshot: the commands on this host's `PATH`, asked when
you ran `hrafnar list`, from the project and in your environment. A run
looks and checks again, with its profile's `env`. A `PATH` there can find
another harness binary, or one this list calls not installed, so the run can
also pick another harness than the one marked here.
