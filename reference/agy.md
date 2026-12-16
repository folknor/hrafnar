# agy

agy is Google's Antigravity CLI, a closed Go binary: every fact here comes
from `agy --help`, `agy changelog`, the strings in the binary, or a probe of
agy 1.5.32. The adapter's own rules are in the module doc of
`harness::agy`; this page holds what the permission mapping rests on.

## Permissions

agy has two separate controls, and hrafnar's levels need both:

- **The Agent Mode**, `--mode accept-edits|auto|plan`. The stream never
  reports it (`init.permission_mode` is the `toolPermission` setting,
  `request-review` by default, `always-proceed` under
  `--dangerously-skip-permissions`), so a driver has to set it rather than
  read it. The operator's saved `agentMode` applies otherwise.
- **The terminal sandbox**, switched on by `--sandbox` and implicitly by
  `--mode auto`. Under `accept-edits` with `command(touch)` allowed,
  `touch ../x` wrote the file without `--sandbox` and failed
  `Read-only file system` with it.

### What each mode does headless

- `plan` is a planning behaviour, not a read-only sandbox: the first `ls`
  was denied, and with file tools alone the model read a file, wrote an
  `implementation_plan.md` artifact under `~/.gemini/` and stopped to ask
  for approval.
- `accept-edits` denies shell commands that no allow rule covers: the
  first `ls` was denied as `command`.
- `auto` runs shell commands inside the sandbox without asking. A command
  that would leave the sandbox goes to a reviewer model interactively; in
  `-p` it is denied.
- A denied call ends the headless turn on the spot, reported as
  `status: SUCCESS` with an empty response and the call in
  `denied_actions`. The model never sees the refusal. A `--conversation`
  resume with a message saying so carried on and reported it (captures
  `target/agy-probe/853940` and `854450`, not committed); its `result`
  had no `denied_actions`, so the list is per process. hrafnar continues
  such a turn that way, gated and bounded (`run_agy` in
  `src/harness/agy.rs`).

Nothing makes agy's shell read-only, so `read-only` has no agy mapping and
is refused.

### The sandbox and the file tools

The terminal sandbox confines shell commands: the workspace is writable,
`.git` inside it is read-only (`git commit` fails on `.git/index.lock`),
the rest of the filesystem is read-only, and the changelog says
`~/.config`, `~/.docker`, `~/.kube` and `~/.git-credentials` are blocked.
A commit signed with a key under `~/.ssh` failed with the key reported
missing, so the sandbox hides that too. Commands in it run with
umask 000: `touch` created a mode 0666 file.

agy's file tools are not in the sandbox. Under `auto` they created a new
file in `../` with no prompt, while editing an existing file there was
denied. `allowNonWorkspaceAccess` reads `false` in `/config` throughout.

### Granting paths

`--add-dir <dir>` opens a directory to the shell and to the file tools
alike: under `auto`, the edit tool changed an existing file in an added
directory and a shell `touch` there succeeded. `--add-dir <project>/.git`
makes `.git` writable, and `git commit` then succeeds. A directory that
does not exist is silently not granted: `mkdir -p <missing>/sub` stayed
`Read-only file system` and the run started normally.

`--settings` takes a JSON object of `settings.json` keys for one session,
never saved, and its `permissions.allow` rules work in the syntax the
denial notice names: `write_file(<abs path>)` let the edit tool change a
file `auto` had denied, and `command(<name>)` is a prefix rule
(`command(git)` covers `git log` and `git status`; `command(git *)`
matched nothing). The changelog says commands that set `PATH`, `LD_*`,
`GIT_*` and the like need an exact match regardless. Rules also merge from
`~/.gemini/antigravity-cli/settings.json`, `~/.gemini/config/config.json`
and the per-project files under `~/.gemini/config/projects/`, project
winning.

### Skipping permissions

It approves every call probed, including overwriting a file in `../`, and
the shell is not sandboxed even with `--sandbox`. The changelog says it
still honours explicit deny rules and a built-in denylist of system
commands; which commands that list holds is untested.

### The mapping

- No `sandbox`: no flags; agy's own settings and saved mode.
- `workspace-write`: `--mode auto --sandbox` and one `--add-dir` per
  effective root, the project's `.git` included. hrafnar writes no
  `--settings` rules, since `--add-dir` already covers both tool kinds.
- `danger-full-access`: `--mode auto --dangerously-skip-permissions`.

No flag combination probed gives both no denials and a contained shell,
and none confines the file tools.
