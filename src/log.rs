//! The app's log: `afterhours.log` in the data root, kept under 5 MB with one older file beside
//! it, and the console as well in debug builds. Nobody sees what the app prints, so a panic goes
//! there, too.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

/// A log that would get longer starts a new file.
const MOST: u64 = 5 << 20;

/// Logs from now on. Only the app that has the data root may call it: another one would move the
/// file away under it.
pub fn start(path: &Path) -> anyhow::Result<()> {
    let file = LogFile::open(path, MOST)
        .with_context(|| format!("cannot write the log {}", path.display()))?;
    let console = cfg!(debug_assertions).then(|| fmt::layer().with_writer(io::stderr));
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(fmt::layer().with_ansi(false).with_writer(Mutex::new(file)))
        .with(console)
        .try_init()
        .context("something else logs already")?;
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        tracing::error!("{panic}");
        before(panic);
    }));
    Ok(())
}

/// A file that starts anew before it gets longer than `most` bytes.
struct LogFile {
    path: PathBuf,
    file: File,
    size: u64,
    most: u64,
}

impl LogFile {
    fn open(path: &Path, most: u64) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            path: path.to_owned(),
            size: file.metadata()?.len(),
            file,
            most,
        })
    }

    /// Puts the file aside, over the one before it, and starts a new one.
    fn turn(&mut self) -> io::Result<()> {
        fs::rename(&self.path, self.path.with_extension("old.log"))?;
        *self = Self::open(&self.path, self.most)?;
        Ok(())
    }
}

impl io::Write for LogFile {
    /// Each call is a whole line of the log.
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let length = line.len() as u64;
        if self.size > 0 && self.size + length > self.most && self.turn().is_err() {
            // Another program holds one of the two files. The log goes on in this one, and it is
            // tried again a good while later.
            self.size = self.most / 2;
        }
        let written = self.file.write(line)?;
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn the_log_and_the_one_before_it_stay_small() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("afterhours.log");
        fs::write(&path, "from the last start\n").unwrap();
        let mut log = LogFile::open(&path, 40).unwrap();
        for number in 0..5 {
            log.write_all(format!("this is line {number}\n").as_bytes())
                .unwrap();
        }
        let old = fs::read_to_string(dir.path().join("afterhours.old.log")).unwrap();
        assert_eq!(old, "this is line 1\nthis is line 2\n");
        let new = fs::read_to_string(&path).unwrap();
        assert_eq!(new, "this is line 3\nthis is line 4\n");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_log_that_cannot_be_put_aside_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("afterhours.log");
        fs::create_dir(path.with_extension("old.log")).unwrap();
        let mut log = LogFile::open(&path, 20).unwrap();
        for number in 0..3 {
            log.write_all(format!("this is line {number}\n").as_bytes())
                .unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);
    }
}
