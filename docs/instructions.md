# Instruction files

Claude finds instruction files on its own: the user's global one in
`~/.claude`, the project's and its parent directories', the ones those
import, and the one of a subdirectory the model reads into. A claude profile
entry's `claudemd` replaces all of that with a list you write, so a session
reads exactly the files you name. This page covers what the list means, how
its paths resolve, how imports are followed, and what a message to the
session reads.

## The three states

```toml
[profiles.review.claude]
claudemd = ["AGENTS", "~/.config/agents/review-rules"]
```

- **A list**: claude finds no instruction file itself and gets exactly the
  named files, each with what it imports.
- **An empty list**, `claudemd = []`: claude gets no instruction file at all.
- **Unset**: claude finds its own, as it would started by hand. This holds
  even when the `hrafnar` that launches it runs inside a session that has a
  list.

A list, empty or not, also turns claude's auto memory off: the session
neither reads the notes claude saved about the project nor saves any.
Without a list, claude's own settings decide that.

`claudemd` is claude only; on another harness's entry it is an error. So is
`CLAUDE_CODE_DISABLE_CLAUDE_MDS` in a claude entry's `env`, because `hrafnar`
sets that variable on every claude launch: `1` with a list, `0` without. So
is `CLAUDE_CODE_DISABLE_AUTO_MEMORY` beside a list, which sets it to `1`.

## Where the paths point

A relative path is relative to the project the run targets: the one `-C`
names, or else the current directory's. That holds whichever config file the
profile is in, as `git -C` reads its arguments, so a global profile naming
`AGENTS` means each project's own. `~`, `$VAR` and `${VAR}` expand from
`hrafnar`'s own environment, as in `writable_roots`. Name a file that is not
part of the project by a `~` or absolute path.

## Imports

A line in a file can import another with `@path`, as claude reads it:

- The path is relative to the file that imports it; `~` and absolute paths
  work too. Write `\ ` for a space in the path.
- An `@` inside a code block or code span, or in the middle of a word such
  as an email address, imports nothing.
- Imports nest up to five deep from each named file.
- An `@path` that names no readable text file stays as text.

Each file is given to claude once, however many files import it or by
whatever path, under a `Contents of PATH:` heading. The order is the order
files are first reached: the first named file, then its imports, each
followed by its own, then the next named file, and so on. A named file one
before it already imported appears where it was imported.

## What fails the launch

A named file that is missing, not a regular file, not UTF-8 text, or holds
a NUL byte fails the launch before claude starts, and the error names its
path. Everything together, imports included, must fit in about 120 KiB,
since it is passed to claude as one argument; an import over that size fails
the launch too, naming its path. Any other import that can't be read fails
nothing: it stays as text.

## Messages

The run records the resolved paths in its session row, as
`hrafnar man session-log` describes. Every message to the session reads
those same files again, whatever directory it is sent from. If one can no
longer be read, a message to a session with a recorded turn is refused
before anything is sent or interrupted. A session's first turn has no
record yet, so a message to it is checked only when the turn that takes it
starts, after the turn in flight has ended; so are messages sent with
`--no-continue` or `--launch`. Claude keeps the text it was first given
until the session is compacted, so an edit to one of the files reaches the
session only after that.
