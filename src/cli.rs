//! The command line. `hrafnar` with no subcommand is the run itself (stdin to
//! the harnesses), with the archetype as `-a`, the profile as `-p` and the
//! global `-C` selecting the project. The verbs are `message`, `interrupt`,
//! `list` (`ls`), `ps`, `sessions`, `transcript`, `incidents`, `init`, `man`, `hook` and `help`.
//!
//! `Cli::try_parse_checked` rejects run flags beside a subcommand, because
//! clap would accept them in front of one and silently drop them. Which commands accept
//! `-C` is one exhaustive policy here (`Cli::project_scope`).
//!
//! The help text is what orchestrating agents read in place of the docs, so it
//! states the rules they would otherwise trip on: profile precedence and the
//! sandbox default, the digest fields, exit status, and continuation limits. The
//! harness lists and stale cutoffs in it are filled in from
//! `harness::Harness` at runtime, so they cannot drift. Change the behaviour,
//! change the help.

use clap::{CommandFactory, Parser, Subcommand};

const AFTER_HELP_TEMPLATE: &str = "\
Instructions come on stdin. With no archetype they are sent unchanged; with
-a, the archetype's priming prompt is prepended. `-a bare` also sends stdin
unchanged, whether or not `bare` is in the config. Every run starts one fresh
session on one harness, and the session ID is printed above the response so
you can follow up with `hrafnar message <ID>` while the cache is warm. For
several opinions, launch several `hrafnar` calls; launches on one host are
spaced apart automatically to avoid rate limits (--launch-spacing-secs N
changes the gap a run leaves behind it).

Steering a running agent: `echo \"<new info>\" | hrafnar message <ID>`. It ends
the {INTERRUPTIBLE} turn in flight, and the run that owns the session continues it
with your message and reports that answer to its own caller. Do not
stop or kill the `hrafnar` process to interrupt an agent; use `hrafnar message`,
or `hrafnar interrupt <ID>` to stop without a message.

Runs can take hours, and a `hrafnar` call is a shell command like any other:
when the harness running it stops it at a time limit, `hrafnar` interrupts the
turn exactly as above. In your own session, launch `hrafnar` with the largest
timeout your harness allows. Inside a session hrafnar launched, the hard
deadline hrafnar sets on every shell command, a `hrafnar` call included, is
{COMMAND_LIMITS}. Claude runs every command in
the foreground there, and the agent cannot ask for longer (`hrafnar man
limits`). With --deadline-secs N a run or message stops by itself N seconds
after it started: its turn is interrupted and recorded the same way, and it
exits 7 (`hrafnar man deadline`).

Inside a session hrafnar launched, a `hrafnar` command that reaches the
launching hrafnar's socket is run by it outside the session's sandbox, as if
typed, and its result relayed (`hrafnar man nested`). An agy entry without
`sandbox` runs on agy's own settings, which can hide that socket from agy's
shell; a nested call then fails `cannot reach the hrafnar that launched this
session` (`hrafnar man sandbox`). A run whose socket cannot start warns and
runs without it, unless its profile sets `nested = \"required\"`: then it, and
any `hrafnar message` that could continue its session itself, fails before
the harness starts (`hrafnar man profiles`).

Settings resolve from the command line, then the project's .hrafnar.toml, then
the global config ($XDG_CONFIG_HOME/hrafnar/config.toml, else
~/.config/hrafnar/config.toml). `hrafnar list` shows the archetypes and profiles
you can use; `hrafnar list --all` the whole result and where each value came
from. With HRAFNAR_CONFIG_FILE set to an absolute path, that file is the whole
config and its directory the project: no other .hrafnar.toml is looked for, the
global config is not read, -C and init are refused, and `hrafnar message` continues only
that project's sessions. Nested calls inherit it (`hrafnar man projects`).

Another project (-C): `hrafnar -C <name>` acts on a project registered on this
host in the global config, under [_hosts.<host>.projects] as `name = \"path\"`; the
path must hold the project's .hrafnar.toml itself. A name matches ignoring case,
and `owner/name` keys also match by the part after the slash. A path selector
is spelled as one (`-C ../bz`, `-C ~/src/bz`) and is searched upward like the
current directory. There is no fallback between the two. The current directory
never changes; -C picks the project. `hrafnar message` and `hrafnar sessions <ID>`
take the project from the session itself, and -C there must agree with it.
`hrafnar ps` covers the whole host unless -C narrows it to one project.
{PROJECT_REFUSALS} refuse -C.

Profiles (-p): a profile is a tier of work, a [profiles.<name>] table holding
an optional `comment` and `nested`, and one entry per harness that can serve it
({HARNESSES}), each with that harness's model, effort, sandbox and env:
  [profiles.review.codex]
  model = \"gpt-5.6-terra\"
  [profiles.review.claude]
  model = \"opus\"
Without -p the run uses [_defaults].profile. The harness is --harness if given
(the profile must have an entry for it); else the first harness in
[_defaults].prefer that the profile defines and this host has installed; else
the profile's only installed entry. Otherwise the run fails asking for
--harness. A chosen harness that is not installed, or whose version hrafnar
does not support, fails the run before anything launches; no other is tried
(`hrafnar man versions`). A project's .hrafnar.toml may add profiles but never
redefine a global one: the same name in both files is an error. `sandbox`
defaults to read-only, so an entry has to
ask for workspace-write before a {READ_ONLY_DEFAULT} run may modify files. An
agy entry takes workspace-write (file edits outside the project, the writable
roots and the nested-call socket's directory are denied, and so is a shell
command asking to leave agy's sandbox, unless an agy allow rule of the
operator's approves it; the sandboxed shell can write those paths plus /tmp
and others agy's sandbox opens itself) or danger-full-access, and without
`sandbox` runs on agy's own settings; agy has no read-only. Claude and maki entries
must omit `sandbox`: what a claude run can touch is decided by Claude Code's
own permission settings, a maki run's by maki's permissions.toml, which by
default lets maki edit the project. Maki entries must also omit `effort`,
which maki ignores. Agy entries must too, and take only the models
gemini-4-neon-low, -medium or -high, which carry the effort; without one they
run gemini-4-neon-low. A codex or agy workspace-write run is by
default granted the project's own .git, when that is a real directory at the
project root, so it can git commit (a
codex config override of sandbox_workspace_write.writable_roots replaces it);
any run that changes git hooks or config is warned about at exit, by path
(`hrafnar man sandbox`). A claude run started from inside a Claude Code session
may fail to authenticate, since Claude Code does not pass CLAUDE_CODE_OAUTH_TOKEN
on; a global claude_token_command, in [_hosts.<host>] or [_defaults], fixes that
(`hrafnar man claude-token`).
A claude entry's `claudemd = [\"AGENTS.md\", ...]` gives the session exactly
those instruction files and what they @-import, in place of the CLAUDE.md files
claude would find; `claudemd = []` gives it none, and unset leaves claude to find
its own. A relative path is relative to the project the run targets (-C), from
whichever config sets it; a message reads the recorded files again
(`hrafnar man instructions`).

Output: a `--- <harness> ---` header, then `session: <ID>`, then the
response. When hrafnar prints a turn's response, it prints a digest between
the session line and the response, always for codex, claude, maki and agy; a
grok run omits it when it captured a clean answer and exited 0:
  harness exit / harness signal
                    the harness process's exit status, not hrafnar's own
  captured          true if a final answer was captured directly; false also
                    appears when a final answer was recovered from a transcript
  blocked           auth or quota, followed by the harness's refusal text;
                    shown even if the harness established no turn
  resets            the quota reset in UTC (exact or estimated), or unknown
  next              follow-up advice for the refusal; inspect possible effects
                    before replaying, and wait for any unconfirmed teardown
  turn failed       the reason the harness gave for ending the turn
  stopped           why the turn ended without an answer, when the harness
                    said so in a field: turn_limit, output_limit,
                    context_limit, cancelled or other, then its own word
  hrafnar failed     hrafnar could not verify the result (`hrafnar man failures`);
                    the run fails even if an answer was captured
  terminated by hrafnar
                    why hrafnar ended the turn: an interrupt, a signal, its
                    deadline, an agy quota refusal that left the turn open,
                    or a stall watchdog for codex or agy
  last retry notice on a run with no answer, the latest request codex said
                    it was retrying, and how long before the end; codex may
                    have recovered since. Never a turn failure
  recovered         the final answer was restored from codex's transcript
  permission denied how many tool calls the permission gate refused, and
                    the first few; on claude or maki an answer beside it
                    stands, but was reached without those calls; maki's
                    number is a lower bound, missing refusals a script
                    handled (`hrafnar man denials`); agy ends
                    the turn there, so where it can resume the session
                    hrafnar continues it past a denial it recognises (at
                    most 5 times) and says how many times
  turns / usage     turn count and token usage (input, cached, output, reasoning)
                    shown as unreported when unknown or too large to count
  transcript        codex's rollout file and its last events
  incident          a forensic bundle for the run (see `hrafnar incidents`)
The output ends with a `runtime:` line. A provider refusal exits 8 for sign-in
or 9 for quota, subject to stop and teardown status. The exit status is 1 when the run
produced no answer, including runs that died, stalled or were interrupted, or
an answer that came with `hrafnar failed`. It is also 1 when an answer could
not be written to stdout (a full disk, say): the turn ran and was recorded, so
read it with `hrafnar sessions <ID>` rather than sending it again. A reader
that closes the pipe early (`| head`) changes nothing.

Every run and message is a launch. Name it with --launch-id <ID> (never used
before on this host), or read the id hrafnar picks from the first stderr
line, `launch: <ID>`. `hrafnar sessions --launch <ID>` (--json for one
object) shows every invocation that launch made, retries included, what
became of each, and the launches they ran, recursively; `complete` says
nothing more can join, and `end.refusal` types a refusal before the harness
started (`hrafnar man launches`).

When a run ends, whatever its agent left running (background commands, daemons,
shells in sessions of their own) is ended before `hrafnar` reports. That is
recorded and never printed. Anything that could not be ended is printed above
the `runtime:` line as `left running:` with its pids and command lines, or
`teardown outcome unknown:`, and the exit status is 3 whatever the answers were:
those processes may still be changing the tree, so check them before starting
more work there. Exit 7, the deadline's, says everything is confirmed over.
Exit 8 says the provider refused the run's sign-in, and 9 that it refused the
run on usage or plan limits, each as the harness itself reported it; such a
run is never auto-resumed. An interrupt or a deadline that ended the run
keeps its own status (1, 7) even beside a refusal.

Examples:
  echo \"what does foo() do?\" | hrafnar -p deep          Plain prompt, 'deep' profile
  echo \"audit the auth flow\" | hrafnar -a security      With an archetype
  echo \"ask claude\" | hrafnar -p deep --harness claude  The profile on another harness
  echo \"check bz\" | hrafnar -C bz                       Another registered project
  echo \"check\" | hrafnar -a bugs --dry-run              Preview the prompt
  echo \"follow up\" | hrafnar message <ID>               Message a session, running or not
  hrafnar interrupt <ID>                                Stop a {INTERRUPTIBLE} run mid-turn
  hrafnar list                                          Archetypes and profiles

Commands are message, interrupt, list (ls), ps, sessions, transcript,
incidents, init, man, hook and help. `hrafnar ps` lists what is running on
this host now, across projects; -C or --claude-session narrows it.

More depth on any of this: `hrafnar man` lists the bundled topics.";

/// Help templates name harnesses through markers, filled from
/// `harness::Harness` by `render`: `{INTERRUPTIBLE}` (the harnesses whose
/// turns can be interrupted), `{UNINTERRUPTIBLE}` (the rest), `{HARNESSES}`
/// (every supported harness), `{CUTOFFS}` (each harness's stale cutoff),
/// `{COMMAND_LIMITS}` (each harness's shell command limit),
/// `{READ_ONLY_DEFAULT}` (the harnesses an omitted `sandbox` runs read-only),
/// `{USAGE_LEDGER}` (the harnesses the usage report counts) and
/// `{TRANSCRIPT_SERVED}` / `{TRANSCRIPT_REFUSED}`. Hand-written lists here
/// drifted from the code that decides them, and a new harness would have been
/// missing from every one. A sentence that explains per-harness behaviour
/// rather than listing a set some function decides (the digest, the
/// permission-denied field, the `.git` grant, whose set is private to
/// `harness::permissions`) stays prose; a name-presence test over it was
/// weighed and refused, since a paragraph can name every harness and still
/// classify one wrongly.
fn render(template: &str) -> String {
    use crate::harness::Harness;
    template
        .replace("{INTERRUPTIBLE}", &Harness::interruptible_names())
        .replace("{UNINTERRUPTIBLE}", &Harness::uninterruptible_names())
        .replace("{HARNESSES}", &Harness::supported())
        .replace("{CUTOFFS}", &Harness::stale_cutoff_prose())
        .replace("{COMMAND_LIMITS}", &Harness::command_limit_prose())
        .replace("{PROJECT_REFUSALS}", &project_refusals())
        .replace("{READ_ONLY_DEFAULT}", &read_only_default_names())
        .replace("{USAGE_LEDGER}", &Harness::usage_ledger_names().0)
        .replace(
            "{TRANSCRIPT_SERVED}",
            &crate::harness::transcript_served_names().0,
        )
        .replace(
            "{TRANSCRIPT_REFUSED}",
            &crate::harness::transcript_served_names().1,
        )
}

/// The harnesses an entry without `sandbox` runs read-only on, as `codex or
/// grok`: read from `Permissions::profile`, which resolves an omitted level,
/// so the help states the level a run records.
fn read_only_default_names() -> String {
    use crate::harness::{Harness, Permissions};
    crate::harness::or_names(
        Harness::all()
            .iter()
            .copied()
            .filter(|h| Permissions::profile(*h, None).recorded_level() == Some("read-only")),
    )
}

/// A rendered template, for clap attributes, which take a `&'static str`.
macro_rules! rendered {
    ($name:ident = $template:expr) => {
        static $name: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| render($template));
    };
}

rendered!(AFTER_HELP = AFTER_HELP_TEMPLATE);
rendered!(MESSAGE_AFTER_HELP = MESSAGE_AFTER_HELP_TEMPLATE);
rendered!(INTERRUPT_AFTER_HELP = INTERRUPT_AFTER_HELP_TEMPLATE);
rendered!(
    MESSAGE_ABOUT =
        "Send stdin to a session, interrupting its {INTERRUPTIBLE} turn if one is running"
);
rendered!(
    INTERRUPT_ABOUT =
        "Interrupt a {INTERRUPTIBLE} run in flight, then print how to resume its session"
);

const MESSAGE_AFTER_HELP_TEMPLATE: &str = "\
If a {INTERRUPTIBLE} turn is in flight, it is interrupted (as `hrafnar
interrupt` does), and the run that owns the session continues it with the
message, in that run's environment; its caller gets the answer, and this
command exits 0 once the run has taken the message. The turn is cut off and
whatever it had not finished is lost. A run that cannot take it, because it is
stopping or something it started survived, leaves the message to this command,
which then continues the session itself, as it does an idle session. A
message racing a self-finish that already won exits 4 without interrupting
the finishing turn.

--no-continue never continues the session from this command: where it would,
it prints `not delivered:` and exits 4, or 5 when the turn it acted on was
recorded as interrupted. A {UNINTERRUPTIBLE} turn in flight, a run started by a
hrafnar build that cannot confirm taking a message, and a run whose hrafnar is
stopping or has taken as many messages as one takes exit 4 too, before
anything is interrupted. It skips the
checks for a turn this command would start (harness binary and version,
credential), and
4 or 5 says nothing about whether the session can be continued.

--launch LAUNCH addresses the message to a launch (the id given to
--launch-id, or printed as `launch:`) rather than a session: only a run of
that launch, on whatever session it runs now, takes it, interrupting its turn,
and this command never continues a session itself. A launch that has ended
exits 4, as do the --no-continue refusals above; a launch with no run in
flight now, or an id with no launch recorded yet, prints `not yet:` and exits
6: retry within your own deadline.

A {UNINTERRUPTIBLE} turn in flight cannot be
interrupted; the message is refused until it ends. A run already recording
waits for its handoff. A run started by a hrafnar build that cannot hand off
its result must finish first. The project, the harness binary and that
hrafnar supports its version (`hrafnar man versions`), a claude
session's claude_token_command token and a HOME claude can represent (UTF-8),
a recorded claude session's claudemd files being readable (not under
--no-continue or --launch, where the run that takes the message reads
them), and a codex or grok session's saved home being selectable, are checked
before anything is interrupted. If maki's sessions directory changed
(XDG_STATE_HOME or HOME), it must contain the session. A failure there
interrupts nothing.

The session must come from a run on this host: its harness is read from the
record that run left (`hrafnar sessions` lists them), and an ID with no record
is refused, as is a session with a record that cannot be read, unless the
message is only handed to a run in flight. A launch id (the `launch:` line) is refused naming its session.
The run continues in the project the session was started in,
whatever the current directory; -C only asserts it. Under HRAFNAR_CONFIG_FILE
-C is refused and the session must belong to the pinned project. There is no -a, -p or --harness. Stdin is sent as-is, with no
archetype prime, and the session keeps the sandbox, model, effort, claude
credential source and claudemd files it was started with; the files are read
again for each message (`hrafnar man instructions`).

Continuing only pays off while the model host's prompt cache is warm, so a session
last touched more than {CUTOFFS}
is refused, as is one whose cache window cannot be established. When that
happens, start a fresh run and restate the context the new session needs; or,
when reprocessing the session's history at the uncached rate is still the
cheaper option (a long run cut short by a usage limit, an outage or a reboot),
pass --cold, which lifts this refusal and no other and says how cold the
session is before sending. The limit is checked when this command starts the
next turn itself.

The exit status is 1 if the turn produced no answer (or `hrafnar failed` to
verify it), and 3 if anything it
started was left running (which outranks 1). Delivery-only refusals and
provider refusals recorded only in audit exit 4, or 5 if the targeted turn
was interrupted. Exit 6 is --launch's, and 7 is --deadline-secs's, which
bounds this command and not the run that takes the message. A turn this command runs
that the provider refused exits 8 (sign-in) or 9 (limits), as a run does. A
message whose fate cannot be told (the run may have taken it) exits 1. A session whose earlier `hrafnar` is gone while that run's
processes are still being torn down is refused until they are.";

const INTERRUPT_AFTER_HELP_TEMPLATE: &str = "\
Works on {INTERRUPTIBLE} runs, not {UNINTERRUPTIBLE}. This ends the turn, waits for the run
to record its session, and prints the `hrafnar message` command that continues
it. A run already recording waits for its exact handoff without signalling.
A provider refusal is reported separately from whether the targeted turn
was interrupted. A confirmed refusal recorded only in audit exits 0.
A run started by a hrafnar build that cannot hand off its result must finish
first. The interrupted run exits 1, like any run that produced no answer; a
claude turn that had finished its reply and was running its Stop hooks keeps
that answer and exits 0. To stop a
turn and send new information in one step, use `hrafnar message` instead.

Signalling the `hrafnar` process (Ctrl-C, SIGTERM, a stopped background task)
ends its {INTERRUPTIBLE} turns the same way and records them before exiting; a
second signal skips that and tears the runs down at once, which can lose their
records, and a third exits without waiting for the teardown to report. SIGKILL
loses the session, though what the runs started is still torn down.";

rendered!(TRANSCRIPT_AFTER_HELP = TRANSCRIPT_AFTER_HELP_TEMPLATE);
rendered!(
    USAGE_HELP = "Report what recorded {USAGE_LEDGER} invocations spent: tokens per harness \
                  and model, invocations and turns per profile. Models whose token counts \
                  overflow show tokens unreported. A message counts toward the profile its \
                  session was started under"
);

const TRANSCRIPT_AFTER_HELP_TEMPLATE: &str = "\
Entries come in the order the harness wrote them, numbered from 0: user and
assistant text, reasoning, each tool call with its full arguments and each
tool result with its content, as the harness recorded them. Injected
instructions are `context`, never `user`, except what agy adds inside the user
message itself. agy records no call ids: its are inferred from the order of
calls and results, marked `call_id_inferred`, and can be wrong. An entry
carries the run_id of the invocation it was written during when hrafnar
recorded and can still verify that invocation's part of the file; otherwise
its run_id is null.

Sessions of {TRANSCRIPT_SERVED} are served; a {TRANSCRIPT_REFUSED} session is
refused as unsupported. A claude session hrafnar did not start is looked up under the
claude config directory of this environment.

Claude subagents: each writes a stream of its own. --agents lists them, with
the tool call claude records as having started each and which stream, if any,
was seen holding that call, and the model and finished state claude records
for each (null when it records none); --agent AGENT reads one. In a subagent stream `user` is what its parent agent sent,
and run_id is always null.

Paging: --from and --limit select entries. Each page prints a continuation;
pass it with --expect on the next call to read the same stream's same bytes,
so a page never shifts under a file that grew or was rewritten in between. A
refused continuation means start again from --from 0. Without --expect each
call reads the file as it is now.

Following a session: --json --watch prints a line for each change, until you
interrupt it or close the pipe. Put each entry at its number `n`, replacing
the one there, and drop any numbered `total` or above. To pick up after a lost
connection, pass the last line's continuation with --expect. A first turn in
flight that has written no transcript yet is waited for. Whether a turn is
running is `hrafnar ps`'s to say. More in `hrafnar man transcript`.";

const PS_AFTER_HELP: &str = "\
One entry per launch (a `hrafnar` run or message) whose command has not
ended, oldest first, with each of its runs in the state `hrafnar message`
and `hrafnar interrupt` classify it by:
  [in flight]        a turn is in flight on its session
  [recording]        the turn ended and is being recorded
  [cleanup pending]  its hrafnar is gone; processes still being torn down
  [ambiguous]        more than one live run, or an unreadable marker; retry
  [mixed]            its runs are in different states, listed per session
  [no turn]          no run of it observed in flight: it has not started one
                     yet (it may be queued behind the host launch lock), or
                     is between runs, or is finishing up
  [unknown]          a marker that could show its run cannot be read
A run that cannot be joined to an open launch is listed on its own.

Selectors combine, and work with --json and --watch:
  -C PROJECT           what runs in that project, plus any launch whose
                       project is not resolved yet, since it may be there
  --claude-session ID  launches made from inside that Claude Code session,
                       nested ones included; in its own shell commands,
                       --claude-session \"$CLAUDE_CODE_SESSION_ID\"
  --label KEY=VALUE    (repeatable) launches given that label themselves; a
                       nested launch does not inherit its parent's labels here
--claude-session and --label leave out runs listed on their own, which record
neither.";

const LIST_AFTER_HELP: &str = "\
This is the authoritative view of what a run in this directory can use. It
merges the project's .hrafnar.toml with the global config, so reading
.hrafnar.toml alone gives an incomplete and often wrong answer: profiles and
archetypes may live in the global file.

By default it lists the archetypes; the installed harnesses with their
versions, one a run would be refused on marked NOT SUPPORTED (`hrafnar man
versions`); and the profiles with at least one
harness installed on this host: each with its installed harnesses, the one a
plain `-p <name>` would pick marked `*` (none when the choice is ambiguous),
and the default profile marked; profiles with no installed harness are named.
--all adds everything: the files consulted, harness availability,
[_defaults].prefer, each value's source, and every harness entry's settings. Env vars are listed by name only, never by value. Outside
a project it shows the global layer alone. Under HRAFNAR_CONFIG_FILE it shows
that file alone: the global config is not read.";

#[derive(Parser)]
#[command(
    name = "hrafnar",
    about = "Send a prompt to a fresh AI session on one of several harnesses",
    version = crate::SOURCE_VERSION,
    override_usage = "echo <instructions> | hrafnar [OPTIONS]\n       hrafnar <COMMAND>",
    after_help = AFTER_HELP.as_str()
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Act on another project: a name registered under [_hosts.<host>.projects]
    /// in the global config, or a path spelled as one (/..., ./..., ../..., ~/...)
    #[arg(short = 'C', long = "project", global = true, value_name = "PROJECT")]
    pub project: Option<String>,

    /// Run this command on HOST instead, over ssh: an independent submission
    /// that HOST runs, records and owns, with -C and the directory resolved
    /// there. The same hrafnar build must be installed there. HOST naming
    /// this host runs the command here, as if -H were absent (`hrafnar man
    /// remote`)
    #[arg(short = 'H', long = "host", global = true, value_name = "HOST")]
    pub host: Option<String>,

    /// Name this launch (a run or a message) for `hrafnar sessions --launch`:
    /// letters, digits, `-` and `_`, never used before on this host. Without it
    /// hrafnar mints one and prints `launch: <ID>` first on stderr
    #[arg(long, global = true, value_name = "ID")]
    pub launch_id: Option<String>,

    /// Tag this launch (a run or a message): KEY=VALUE, repeatable, e.g.
    /// --label item=BUG-717 --label role=implementer. Recorded on its rows;
    /// `hrafnar sessions --label` and `--usage --by label:KEY` select and
    /// group by it (`hrafnar man usage`), and `hrafnar ps --label` selects
    /// the live launches given it
    #[arg(long = "label", global = true, value_name = "KEY=VALUE")]
    pub labels: Vec<String>,

    /// Stop this run or message by itself N seconds after it was started,
    /// waits for stdin and for other launches included: its turn is ended and
    /// recorded as `hrafnar interrupt` would, and it exits 7, or 3 when it
    /// cannot confirm that everything it started is over (`hrafnar man
    /// deadline`)
    #[arg(
        long,
        global = true,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub deadline_secs: Option<u32>,

    #[command(flatten)]
    pub run: RunArgs,
}

#[derive(clap::Args)]
#[group(multiple = true)]
pub struct RunArgs {
    /// Archetype to prime with. "bare" selects an unprimed run even when absent
    /// from config. Omit to send stdin unchanged.
    #[arg(short = 'a', long, value_name = "NAME")]
    pub archetype: Option<String>,

    /// Profile to run: [profiles.<name>], one entry per harness with its
    /// model/effort/sandbox/env. Overrides [_defaults].profile; an omitted
    /// sandbox's meaning depends on the harness (see --help)
    #[arg(short = 'p', long, value_name = "NAME")]
    pub profile: Option<String>,

    /// Which of the profile's harnesses to run on. Without it: the first in
    /// [_defaults].prefer that the profile defines and is installed, else its
    /// only installed one
    #[arg(long, value_name = "HARNESS")]
    pub harness: Option<crate::harness::Harness>,

    /// Hold the host's launch lock for N seconds after this run launches,
    /// instead of 30: the gap before the next queued launch, not this run's
    /// own wait. 0 lets the next one go at once. A run that ends sooner
    /// releases it then
    #[arg(long, value_name = "N")]
    pub launch_spacing_secs: Option<u32>,

    /// Print the assembled prompt instead of sending it
    #[arg(long)]
    pub dry_run: bool,
}

// Keep field access convenient while Clap owns the run-argument membership.
impl std::ops::Deref for Cli {
    type Target = RunArgs;
    fn deref(&self) -> &RunArgs {
        &self.run
    }
}

/// The command line as `parse_checked` settled it.
static ARGS: std::sync::OnceLock<Vec<std::ffi::OsString>> = std::sync::OnceLock::new();

/// The command line this process acts on, program name first: the real one,
/// less a `-H` that named this host. Before `parse_checked`, the real one.
pub fn args() -> Vec<std::ffi::OsString> {
    ARGS.get()
        .cloned()
        .unwrap_or_else(|| std::env::args_os().collect())
}

/// The command's arguments, without the program name, less the `-H` they
/// carry, which must occur exactly once before any `--`. The value of an
/// option that takes one is never read as `-H`.
pub fn strip_host(args: impl Iterator<Item = std::ffi::OsString>) -> anyhow::Result<Vec<String>> {
    const VALUED: &[&str] = &[
        "-C",
        "--project",
        "--launch-id",
        "--label",
        "--deadline-secs",
        "-a",
        "--archetype",
        "-p",
        "--profile",
        "--harness",
        "--launch-spacing-secs",
    ];
    let args: Vec<String> = args
        .map(|a| {
            a.into_string()
                .map_err(|raw| anyhow::anyhow!("argument {} is not UTF-8", raw.to_string_lossy()))
        })
        .collect::<anyhow::Result<_>>()?;
    let mut out = Vec::with_capacity(args.len());
    let mut found = 0;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            out.extend_from_slice(&args[i..]);
            break;
        }
        if arg == "-H" || arg == "--host" {
            found += 1;
            i += 2;
            continue;
        }
        if arg.starts_with("--host=") || (arg.starts_with("-H") && arg.len() > 2) {
            found += 1;
            i += 1;
            continue;
        }
        out.push(arg.clone());
        if VALUED.contains(&arg.as_str())
            && let Some(value) = args.get(i + 1)
        {
            out.push(value.clone());
            i += 1;
        }
        i += 1;
    }
    if found != 1 {
        anyhow::bail!("-H is given {found} times; give it once");
    }
    Ok(out)
}

impl Cli {
    /// Parse the real command line, exiting with clap's diagnostic on error.
    ///
    /// `-H` naming this host (`Host::selects_this`) is dropped here, from the
    /// parse and from the argv `args` hands on, so the command runs exactly
    /// as if it had been typed without it: a relayed nested call, the bare
    /// invocation check and every `-H` restriction see no `-H`.
    pub fn parse_checked() -> Self {
        let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
        let mut cli = match Self::try_parse_checked(argv.clone()) {
            Ok(cli) => cli,
            Err(e) => crate::out::exit_with_clap(&e),
        };
        let mut effective = argv;
        if cli
            .host
            .as_deref()
            .is_some_and(crate::host::Host::selects_this)
        {
            let folded = strip_host(effective.iter().skip(1).cloned())
                .map_err(|e| e.to_string())
                .and_then(|rest| {
                    let mut argv: Vec<std::ffi::OsString> = effective[..1].to_vec();
                    argv.extend(rest.into_iter().map(std::ffi::OsString::from));
                    // Parsed again, so what runs is what clap reads from the
                    // argv handed on, never the scanner's guess at it.
                    let again = Self::try_parse_checked(argv.clone()).map_err(|e| e.to_string())?;
                    if again.host.is_some() {
                        return Err("-H was not where hrafnar looked for it".to_owned());
                    }
                    Ok((again, argv))
                });
            match folded {
                Ok((again, argv)) => {
                    cli = again;
                    effective = argv;
                }
                Err(why) => {
                    errln!("error: -H names this host, but could not be dropped: {why}");
                    std::process::exit(crate::exit::CommandExit::Usage.code());
                }
            }
        }
        let _ = ARGS.set(effective);
        cli
    }

    /// Parse, then refuse run flags beside a subcommand.
    ///
    /// The run flags belong to the run, and clap would otherwise accept them in
    /// front of a subcommand and drop them: `hrafnar --dry-run message <ID>`
    /// parsed, lost the `--dry-run`, and sent the turn for real. clap's own
    /// `args_conflicts_with_subcommands` also rejects the global `-C` flag.
    /// Check explicit presence here so a defaulted run argument never looks
    /// supplied.
    pub fn try_parse_checked<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        use clap::FromArgMatches;
        let mut cmd = Self::command();
        let matches = cmd.try_get_matches_from_mut(args)?;
        if let Some((sub, _)) = matches.subcommand() {
            let run = cmd
                .get_groups()
                .find(|g| g.get_id() == "RunArgs")
                .expect("flattened run arguments have a group");
            let ids: Vec<_> = run.get_args().cloned().collect();
            for id in ids {
                let id = id.as_str();
                if matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine) {
                    let arg = cmd
                        .get_arguments()
                        .find(|a| a.get_id() == id)
                        .expect("group member is an argument");
                    let shown = if let Some(short) = arg.get_short() {
                        format!("-{short}")
                    } else if let Some(long) = arg.get_long() {
                        format!("--{long}")
                    } else {
                        "a positional archetype".to_string()
                    };
                    return Err(cmd.error(
                        clap::error::ErrorKind::ArgumentConflict,
                        format!("{shown} belongs to a run and cannot be used with `hrafnar {sub}`"),
                    ));
                }
            }
        }
        Self::from_arg_matches(&matches).map_err(|e| e.format(&mut cmd))
    }

    /// For a bare `hrafnar`, which exits `Usage` whatever happens to the text,
    /// so a failed write has no status to change. clap writes it, to keep its
    /// choice of colour.
    pub fn print_help() {
        let mut cmd = Self::command();
        let _ = cmd.print_help();
    }
}

#[derive(Subcommand)]
pub enum Command {
    #[command(about = MESSAGE_ABOUT.as_str(), after_help = MESSAGE_AFTER_HELP.as_str())]
    Message {
        /// Session ID, as printed above the earlier run's response
        #[arg(value_name = "ID", required_unless_present = "launch")]
        id: Option<String>,

        /// Address the message to a launch instead of a session: only a run
        /// of that launch takes it, and this command never continues a
        /// session itself. Exit 4 or 5 when it is not delivered, 6 when the
        /// launch has no run to take it yet
        #[arg(long, value_name = "LAUNCH", conflicts_with_all = ["id", "cold"])]
        launch: Option<String>,

        /// Print what would be sent instead of sending it (interrupts nothing)
        #[arg(long)]
        dry_run: bool,

        /// Continue the session even past its continuation limit, or when
        /// its cache window cannot be established; its history is then
        /// likely reprocessed at the uncached rate
        #[arg(long)]
        cold: bool,

        /// Only hand the message to the run in flight: where no run takes
        /// it, exit 4 (or 5 when its turn was interrupted) instead of
        /// continuing the session from this command
        #[arg(long, conflicts_with = "cold")]
        no_continue: bool,
    },

    #[command(about = INTERRUPT_ABOUT.as_str(), after_help = INTERRUPT_AFTER_HELP.as_str())]
    Interrupt {
        /// Session ID of the run, as listed by `hrafnar sessions`
        #[arg(value_name = "ID")]
        id: String,
    },

    /// List the archetypes and runnable profiles; --all for the whole config
    #[command(visible_alias = "ls", after_help = LIST_AFTER_HELP)]
    List {
        /// List the projects registered for -C on this host instead
        #[arg(long, conflicts_with = "all")]
        projects: bool,

        /// Show the whole resolved configuration, every value with its source
        #[arg(long)]
        all: bool,

        /// Print one JSON object instead: the harnesses with their version
        /// checks, the archetypes, the profiles and the registered projects
        /// (`hrafnar man versions`). Takes neither --all nor --projects
        #[arg(long, conflicts_with_all = ["all", "projects"])]
        json: bool,
    },

    /// List recent sessions, or show one session's artifacts by ID
    Sessions {
        /// Session ID to show artifacts for (transcript, digest, response,
        /// parent and nested runs), or the run ID of one invocation. Omit to
        /// list recent sessions.
        #[arg(value_name = "ID")]
        id: Option<String>,

        /// Show one invocation by its run ID: the node a nested run's parent
        /// names, including attempts that never got a session
        #[arg(long, value_name = "RUN_ID", conflicts_with_all = ["id", "all"])]
        run: Option<String>,

        /// Show one launch: every invocation it made, what became of each,
        /// and the launches they relayed, recursively
        #[arg(long, value_name = "LAUNCH_ID", conflicts_with_all = ["id", "all", "run"])]
        launch: Option<String>,

        /// Print the session, run, launch or usage report as one JSON object
        /// instead of text. Without an ID: every recorded invocation the
        /// listing selects, oldest first (`hrafnar man tree`)
        #[arg(long)]
        json: bool,

        // Help in USAGE_HELP, rendered so the harness list comes from
        // `Harness::accounts_usage`.
        #[arg(long, conflicts_with_all = ["id", "run", "launch"], help = USAGE_HELP.as_str())]
        usage: bool,

        /// With --usage, only invocations that completed within this window:
        /// a number and a unit, d, h, m or s (7d, 12h)
        #[arg(long, value_name = "DURATION", requires = "usage")]
        since: Option<String>,

        /// With --usage, group by `profile` (the default) or by a label's
        /// value, `label:KEY`
        #[arg(long, value_name = "GROUP", requires = "usage")]
        by: Option<String>,

        /// List, or with --usage count, only invocations launched from inside
        /// this Claude Code session (CLAUDE_CODE_SESSION_ID), nested runs
        /// included. --label KEY=VALUE selects by label the same way
        #[arg(long, value_name = "ID", conflicts_with_all = ["id", "run", "launch"])]
        claude_session: Option<String>,

        /// List sessions across all projects, not just the current one
        #[arg(long, conflicts_with = "id")]
        all: bool,

        /// Maximum number of sessions to list, most recent first (default 20);
        /// with --json, of invocations, keeping the most recent (default all)
        #[arg(long)]
        limit: Option<usize>,
    },

    /// Print a session's transcript as decoded entries: what each side said,
    /// each tool call and result, and the run each entry belongs to
    #[command(after_help = TRANSCRIPT_AFTER_HELP.as_str())]
    Transcript {
        /// Session ID: one hrafnar recorded on a harness whose transcripts are
        /// served (see below), or a claude session hrafnar did not start
        #[arg(value_name = "ID")]
        id: String,

        /// Print one JSON object instead of text
        #[arg(long)]
        json: bool,

        /// With --json, print the transcript as it is now, then keep watching:
        /// each change is one object per line, holding only the entries that
        /// are new or changed. With --expect, start from what that page showed
        #[arg(long, requires = "json", conflicts_with_all = ["from", "limit", "agents"])]
        watch: bool,

        /// Start at this entry number
        #[arg(long, value_name = "N", default_value = "0")]
        from: usize,

        /// Print at most this many entries
        #[arg(long, value_name = "N")]
        limit: Option<usize>,

        /// Continue a paged read: the `continuation` the previous page printed.
        /// The read is then held to the same bytes, and refused if they changed
        /// or the token is from another session or stream
        #[arg(long, value_name = "TOKEN")]
        expect: Option<String>,

        /// Read the claude subagent stream AGENT instead of the main one;
        /// `--agents` lists them
        #[arg(long, value_name = "AGENT")]
        agent: Option<String>,

        /// List the session's claude subagent streams: each agent id, the
        /// tool call recorded as starting it, and the stream seen holding it
        #[arg(long, conflicts_with_all = ["agent", "from", "limit", "expect"])]
        agents: bool,
    },

    /// List what is running on this host now, across projects: every run and
    /// message still going, with its session, turn state, project, harness,
    /// profile, launch and labels
    #[command(after_help = PS_AFTER_HELP)]
    Ps {
        /// Print the listing as JSON (`hrafnar man ps`)
        #[arg(long)]
        json: bool,

        /// With --json, print the current snapshot and each observed change
        /// as one complete object per line. Keep watching even when empty.
        /// Brief states between samples can be missed.
        #[arg(long, requires = "json")]
        watch: bool,

        /// List only launches made from inside this Claude Code session
        /// (CLAUDE_CODE_SESSION_ID), nested ones included
        #[arg(long, value_name = "ID")]
        claude_session: Option<String>,
    },

    /// Finish the current hrafnar launch after this Claude Code tool batch.
    /// Run as `hrafnar finish` inside a brokered tool call. Without the
    /// finish hook it fails and leaves the launch open to messages. A successful
    /// reservation closes the launch to messages. A message that already
    /// committed its interrupt can win instead.
    Finish,

    /// List recent forensic bundles written for suspicious codex runs
    Incidents {
        /// Maximum number of incidents to list (most recent first)
        #[arg(long, default_value = "20")]
        limit: usize,
    },

    /// Create a starter .hrafnar.toml in the current directory, or the -C one
    Init,

    /// Print a bundled topic with more depth than this help; no topic lists them
    Man {
        /// Topic name, as listed by `hrafnar man`
        #[arg(value_name = "TOPIC")]
        topic: Option<String>,
    },

    /// Run as a Claude Code hook, reading its event from stdin: records which
    /// agent sent each launch a Bash call names by --launch-id. Prints
    /// nothing and never blocks the call (`hrafnar man launches`)
    Hook {
        #[arg(value_enum, value_name = "EVENT")]
        event: HookEvent,

        /// Set by hrafnar on the hook it registers in a claude worker: the
        /// invocation the worker belongs to
        #[arg(long, value_name = "RUN_ID", hide = true, requires = "data")]
        run: Option<String>,

        /// Set with --run: the data directory that invocation records into
        #[arg(long, value_name = "DIR", hide = true, requires = "run")]
        data: Option<std::path::PathBuf>,
    },
}

/// The hook events `hrafnar hook` handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum HookEvent {
    /// Claude Code's `PreToolUse`, registered for the Bash tool.
    ClaudePretooluse,
    /// Claude Code's `PostToolBatch` for a worker that requests finish.
    ClaudePosttoolbatch,
}

/// Selection chooses launch policy; assertion checks a recorded session's
/// project. Neither is meaningful for a host-wide command. A narrowed one is
/// host-wide until `-C` is given, so it never needs the current directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectScope {
    Selected,
    Asserted,
    Narrowed,
    Unscoped(&'static str),
}

impl Command {
    pub(crate) fn project_scope(&self) -> ProjectScope {
        match self {
            Self::Message { .. } => ProjectScope::Asserted,
            Self::Sessions { id: Some(_), .. } | Self::Sessions { run: Some(_), .. } => {
                ProjectScope::Asserted
            }
            Self::Sessions {
                launch: Some(_), ..
            } => ProjectScope::Unscoped("hrafnar sessions --launch"),
            Self::Sessions {
                id: None,
                all: true,
                ..
            } => ProjectScope::Unscoped("hrafnar sessions --all"),
            Self::Sessions {
                id: None,
                all: false,
                ..
            }
            | Self::Init
            | Self::List { .. } => ProjectScope::Selected,
            // The session names its own project, as for `sessions ID`.
            Self::Transcript { .. } => ProjectScope::Asserted,
            Self::Interrupt { .. } => ProjectScope::Unscoped("hrafnar interrupt"),
            Self::Incidents { .. } => ProjectScope::Unscoped("hrafnar incidents"),
            Self::Ps { .. } => ProjectScope::Narrowed,
            Self::Man { .. } => ProjectScope::Unscoped("hrafnar man"),
            Self::Finish => ProjectScope::Unscoped("hrafnar finish"),
            Self::Hook { .. } => ProjectScope::Unscoped("hrafnar hook"),
        }
    }
}

impl Cli {
    pub(crate) fn project_scope(&self) -> ProjectScope {
        match &self.command {
            Some(command) => command.project_scope(),
            None => ProjectScope::Selected,
        }
    }
}

// These are presentation representatives, not an independent refusal list.
// Scope owns whether each representation refuses -C and the diagnostic name.
fn project_refusals() -> String {
    [
        Command::Interrupt { id: String::new() },
        Command::Incidents { limit: 20 },
        Command::Man { topic: None },
        Command::Finish,
        Command::Hook {
            event: HookEvent::ClaudePretooluse,
            run: None,
            data: None,
        },
        Command::Sessions {
            id: None,
            run: None,
            launch: None,
            json: false,
            all: true,
            limit: None,
            usage: false,
            since: None,
            by: None,
            claude_session: None,
        },
        Command::Sessions {
            id: None,
            run: None,
            launch: Some(String::new()),
            json: false,
            all: false,
            limit: None,
            usage: false,
            since: None,
            by: None,
            claude_session: None,
        },
    ]
    .iter()
    .filter_map(|command| match command.project_scope() {
        ProjectScope::Unscoped(name) => Some(format!("`{name}`")),
        ProjectScope::Selected | ProjectScope::Asserted | ProjectScope::Narrowed => None,
    })
    .collect::<Vec<_>>()
    .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_checked(std::iter::once("hrafnar").chain(args.iter().copied()))
    }

    fn parsed(args: &[&str]) -> Cli {
        match parse(args) {
            Ok(cli) => cli,
            Err(e) => panic!("{args:?} should parse: {e}"),
        }
    }

    #[test]
    fn the_command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    /// `--version` names the source identity, which is how two hosts tell
    /// whether they run the same build.
    #[test]
    fn version_names_the_source_identity() {
        let Err(shown) = parse(&["--version"]) else {
            panic!("--version prints and exits");
        };
        assert_eq!(shown.kind(), clap::error::ErrorKind::DisplayVersion);
        let text = shown.to_string();
        assert!(text.contains(crate::SOURCE_ID), "{text}");
        assert_eq!(crate::SOURCE_ID.len(), 32, "{}", crate::SOURCE_ID);
    }

    #[test]
    fn help_names_harnesses_from_the_table() {
        // Every marker is filled: an unknown one would print literally.
        for help in [
            &*AFTER_HELP,
            &*MESSAGE_AFTER_HELP,
            &*INTERRUPT_AFTER_HELP,
            &*MESSAGE_ABOUT,
            &*INTERRUPT_ABOUT,
            &*TRANSCRIPT_AFTER_HELP,
            &*USAGE_HELP,
        ] {
            assert!(!help.contains("{"), "unfilled marker in {help:?}");
        }
        let top = AFTER_HELP.replace('\n', " ");
        assert!(
            top.contains("before a codex or grok run may modify"),
            "{top}"
        );
        assert!(USAGE_HELP.contains("recorded claude and codex invocations"));
        let transcript = TRANSCRIPT_AFTER_HELP.replace('\n', " ");
        assert!(
            transcript.contains(
                "Sessions of claude, codex and agy are served; a grok or maki session is refused"
            ),
            "{transcript}"
        );
        let message = MESSAGE_AFTER_HELP.replace('\n', " ");
        for p in crate::harness::Harness::all() {
            let mins = p.stale_cutoff().as_secs() / 60;
            assert!(
                message.contains(&format!("{mins} minutes ago (")),
                "message help should state {p}'s cutoff"
            );
        }
        assert!(
            message.contains(&crate::harness::Harness::stale_cutoff_prose()),
            "{message}"
        );
        // The command limit a nested call runs under is in the top-level
        // help, from the constant that sets it.
        let top = AFTER_HELP.replace('\n', " ");
        assert!(
            top.contains(&crate::harness::Harness::command_limit_prose()),
            "{top}"
        );
    }

    #[test]
    fn a_run_takes_its_archetype_and_profile_as_flags() {
        let cli = parsed(&["-a", "security", "-p", "deep", "--dry-run"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.archetype.as_deref(), Some("security"));
        assert_eq!(cli.profile.as_deref(), Some("deep"));
        assert!(cli.dry_run);
    }

    #[test]
    fn a_plain_run_needs_no_arguments_at_all() {
        let cli = parsed(&[]);
        assert!(cli.command.is_none());
        assert!(cli.archetype.is_none());
    }

    #[test]
    fn message_takes_its_own_dry_run() {
        match parsed(&["message", "abc", "--dry-run"]).command {
            Some(Command::Message {
                id,
                launch,
                dry_run,
                cold,
                no_continue,
            }) => {
                assert_eq!(id.as_deref(), Some("abc"));
                assert!(launch.is_none());
                assert!(dry_run);
                assert!(!cold);
                assert!(!no_continue);
            }
            _ => panic!("expected message"),
        }
    }

    #[test]
    fn message_takes_no_continue_but_not_beside_cold() {
        match parsed(&["message", "abc", "--no-continue"]).command {
            Some(Command::Message { no_continue, .. }) => assert!(no_continue),
            _ => panic!("expected message"),
        }
        // --cold only gates a turn this command starts itself, which
        // --no-continue never does.
        assert!(
            Cli::try_parse_checked(["hrafnar", "message", "abc", "--no-continue", "--cold"])
                .is_err()
        );
    }

    #[test]
    fn message_takes_a_launch_instead_of_a_session() {
        match parsed(&["message", "--launch", "job-1"]).command {
            Some(Command::Message { id, launch, .. }) => {
                assert!(id.is_none());
                assert_eq!(launch.as_deref(), Some("job-1"));
            }
            _ => panic!("expected message"),
        }
        // One address, never both, never neither; and never --cold, which
        // only gates a turn this command starts itself.
        for args in [
            &["hrafnar", "message", "abc", "--launch", "job-1"][..],
            &["hrafnar", "message"][..],
            &["hrafnar", "message", "--launch", "job-1", "--cold"][..],
        ] {
            assert!(Cli::try_parse_checked(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn message_takes_cold() {
        match parsed(&["message", "abc", "--cold"]).command {
            Some(Command::Message { cold, dry_run, .. }) => {
                assert!(cold);
                assert!(!dry_run);
            }
            _ => panic!("expected message"),
        }
    }

    #[test]
    fn run_flags_in_front_of_a_subcommand_are_refused() {
        // Accepting them meant dropping them: `--dry-run message <ID>` parsed,
        // the subcommand never saw the flag, and a real turn was sent.
        for args in [
            &["--dry-run", "message", "abc"][..],
            &["-p", "deep", "message", "abc"],
            &["-a", "bugs", "message", "abc"],
            &["--harness", "codex", "message", "abc"],
            &["--harness", "claude", "list"],
            &["--launch-spacing-secs", "0", "message", "abc"],
        ] {
            assert!(parse(args).is_err(), "{args:?} should be refused");
        }
    }

    #[test]
    fn a_run_takes_a_harness_by_name() {
        let cli = parsed(&["-p", "review", "--harness", "claude"]);
        assert_eq!(cli.harness, Some(crate::harness::Harness::Claude));
        assert!(parsed(&[]).harness.is_none());
        assert!(parse(&["--harness", "gpt"]).is_err());
    }

    #[test]
    fn list_takes_its_view_and_an_alias() {
        for name in ["list", "ls"] {
            assert!(matches!(
                parsed(&[name]).command,
                Some(Command::List {
                    projects: false,
                    all: false,
                    json: false
                })
            ));
        }
        assert!(matches!(
            parsed(&["list", "--json"]).command,
            Some(Command::List { json: true, .. })
        ));
        for other in ["--all", "--projects"] {
            assert!(parse(&["list", "--json", other]).is_err(), "{other}");
        }
        assert!(matches!(
            parsed(&["list", "--all"]).command,
            Some(Command::List { all: true, .. })
        ));
        assert!(matches!(
            parsed(&["ls", "--projects"]).command,
            Some(Command::List { projects: true, .. })
        ));
        assert!(parse(&["list", "--all", "--projects"]).is_err());
    }

    #[test]
    fn a_subcommand_keeps_its_own_dry_run() {
        assert!(parse(&["message", "abc", "--dry-run"]).is_ok());
    }

    #[test]
    fn project_goes_before_or_after_a_subcommand() {
        for args in [&["-C", "bz", "list"][..], &["list", "-C", "bz"]] {
            let cli = parsed(args);
            assert!(
                matches!(cli.command, Some(Command::List { .. })),
                "{args:?}"
            );
            assert_eq!(cli.project.as_deref(), Some("bz"), "{args:?}");
        }
        let cli = parsed(&["--project", "bz", "-a", "bugs"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.project.as_deref(), Some("bz"));
    }

    #[test]
    fn interrupt_takes_a_session_id() {
        match parsed(&["interrupt", "abc"]).command {
            Some(Command::Interrupt { id }) => assert_eq!(id, "abc"),
            _ => panic!("expected interrupt"),
        }
        assert!(parse(&["interrupt"]).is_err(), "the id is required");
    }

    #[test]
    fn project_scope_follows_the_effective_invocation_and_help() {
        let cases: &[(&[&str], ProjectScope)] = &[
            (&[], ProjectScope::Selected),
            (&["init"], ProjectScope::Selected),
            (&["sessions"], ProjectScope::Selected),
            (&["sessions", "s"], ProjectScope::Asserted),
            (&["message", "s"], ProjectScope::Asserted),
            (
                &["sessions", "--all"],
                ProjectScope::Unscoped("hrafnar sessions --all"),
            ),
            (
                &["interrupt", "s"],
                ProjectScope::Unscoped("hrafnar interrupt"),
            ),
            (&["incidents"], ProjectScope::Unscoped("hrafnar incidents")),
            (&["ps"], ProjectScope::Narrowed),
            (&["man"], ProjectScope::Unscoped("hrafnar man")),
        ];
        for (args, expected) in cases {
            assert_eq!(parsed(args).project_scope(), *expected, "{args:?}");
            if let ProjectScope::Unscoped(name) = expected {
                assert!(AFTER_HELP.contains(&format!("`{name}`")), "{name}");
            }
        }
        // Exercise every actual command too, so a newly unscoped verb cannot
        // be omitted from the help representatives unnoticed.
        let mut command = Cli::command();
        command.build();
        for sub in command
            .get_subcommands()
            .filter(|sub| sub.get_name() != "help")
        {
            let mut args = vec![sub.get_name().to_owned()];
            // Any value for a free positional; a closed set's first value.
            args.extend(
                sub.get_arguments()
                    .filter(|arg| arg.is_positional() && arg.is_required_set())
                    .map(|arg| {
                        arg.get_possible_values()
                            .first()
                            .map_or_else(|| "s".to_owned(), |v| v.get_name().to_owned())
                    }),
            );
            // A positional required only without some flag (`message ID`,
            // or `--launch`) is not `is_required_set`: given a value too.
            if parse(&args.iter().map(String::as_str).collect::<Vec<_>>()).is_err() {
                args.push("s".to_owned());
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            if let ProjectScope::Unscoped(name) = parsed(&args).project_scope() {
                assert!(AFTER_HELP.contains(&format!("`{name}`")), "{name}");
            }
        }
    }

    #[test]
    fn man_takes_one_topic_at_most() {
        assert!(parse(&["man"]).is_ok());
        assert!(parse(&["man", "sandbox"]).is_ok());
        assert!(parse(&["man", "sandbox", "inheritance"]).is_err());
    }

    #[test]
    fn a_subcommand_name_is_the_subcommand() {
        assert!(matches!(
            parsed(&["sessions", "--all"]).command,
            Some(Command::Sessions { all: true, .. })
        ));
    }
}
