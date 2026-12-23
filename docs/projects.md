# Acting on another project

This page covers `-C`, which makes a command act on a project other than the
one the current directory is in. You use it when you work in one checkout and
want a review of another. The selector grammar is under "Names and paths",
the registry format under "Registering a project", and which commands accept
`-C` under "Which commands take -C".

## What -C changes

`-C PROJECT` picks the project a command uses: its `.hrafnar.toml`, its audit
id and its project root. The harness runs in that project root. The current
directory of `hrafnar` itself never changes. The flag goes before or after the
subcommand, so both of these work:

```sh
echo "check this" | hrafnar -C bz -a bugs
hrafnar list -C bz
```

## Names and paths

A selector is either a path or a registered name, decided by its spelling
alone:

- **Path**: it is `.`, `..` or `~`, or starts with `/`, `./`, `../` or `~/`.
  It resolves against the current directory, must be a directory, and is
  searched upward for `.hrafnar.toml` the way the current directory is.
- **Registered name**: anything else. It is looked up in this host's
  registry, described under "Registering a project".

Any other selector starting with `~`, such as `~alice/src`, is refused as an
invalid path: `~user` expansion isn't supported.

There is no fallback between the two kinds. `-C bz` never means a directory
named `bz`; write `-C ./bz` for that. A name that doesn't resolve is an error
listing what this host has registered. This way, registering a project or
losing a checkout can't silently change what an existing command acts on.

## Registering a project

You register projects in the global config, in the `projects` table of this
machine's `[_hosts.HOST]` (see `hrafnar man config` for how a host is named).
A project's `.hrafnar.toml` can't hold the registry, since a checkout's path
is a fact about one machine. This example registers two projects on a host
named `myhostname`:

```toml
[_hosts.myhostname.projects]
bz = "~/Programs/bz"
"folknor/piners" = "$HOME/src/piners"
```

Run `hrafnar list --projects` to see the projects registered for this host.
Another host's project names are not checked here, so their mistakes don't
stop this host from loading. A clash between host tables does: two tables
that name one host are an error on every host.

### How a name matches

`hrafnar` first compares the name with each key, ignoring ASCII case. If no
key matches, it compares the name with the part after each key's last `/`, so
`-C piners` finds `folknor/piners`. A short name that matches several keys is
an error; use the full key.

### Rules for keys and paths

A registry key must be usable as a name. These keys are refused when the
config loads:

- an empty key
- a key spelled like a path, which `-C` would never look up
- a key with a trailing `/` or any whitespace
- two keys that differ only in case

A registered path may use bare `~`, `~/...`, `$VAR` and `${VAR}`. After
expansion it must be an absolute path to an existing directory. An unset
variable, a relative path or a missing directory is an error.

A registered path is the project root itself. Its `.hrafnar.toml` must be
directly in that directory: `hrafnar` doesn't search a parent for it.

## Project identity

`hrafnar` identifies a project by its root, resolved through symlinks to a
canonical path when it can be. A root that can't be resolved, such as a
deleted checkout, keeps the spelling it was recorded with. A recorded session
belongs to the selected project when the two paths are equal as written or
resolve to the same canonical path. Sessions of a deleted project still list
under the path they were recorded with.

A matching path doesn't prove the checkout is the same project. Before
`hrafnar message` continues a session, it checks that the recorded project
still exists and that its audit id matches the one recorded with the session.
See `hrafnar man message` for the full sequence.

## Which commands take -C

Each command treats `-C` in one of these ways:

- **Selects the project**: a run, `hrafnar list`, `hrafnar init` and
  `hrafnar sessions` without an ID. `hrafnar init -C PROJECT` creates
  `.hrafnar.toml` in the selected directory itself, never in an ancestor.
- **Asserts the project**: `hrafnar message ID` and `hrafnar sessions ID` take
  the project from the session's own record. With `-C`, the selected project
  must be that one, or the command fails.
- **Narrows to the project**: `hrafnar ps` covers the whole host, and with
  `-C` lists one project.
- **Refuses -C**: `hrafnar interrupt`, `hrafnar incidents`,
  `hrafnar sessions --all` and `hrafnar man`, which act on the whole host.

With `HRAFNAR_CONFIG_FILE` set, every command refuses `-C`.

## Pinning one config file

Set `HRAFNAR_CONFIG_FILE` to the absolute path of a config file to make it
the only config any `hrafnar` you start may use. The file can have any name.
Its directory is the project, the directory of the path as given even when
that path is a symlink to a file elsewhere, and its `[_audit]` block
identifies it as usual. While the variable is set:

- No `.hrafnar.toml` is looked for, wherever the command runs.
- The global config is not read. Its profiles, defaults, `[_hosts]` and
  `claude_token_command` are all out of reach, so `-p` can only choose among
  the profiles in the pinned file.
- `-C` is an error on every command, and so is `hrafnar init`.
- `hrafnar message` continues only sessions recorded in the pinned project.
  A continued session keeps the settings it was started with, so sessions
  that are still warm keep their model after you edit the file.
- `hrafnar sessions` and `--usage` default to the pinned project.

A relative or empty value is an error, and so is a path to a file that does
not exist. A session's own `hrafnar` calls run in the environment of the
`hrafnar` that launched the session, so every call under a pinned run is
pinned the same way, whatever the session's shell sets.

Pinning restricts what can be chosen, not what a choice leaves open. A
profile entry without a `model` lets the harness choose its own, so to fix
the model give every entry one. `hrafnar` writes the audit id into the file
on the first run if it lacks one, so either give the file an id or leave it
writable.
