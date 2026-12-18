//! The exit statuses `hrafnar` itself ends with: the command's contract with
//! the scripts and agents that launch it (see `hrafnar --help`). One type, so
//! the codes are stated once and a whole command's status can be asserted on.

/// How a `hrafnar` command ended. `app::run` returns it and `main` exits with
/// it; an `Err` from `app::run` is reported and exits `Failed`, as it always
/// has. The signal supervisor is the one other exit site, and the only one a
/// signalled launch has: it ends the process from its own task once every turn
/// it could end has been recorded and the command has had its say, because
/// routing it through `main` would mean dropping the run's future, running
/// the in-flight leases' and keepers' destructors in the middle of a teardown.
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
    /// `hrafnar message --no-continue`: no run took the message and nothing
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
    /// `hrafnar` was stopped by this signal: 128 plus its number.
    Signalled(i32),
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
            Self::Signalled(sig) => 128 + sig,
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
            129..=255 => Self::Signalled(code - 128),
            _ => Self::Failed,
        }
    }

    /// The status of a finished run or message. Leftovers win: a failed run is
    /// retried or resumed, but with its processes possibly still changing the
    /// tree, the first thing to do is check them, whatever the answers were.
    pub fn of_runs(failed: bool, left_running: bool) -> Self {
        if left_running {
            Self::LeftRunning
        } else if failed {
            Self::Failed
        } else {
            Self::Success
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
    fn leftovers_outrank_a_failed_run() {
        assert_eq!(CommandExit::of_runs(false, false), CommandExit::Success);
        assert_eq!(CommandExit::of_runs(true, false).code(), 1);
        assert_eq!(CommandExit::of_runs(false, true).code(), 3);
        assert_eq!(CommandExit::of_runs(true, true).code(), 3);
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
            CommandExit::Signalled(libc::SIGTERM),
        ] {
            assert_eq!(CommandExit::from_code(exit.code()), exit);
        }
        assert_eq!(CommandExit::from_code(77), CommandExit::Failed);
        assert_eq!(CommandExit::from_code(-1), CommandExit::Failed);
    }

    #[test]
    fn signals_use_the_shell_encoding() {
        assert_eq!(CommandExit::Signalled(libc::SIGINT).code(), 130);
        assert_eq!(CommandExit::Signalled(libc::SIGTERM).code(), 143);
        assert_eq!(CommandExit::Usage.code(), 2);
    }
}
