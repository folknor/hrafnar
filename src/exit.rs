//! The exit statuses `hrafnar` itself ends with: the command's contract with
//! the scripts and agents that launch it (see `hrafnar --help`). One type, so
//! the codes are stated once and a whole command's status can be asserted on.

use crate::supervisor::{StopCause, Stopped};

/// How a `hrafnar` command ended. `app::run` returns it, having reported any
/// error the command ended on, and `main` exits with it. The other exit sites
/// are in `supervisor`. A signalled launch has only the signal supervisor: it
/// ends the process from its own task once every turn
/// it could end has been recorded and the command has had its say, because
/// routing it through `main` would mean dropping the run's future, running
/// the in-flight leases' and keepers' destructors in the middle of a teardown.
/// A command still not settled `timings::DEADLINE_SETTLE` after its deadline
/// is ended by the deadline's task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandExit {
    Success,
    /// The run failed: no turn, no answer, or an answer `hrafnar`
    /// could not verify. Also any error before or instead of a run.
    Failed,
    /// Asked to do nothing it could do: a bare `hrafnar` with nothing on stdin
    /// gets the help text, as a usage error does.
    Usage,
    /// Something a run started was left running, or its teardown could not be
    /// confirmed. Outranks `Failed`: processes that may still be changing the
    /// tree are checked before anything is retried.
    LeftRunning,
    /// No run took the message and nothing
    /// was sent, and no turn it targeted was recorded as interrupted. Says
    /// nothing about whether the session may be advanced.
    NotDelivered,
    /// `hrafnar message --no-continue`: the run in flight was interrupted
    /// for the message, its turn was recorded as interrupted, and it did not
    /// take the message, so the turn is lost and nothing was sent.
    InterruptedNotDelivered,
    /// `hrafnar message --launch`: no run of that launch could be reached
    /// now and nothing was sent; it may have one later. Also an id with no
    /// launch recorded yet, which cannot be told from one about to be.
    NotYet,
    /// The command's own `--deadline-secs` ended it before it had a result,
    /// and everything it started is confirmed over: a command that cannot
    /// confirm that exits `LeftRunning`.
    DeadlinePassed,
    /// The provider refused the run's sign-in, as the harness itself
    /// classified it: it needs a different or renewed one.
    AuthRefused,
    /// The provider refused the run on usage or plan limits, as the harness
    /// itself classified it. Not a promise that waiting helps: some limits
    /// never reset.
    QuotaRefused,
    /// A panic unwound out of `main`.
    Panicked,
    /// `hrafnar` was stopped by this signal: 128 plus its number.
    Signalled(i32),
    /// A relayed failure above the shell's signal range, such as exit 255.
    RelayedFailure(i32),
}

impl CommandExit {
    pub fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Failed => 1,
            Self::Usage => 2,
            Self::LeftRunning => 3,
            Self::NotDelivered => 4,
            Self::InterruptedNotDelivered => 5,
            Self::NotYet => 6,
            Self::DeadlinePassed => 7,
            Self::AuthRefused => 8,
            Self::QuotaRefused => 9,
            Self::Panicked => 101,
            Self::Signalled(sig) => 128 + sig,
            Self::RelayedFailure(code) => code,
        }
    }

    /// The status a code stands for, for a nested `hrafnar` ending with the
    /// status of the run the broker made for it. A code this type never
    /// produces reads as `Failed`.
    pub fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Success,
            2 => Self::Usage,
            3 => Self::LeftRunning,
            4 => Self::NotDelivered,
            5 => Self::InterruptedNotDelivered,
            6 => Self::NotYet,
            7 => Self::DeadlinePassed,
            8 => Self::AuthRefused,
            9 => Self::QuotaRefused,
            101 => Self::Panicked,
            129..=255 if code - 128 <= libc::SIGRTMAX() => Self::Signalled(code - 128),
            129..=255 => Self::RelayedFailure(code),
            _ => Self::Failed,
        }
    }

    /// The status of an error, which is a failure unless the command's own
    /// deadline is what ended it.
    pub fn of_error(e: &anyhow::Error) -> Self {
        match e.downcast_ref::<Stopped>().map(Stopped::cause) {
            Some(StopCause::Deadline { .. }) => Self::DeadlinePassed,
            Some(StopCause::Signal | StopCause::CallerLost) | None => Self::Failed,
        }
    }

    /// The status of a finished run or message that would exit with `self`.
    /// Leftovers win: a failed run is retried or resumed, but with its
    /// processes possibly still changing the tree, the first thing to do is
    /// check them, whatever the answers were.
    pub fn unless_left_running(self, left_running: bool) -> Self {
        if left_running {
            Self::LeftRunning
        } else {
            self
        }
    }
}

/// How the error a command ended on is printed: the form
/// `fn main() -> anyhow::Result<()>` prints.
pub fn error_text(e: &anyhow::Error) -> String {
    format!("Error: {e:?}")
}

impl From<CommandExit> for std::process::ExitCode {
    fn from(exit: CommandExit) -> Self {
        // Every code is in 0..=255: signals are below 128.
        Self::from(u8::try_from(exit.code()).unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftovers_outrank_every_result() {
        for exit in [
            CommandExit::Success,
            CommandExit::Failed,
            CommandExit::DeadlinePassed,
            CommandExit::AuthRefused,
            CommandExit::QuotaRefused,
        ] {
            assert_eq!(exit.unless_left_running(false), exit);
            assert_eq!(exit.unless_left_running(true).code(), 3);
        }
    }

    #[test]
    fn only_an_error_the_deadline_caused_is_the_deadlines() {
        let stopped = |cause| anyhow::Error::from(Stopped::new(cause, "x".into()));
        let deadline = stopped(StopCause::Deadline { secs: 5 });
        assert_eq!(CommandExit::of_error(&deadline).code(), 7);
        for other in [stopped(StopCause::Signal), anyhow::anyhow!("x")] {
            assert_eq!(CommandExit::of_error(&other), CommandExit::Failed);
        }
    }

    #[test]
    fn a_relayed_code_maps_back_to_its_status() {
        for exit in [
            CommandExit::Success,
            CommandExit::Failed,
            CommandExit::Usage,
            CommandExit::LeftRunning,
            CommandExit::NotDelivered,
            CommandExit::InterruptedNotDelivered,
            CommandExit::NotYet,
            CommandExit::DeadlinePassed,
            CommandExit::AuthRefused,
            CommandExit::QuotaRefused,
            CommandExit::Panicked,
            CommandExit::Signalled(libc::SIGTERM),
        ] {
            assert_eq!(CommandExit::from_code(exit.code()), exit);
        }
        assert_eq!(CommandExit::AuthRefused.code(), 8);
        assert_eq!(CommandExit::QuotaRefused.code(), 9);
        assert_eq!(CommandExit::from_code(77), CommandExit::Failed);
        assert_eq!(CommandExit::from_code(-1), CommandExit::Failed);
    }

    #[test]
    fn relayed_signals_stop_at_the_platform_limit() {
        let max = libc::SIGRTMAX();
        assert_eq!(CommandExit::from_code(128), CommandExit::Failed);
        for signal in [1, max] {
            assert_eq!(
                CommandExit::from_code(128 + signal),
                CommandExit::Signalled(signal)
            );
        }
        for code in [128 + max + 1, 255] {
            let exit = CommandExit::from_code(code);
            assert_eq!(exit, CommandExit::RelayedFailure(code));
            assert_eq!(exit.code(), code);
        }
        assert_eq!(CommandExit::from_code(256), CommandExit::Failed);
    }

    #[test]
    fn signals_use_the_shell_encoding() {
        assert_eq!(CommandExit::Signalled(libc::SIGINT).code(), 130);
        assert_eq!(CommandExit::Signalled(libc::SIGTERM).code(), 143);
        assert_eq!(CommandExit::Usage.code(), 2);
    }
}
