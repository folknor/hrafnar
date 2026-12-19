# Configuration files

This page covers the two config files `hrafnar` reads, how `hrafnar` finds
them, what each section holds and how the files combine. The per-section
reference is under "Sections", and the errors a config can produce are in
the last table. Profile fields have their own topic, `hrafnar man profiles`.

Settings resolve from the command line first, then the project's
`.hrafnar.toml`, then your global config. The global config is
`$XDG_CONFIG_HOME/hrafnar/config.toml`, or
`~/.config/hrafnar/config.toml` when that variable is unset or relative.
Both files share one format, and nothing is built in: a setting no layer
gives has no value. A project file named `.review.toml` is read the same
way as `.hrafnar.toml`. A directory holding both is an error, and
`hrafnar init` only ever writes `.hrafnar.toml`.

## Seeing the effective config

`hrafnar list` shows what a run in the current directory can use. It merges
both files with the same rules a run uses, so it is the authoritative answer;
reading `.hrafnar.toml` alone misses profiles and archetypes defined in the
global file.

The command has four views:

- **`hrafnar list`**: the archetypes, the installed harnesses with their
  versions, and the profiles with at least one harness installed here. Each
  profile lists its installed harnesses and marks with `*` the one a plain
  `-p NAME` picks (no mark when the choice is ambiguous). The default profile
  is marked, and profiles with no installed harness are named.
- **`hrafnar list --all`**: every effective value with the file and table it
  came from, the files consulted, harness availability, and every harness
  entry's settings. Environment variables appear by name only.
- **`hrafnar list --projects`**: the `-C` registry for this host (see
  `hrafnar man projects`).
- **`hrafnar list --json`**: what this host can run, as one JSON object (see
  `hrafnar man versions`).

`hrafnar ls` is the same command. Outside a project, `hrafnar list` shows the
global layer alone.

## Finding the project file

`hrafnar` walks up from the current directory to the first `.hrafnar.toml`,
stopping at the directory that holds `.git`. A run needs that file, because
its `[_audit]` block identifies the project. A file holding only `[_audit]` is
a complete config. `-C` picks another project instead (see
`hrafnar man projects`).

`hrafnar init` creates a starter `.hrafnar.toml` with a fresh audit id in the
current directory, or in the directory `-C` selects. It refuses when a
`.hrafnar.toml` already exists there or in a directory above it up to the git
root, because a new file would shadow the existing one.

Discovery never guesses past a problem. A config that exists but doesn't
parse is an error, not an absent file. A directory entry `hrafnar` can't
inspect is an error too, not a reason to fall back to another project or the
global layer. A dangling `.hrafnar.toml` symlink is selected and fails to
read, and a dangling `.git` entry still stops the walk.

`HRAFNAR_CONFIG_FILE` replaces all of this with one named file; see
`hrafnar man projects`.

## Sections

This example uses every section. Each file accepts only these six tables:

```toml
[archetypes]
security = "You are a security expert. Read the codebase."

[_defaults]
profile = "deep"
prefer = ["codex", "claude"]
stall_timeout_secs = 900
claude_token_command = "bw get notes claude-oauth-token"

[profiles.deep]
comment = "Deep review."
codex = { model = "gpt-5.6-terra", effort = "high" }
claude = { model = "opus" }

[_audit]
id = "0123456789abcdef0123456789abcdef"
private = false

[_sandbox]                    # project file
writable_roots = ["/srv/fixtures"]

[_hosts.myhostname]           # global file
writable_roots = ["/mnt/data/.pnpm-store"]
claude_token_command = "bw get notes claude-oauth-token-myhostname"

[_hosts.myhostname.projects]
bz = "~/Programs/bz"
```

The sections hold:

- **`[archetypes]`**: a name mapped to a priming prompt, prepended to stdin
  by `-a NAME`. The prompt decides the session's role and whether it may
  modify files; `hrafnar` adds nothing of its own.
- **`[profiles.NAME]`**: an optional `comment` and `nested`, and one entry
  per harness, each with that harness's launch settings (see
  `hrafnar man profiles`).
- **`[_defaults]`**: the keys listed under "Defaults".
- **`[_audit]`**: project file only. `id` names the project's audit trail,
  and `private = true` files the project's sessions in a separate private
  log.
- **`[_sandbox]`**: project file only. `writable_roots`, extra paths for
  every write session, under "Standing writable roots".
- **`[_hosts.HOST]`**: global file only. What the global file says about
  one machine, under "Per-host settings".

### Per-host settings

One global file can serve several machines, and a path, or the Claude
account to use, can differ on each. So the global file keeps what is true
of one machine in that machine's `[_hosts.HOST]` table, which takes:

- **`projects`**, as `[_hosts.HOST.projects]`: the `-C` registry (see
  `hrafnar man projects`).
- **`writable_roots`**: standing writable roots for every project on that
  host.
- **`claude_token_command`**: this host's, in place of the one in
  `[_defaults]`. `""` turns the `[_defaults]` one off for this host.

A host is named by its hostname, lowercased, up to the first dot:
`[_hosts.bygg]` is the table for a host whose kernel name is `Bygg` or
`bygg.example.ts.net`, and so is `[_hosts."bygg.lan"]`. Two tables that name
one host are an error. Machines that share a global config, or a data
directory, must differ in that first label; a replacement machine that takes
a retired one's name is treated as the same host.

### Standing writable roots

`writable_roots` in `[_sandbox]` adds paths to every codex, grok or agy
`workspace-write` session started from that project, whatever its profile.
In a host's `[_hosts.HOST]` table it applies to every project on that host.

Each entry is expanded and filtered like a profile's `writable_roots`, and
is added to the derived roots and the profile's (see
`hrafnar man writable-roots`). A run that takes no roots skips them
silently: a read-only one, claude, maki, and agy on its own settings.

They're read when a session starts, so an edit here applies to the next
session. A resumed session gets the roots it was recorded with, passed
through the filters again, not this setting.

### Defaults

The `[_defaults]` table takes four keys:

- **`profile`**: the profile a run uses without `-p`.
- **`prefer`**: harnesses in order of preference. A run without `--harness`
  takes the first one listed that the profile defines and this host has
  installed (see `hrafnar man profiles`).
- **`stall_timeout_secs`**: seconds without progress after which a codex run
  counts as stalled, codex retrying a request included (see
  `hrafnar man stall`). `0` disables the check, and then nothing bounds a
  codex run stuck retrying; omitting it keeps the built-in default. Only
  codex runs use it.
- **`claude_token_command`**: global file only. A shell command that prints
  a Claude OAuth token, for every host whose `[_hosts.HOST]` sets none (see
  `hrafnar man claude-token`).

### Audit id

`hrafnar init` writes a 32-character hex `id`. When `id` is missing or empty,
`hrafnar` generates one and saves it to the project file before the first
launch; the run fails if the file can't be written. Any other nonempty `id`
is kept as written and treated as an opaque string.

## How the project and global files combine

Each section combines by its own rule:

- **Archetypes** are a union. For a name both files define, the project's
  prompt wins.
- **`profile`, `prefer` and `stall_timeout_secs`** each come whole from the
  first layer that sets them. A project's `prefer` replaces the global list;
  it doesn't extend it.
- **Profiles** are add only: a project may define new ones but not redefine
  a global one (see `hrafnar man profiles`).
- **`[_audit]`** belongs to the project file alone.
- **`[_hosts]` and `claude_token_command`** belong to the global file
  alone. A command named in a project file would run code from any checkout.
- **Standing writable roots** are a union: this host's `[_hosts.HOST]`,
  then the project's `[_sandbox]`. A project can't remove a host's root.
- **`claude_token_command`** is this host's `[_hosts.HOST]` one when that
  table sets it, else the one in `[_defaults]`. `hrafnar list --all` names
  the table it came from.

## Claude credentials

`claude_token_command` gives claude a token when its own login fails, and a
`CLAUDE_CODE_OAUTH_TOKEN` where you start `hrafnar` goes to claude alone. See
`hrafnar man claude-token`.

## Names an archetype can't use

Subcommand names and aliases are reserved as archetype names.

| Reserved word | Why |
|---|---|
| `message` | a subcommand |
| `interrupt` | a subcommand |
| `finish` | a subcommand |
| `list` | a subcommand |
| `ls` | a subcommand (alias of `list`) |
| `ps` | a subcommand |
| `sessions` | a subcommand |
| `transcript` | a subcommand |
| `incidents` | a subcommand |
| `init` | a subcommand |
| `man` | a subcommand |
| `hook` | a subcommand |
| `help` | the generated help subcommand |

`-a bare` selects no archetype, whether or not `[archetypes]` defines `bare`.
If you define it, use `bare = ""` because the selector never sends a prompt.

## Config errors and the fix

These errors stop every command that loads the config:

| You see | Why | Fix |
|---|---|---|
| `unknown section 'NAME'` | Only the sections above exist | Use the section that matches the setting |
| `profile 'NAME' is defined in both` | Profiles are add only across files | Rename the project's profile |
| `[_audit] in` the global file | The audit block identifies one project | Move it to that project's `.hrafnar.toml` |
| `[_hosts]`, `[_projects]` or `claude_token_command` in a project | They are global only | Move them to the global config |
| `[_sandbox.HOST]` in a project | Per-host settings are global only | Use `[_sandbox]` there, or move it to the global config |
| `[_projects.HOST]` or `[_sandbox]` in the global file | Per-host settings live under `[_hosts.HOST]` | Rename `[_projects.HOST]` to `[_hosts.HOST.projects]`; move `writable_roots` into `[_hosts.HOST]` |
| `... both name the host` | Two `[_hosts]` tables are one host | Merge them into one table |
| `claude_token_command is blank` | Whitespace is not a command | Give a command, or `""` in a host table to turn it off |
| `'NAME' is a reserved name` | The name is a subcommand or alias | Rename the archetype |
| `archetype 'bare' ... has a prompt` | `bare` never sends a prompt | Use `bare = ""` or rename it |
| `.hrafnar.toml already exists` from `hrafnar init` | A config is already in force there | Edit the existing file |
