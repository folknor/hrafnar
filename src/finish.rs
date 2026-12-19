//! The cross-process decision shared by tool finish, message signals and
//! mailbox take. Mailbox ownership itself remains under the session lock.

use std::{io, path::PathBuf};

use crate::{data::DataDir, inflight::LaunchLock, sessions::handoff::RunId};

pub(crate) struct Decision {
    _lock: LaunchLock,
    path: PathBuf,
}

impl Decision {
    pub(crate) fn lock(data: &DataDir, run: &RunId) -> io::Result<Self> {
        let dir = data
            .inflight()
            .ok_or_else(|| io::Error::other("no data directory"))?;
        let path = dir.join(format!("{run}.finish-state"));
        let lock = crate::inflight::open_lock(dir.join(format!("{run}.finish-lock")), false)?;
        Ok(Self {
            _lock: lock.expect("blocking flock"),
            path,
        })
    }

    fn state(&self) -> io::Result<Option<String>> {
        match std::fs::read_to_string(&self.path) {
            Ok(state) => Ok(Some(state)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn finished(&self) -> io::Result<bool> {
        Ok(self.state()?.as_deref() == Some("finished"))
    }

    pub(crate) fn begin(&self) -> io::Result<()> {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&self.path)?
            .write_all(b"open")
    }

    pub(crate) fn ended(&self) -> io::Result<()> {
        if !self.finished()? {
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                result => result?,
            }
        }
        Ok(())
    }

    pub(crate) fn commit_signal(&self) -> io::Result<bool> {
        match self.state()?.as_deref() {
            Some("finished") => Ok(false),
            Some("open") => {
                std::fs::write(&self.path, "interrupting")?;
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    pub(crate) fn reserve(
        &self,
        data: &DataDir,
        launch: &crate::launches::LaunchId,
    ) -> anyhow::Result<()> {
        match self.state()?.as_deref() {
            Some("finished") => return Ok(()),
            Some("open") => {}
            _ => anyhow::bail!("this invocation is ending or a message is interrupting it"),
        }
        std::fs::write(&self.path, "finished")?;
        if let Err(e) =
            crate::launches::close_mailbox(data, launch, crate::launches::Declines::Finished)
        {
            std::fs::write(&self.path, "open")?;
            return Err(e.into());
        }
        Ok(())
    }
}

pub(crate) fn finished(data: &DataDir, run: &RunId) -> bool {
    Decision::lock(data, run)
        .and_then(|d| d.finished())
        .unwrap_or(false)
}
