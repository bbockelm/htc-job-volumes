//! Whether everything the job did reached Ceph, for whoever started us.
//!
//! The report file stays empty while there is nothing to tell, so a broker that
//! dies says as much. It ends as "ok", or as the first thing that went wrong.

use std::fs::{File, OpenOptions};
use std::io::{Error, Write};
use std::path::Path;
use std::sync::Mutex;

struct Outcome {
    report: Option<File>,
    failed: bool,
}

static OUTCOME: Mutex<Outcome> = Mutex::new(Outcome { report: None, failed: false });

/// Must run before the broker loses the right to open files for writing.
pub fn report_to(path: &Path) -> Result<(), Error> {
    OUTCOME.lock().unwrap().report = Some(OpenOptions::new().write(true).open(path)?);
    Ok(())
}

impl Outcome {
    fn tell(&mut self, text: &str) {
        if let Some(mut file) = self.report.take() {
            // In one piece, for a reader that does not wait for us to exit.
            if let Err(e) = file.write_all(format!("{text}\n").as_bytes()) {
                eprintln!("cephfs-broker: cannot report: {e}");
            }
        }
    }
}

/// The job may have wrong or missing data without knowing.
pub fn failed(why: &str) {
    let mut outcome = OUTCOME.lock().unwrap();
    if !outcome.failed {
        eprintln!("cephfs-broker: the job's results cannot be trusted: {why}");
        outcome.failed = true;
        outcome.tell(why);
    }
}

/// Everything is in Ceph.
pub fn finished() {
    let mut outcome = OUTCOME.lock().unwrap();
    if !outcome.failed {
        outcome.tell("ok");
    }
}

/// Judge an error on its way to the job. `unseen` says that no program is sure
/// to get it: when a process exits, for example, the kernel closes its files
/// and ignores the result.
pub fn judge(e: &Error, unseen: bool) {
    let errno = e.raw_os_error().unwrap_or(libc::EIO);
    // Never the job's own doing, and seldom handled well.
    let broken = matches!(
        errno,
        libc::EIO | libc::ENOTCONN | libc::ESHUTDOWN | libc::ETIMEDOUT | libc::ENFILE | libc::ENOMEM
    );
    if broken {
        failed(&format!("an operation failed: {e}"));
    } else if unseen && errno != libc::EBADF {
        failed(&format!("data was not written: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn some_errors_are_the_jobs_own() {
        let judged = |errno, unseen| {
            *OUTCOME.lock().unwrap() = Outcome { report: None, failed: false };
            judge(&Error::from_raw_os_error(errno), unseen);
            OUTCOME.lock().unwrap().failed
        };
        for errno in [libc::ENOENT, libc::EACCES, libc::ENOSPC, libc::EDQUOT, libc::EROFS] {
            assert!(!judged(errno, false), "{errno}");
        }
        for errno in [libc::ENOSPC, libc::EDQUOT, libc::EPERM] {
            assert!(judged(errno, true), "{errno}");
        }
        for errno in [libc::EIO, libc::ESHUTDOWN, libc::ENFILE] {
            assert!(judged(errno, false), "{errno}");
        }
    }
}
