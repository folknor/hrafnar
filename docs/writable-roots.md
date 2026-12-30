# Writable roots

A build needs to write outside the project, so a `workspace-write` run on
codex, grok or agy is also granted these paths, when they lie outside the
project:

- brokkr's build lock and worktree directory, `$HOME/.brokkr`
- the cargo home, `$CARGO_HOME`, else `$HOME/.cargo`
- brokkr's command history, `brokkr` under `$XDG_DATA_HOME`, else under
  `$HOME/.local/share`
- `$CARGO_TARGET_DIR`, and the target of a `./target` symlink, granted by
  its real path
- the `.git/lfs` store of a sibling checkout that holds a path dependency,
  when that store exists
- the stores and caches of each package manager the project uses, below

Two settings add more, and never replace these: a profile's
`writable_roots`, and the standing `writable_roots` under `[_sandbox]`,
which every session started from the project gets, whatever its profile
(`hrafnar man config`). Each entry may use bare `~`, `~/`, `$VAR` and
`${VAR}`, and must be absolute after expansion; `~user` isn't supported.
An entry with an unset variable, an unsupported form or a relative path is
dropped with a warning.

The roots are recorded with the run, and `hrafnar sessions ID` lists them.
A codex `config` override of `sandbox_workspace_write.writable_roots`
replaces the whole list. The recorded list excludes the harness's own
grants and the nested-call socket's directory.

## Package manager stores

A package manager's roots are granted when one of its marker files is a
regular file anywhere in the project. In a git checkout that means a file
git lists, tracked or untracked but not ignored. Outside git it means a file
at most eight directories down, outside dot directories, `node_modules` and
`target`. A marker under `node_modules`, or reached through a symlinked
directory, doesn't count.

| Tool | Markers | Roots |
|---|---|---|
| pnpm | `pnpm-lock.yaml`, `pnpm-workspace.yaml` | the store and lock directory, under "pnpm" below; `pnpm` under `$XDG_CACHE_HOME`; `pnpm` under `$XDG_STATE_HOME` |
| npm | `package-lock.json`, `npm-shrinkwrap.json` | `$npm_config_cache`, else `$NPM_CONFIG_CACHE`, else `~/.npm` |
| bun | `bun.lock`, `bun.lockb` | `$BUN_INSTALL_CACHE_DIR`, else `$BUN_INSTALL/install/cache`, else `~/.bun/install/cache` |
| uv | `uv.lock` | `$UV_CACHE_DIR`, else `uv` under `$XDG_CACHE_HOME`; `$UV_PYTHON_INSTALL_DIR`, else `uv/python` under `$XDG_DATA_HOME` |
| pip | `requirements.txt` | `$PIP_CACHE_DIR`, else `pip` under `$XDG_CACHE_HOME` |
| go | `go.mod`, `go.work` | `$GOMODCACHE`, else `pkg/mod` under the first `$GOPATH` entry, else `~/go/pkg/mod`; `$GOCACHE`, else `go-build` under `$XDG_CACHE_HOME` |

An unset or relative XDG variable means its default: `~/.cache`,
`~/.local/share` or `~/.local/state`. A tool's own variable must be an
absolute path. Set to anything else, such as `GOCACHE=off`, it drops that
root with a warning, and the default isn't granted in its place.

The environment is the one the run gets, a profile's `env` included. No
tool's own config is read, except pnpm's global `config.yaml`. A store moved
in `pnpm-workspace.yaml` or `go env -w` isn't found: add it to the standing
`writable_roots`. `requirements.txt` is a guess at pip, since other tools
read it too.

## pnpm

The store granted is the one pnpm uses for a project that sets none:
`$pnpm_config_store_dir`, else `storeDir` in pnpm's global `config.yaml`,
else `$PNPM_HOME/store`, else `pnpm/store` under `$XDG_DATA_HOME`.

Left to itself, a sandboxed pnpm passes over its default store and makes one
inside the project. So when nothing above names a store, a codex or grok run
gets a `PNPM_CONFIG_HOME` whose `config.yaml` names the default one. A
project's own `storeDir` still wins, and so does anything on pnpm's command
line. Your `auth.ini` is still read. The directory goes when the run ends.

pnpm also locks outside the project, in
`$XDG_RUNTIME_DIR/pnpm-store-operation-locks-UID`. Codex and fresh grok runs
are granted that directory alone, created if missing. With no usable
`$XDG_RUNTIME_DIR`, pnpm locks under `/tmp`, which needs no grant.

What to expect:

- **You have a global `config.yaml` without `storeDir`:** it is used as it
  is, and the launch warns with the line to add.
- **Your roots leave out the store or the lock**, through a codex `config`
  override or a resumed grok session: the launch warns, and no store is set
  that the run can't write.
- **The project is on another filesystem than the store:** packages are
  copied from the default store, which needs room on both. Outside, pnpm
  uses a store on the project's filesystem. To keep to that one, set
  `storeDir` in the project and grant it.
- **pnpm older than 12** ignores `PNPM_CONFIG_HOME` and still makes a store
  inside the project. Set `storeDir` in your global pnpm config.
- **Agy** gets the store but neither the lock nor `PNPM_CONFIG_HOME`: its
  shell has no network, so run installs elsewhere.

This holds for commands that keep the environment the run started with. A
codex `shell_environment_policy` or a shell startup file can change it.

## Filters

Every root, derived or configured, passes the same filters. A root
spelled with `..` is refused. A root is resolved through its symlinks
first, and the rest of the filters apply to where it leads; one that exists
but can't be resolved, such as a dangling symlink, is refused. A root is
refused when it is `/`, the project or one of its parents, or your home
directory or one of its parents. A root inside the project is skipped,
since the project is writable already. A sibling of the project is allowed.

A codex profile whose `config` sets `sandbox_workspace_write.writable_roots`
**replaces** the whole set, project `.git` and standing roots included,
with exactly what it lists. Those paths pass none of the filters. The run
records what it got.

## Roots that don't exist yet

A path that doesn't exist yet is granted as written, since a build may
create it, after its deepest existing parent is resolved through its
symlinks. Agy can't grant a directory that doesn't exist. Before an agy run,
`hrafnar` creates a missing package manager root that came from defaults
alone, with a note. Every other missing root, including one a tool's
variable or an XDG variable chose, is dropped with a note, and a fresh
launch grants it once it exists.
