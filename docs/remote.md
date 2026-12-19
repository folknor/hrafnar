# Running on another host

`-H HOST` runs a `hrafnar` command on another host instead of this one,
over ssh. Every command takes it except `hook`. HOST naming this host is
the exception to all of this page, under "-H naming this host".

```sh
echo "review the parser" | hrafnar -H bygg -p review
hrafnar -H bygg ps
hrafnar -H bygg message ID < followup.txt
```

## What runs where

The command is a submission to HOST, run there by HOST's own `hrafnar` as
if you had typed it there. HOST runs the harness, checks its version,
holds its claims and keeps its records: the session, the launch and its
transcript live on HOST, and follow-ups go there too, with
`hrafnar -H HOST message ID` and `hrafnar -H HOST sessions ID`.

This host records nothing about it, and its own launches make no claim
about it. A `-H` call made inside a session `hrafnar` launched goes, like
any nested call, to the `hrafnar` that launched the session, which runs it
on HOST. The session's launch settles without it, so work that could race
it there is yours to check, with `hrafnar -H HOST sessions --launch ID`.

`-C` names a project in HOST's own registry (`[_hosts.HOST.projects]` in
its global config). Without `-C`, the command runs in the same directory path
on HOST as here. When that path does not exist there, a command that
takes its project from the directory is refused: a run, `init`, the
session list and a relative `-C`. The rest run from HOST's home, saying
so: `list`, a named `-C`, a command whose project comes from its session,
and one that acts on the whole host.

`-H` to another host can't be used under `HRAFNAR_CONFIG_FILE`, whose
file is on this host.

## -H naming this host

`-H` naming the host it is typed on runs the command right there, exactly
as if `-H` were absent: no ssh, and none of the restrictions on this page.
So a session that passes `-H` with its own host's name works where that
host refuses ssh to itself. A host is named as in `hrafnar man config`:
`-H BYGG` and `-H bygg.example.ts.net` both name `bygg`.

This goes by name, not by where ssh would land. An ssh config alias that
maps this host's own name to another machine runs here, not there. A
`user@` destination, an IP address, a name whose first label is all digits
or starts with `0x`, and anything not spelled as a host name (letters,
digits, `-` and `.`) never count as this host: they are treated as another
host.

## What HOST needs

- the same `hrafnar` build, on the PATH an ssh command gets there or in
  `~/.cargo/bin`. `hrafnar --version` names a build's source identity; a
  different build is refused before anything is sent.
- an ssh login this host can make without a prompt. `ssh` runs in batch
  mode with your own ssh config, without a terminal, forwarding or
  connection sharing. `HRAFNAR_SSH` names another program to run in its
  place, with the same arguments.

- every harness you run there, and what it needs (`node` for codex, a
  `claude_token_command`'s tools), on that same PATH.

That PATH is what the user's shell on HOST sets for a command run over ssh,
not interactively and not as a login: a directory added only in an
interactive shell's startup file is missing, so a harness your own shell
there finds is not installed as far as `-H` goes, and a profile without
`--harness` picks among the harnesses that are found. When `hrafnar` was
found only in `~/.cargo/bin`, that directory is added to it. For zsh, set
PATH in `~/.zshenv`, which every zsh reads. bash reads no user file for
such a command on most systems, so on a bash host it is set system-wide or
by sshd. A profile entry's `env.PATH` replaces it for that entry's runs.
Over `-H`, a refusal that a harness is not installed says which PATH it
searched.

To see which harnesses HOST has, and whether its `hrafnar` supports them,
run `hrafnar -H HOST list --json`.

The command runs without the variables that mark an ssh login
(`SSH_CONNECTION`, `SSH_CLIENT`, `SSH_TTY`), so a harness finds the login
it has on HOST's desktop session. A harness you signed in to only from an
ssh session there, which some keep apart for ssh logins, is then signed
out for `-H`: sign in to it on HOST's own session.

## Stdin, output and the exit status

A run or a message reads all of stdin here first, then sends it. Its
launch id is chosen here before anything is sent: yours from
`--launch-id`, or one minted and printed as `launch: ID`. HOST's stdout
and stderr arrive as HOST prints them, and the command exits with HOST's
status. A launch that HOST could not confirm over exits 3.

Signals behave as on a direct call: the first Ctrl-C, SIGTERM or SIGHUP
ends the turn on HOST and records it, a second forces HOST's exit, and a
third stops waiting, as a lost link does. `--deadline-secs` holds on HOST
from the time left when the command was sent, so the time it took to get
there is added to it. A command whose deadline ran out on the way starts
nothing there and exits 7.

Output that HOST could not relay in full, because something its command
left running kept printing after it ended, is reported, and a command
that would have succeeded exits 1.

## When the link is lost

If the connection drops, or nothing comes from HOST for two minutes,
after the command was sent, how it ended on HOST is unknown. A command
that is no launch, such as `list`, exits 1 saying its output may be
incomplete. A run or a message exits 3 and prints the launch id and a
submission nonce:

```text
error: the link closed. How the command ended on bygg is unknown, and it
may still be running there.
  Look it up with `hrafnar -H bygg sessions --launch ID`: that record is
  this submission's when it shows submission NONCE.
```

A record under that id shows `submission:`. When it is not the nonce
printed here, or there is no record, this submission's outcome stays
unknown.

On HOST, a command that loses its link at once, or hears nothing from
this host for two minutes, is stopped as its deadline would stop it: its
turns are ended and recorded as `hrafnar lost the host it was run from`,
and the session can be messaged. A grok turn can't be interrupted, so it
is ended without an answer. Nothing reconnects: what HOST printed after
the link was lost is in HOST's records, not here.
