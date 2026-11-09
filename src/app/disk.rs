//! The file system holding the directory on screen: its size and free
//! space, asked of the system on a thread of its own, since asking can
//! take long (a network file system that does not answer) and must hold
//! up neither the engine nor the interface.

use std::io;
use std::os::fd::AsFd;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use crate::errors::strerror;
use crate::sys::{self, FsSpace};
use crate::ui::panel::Disk;

/// How often the file system on screen is asked again: free space changes
/// as files are written and deleted, by fastdu or anyone else.
const REFRESH: Duration = Duration::from_secs(1);

/// The space of the file system holding the directory at `path`.
fn measure(path: &[u8]) -> io::Result<FsSpace> {
    let dir = sys::open_dir_path(path)?;
    sys::fs_space(dir.as_fd())
}

/// Asks for the space of the file system holding the directory on screen,
/// now and every [`REFRESH`] while it stays on screen.
pub(super) struct DiskProbe {
    requests: Sender<Vec<u8>>,
    results: Receiver<(Vec<u8>, io::Result<FsSpace>)>,
    /// The directory on screen.
    shown: Option<Vec<u8>>,
    /// What is known of its file system.
    disk: Disk,
}

impl DiskProbe {
    pub fn spawn() -> io::Result<DiskProbe> {
        let (requests, request_rx) = mpsc::channel();
        let (result_tx, results) = mpsc::channel();
        // The thread is not joined: it ends once the probe is dropped and
        // it is done asking, which may be never for a file system that
        // does not answer; the program does not wait for it.
        thread::Builder::new()
            .name("fastdu-disk".to_owned())
            .spawn(move || Self::run(&request_rx, &result_tx))?;
        Ok(DiskProbe {
            requests,
            results,
            shown: None,
            disk: Disk::Unknown,
        })
    }

    fn run(requests: &Receiver<Vec<u8>>, results: &Sender<(Vec<u8>, io::Result<FsSpace>)>) {
        let mut shown: Option<Vec<u8>> = None;
        loop {
            match requests.recv_timeout(REFRESH) {
                Ok(path) => {
                    // Only the latest directory matters.
                    let mut latest = path;
                    loop {
                        match requests.try_recv() {
                            Ok(path) => latest = path,
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => return,
                        }
                    }
                    shown = Some(latest);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if let Some(path) = &shown {
                let space = measure(path);
                if results.send((path.clone(), space)).is_err() {
                    return;
                }
            }
        }
    }

    /// The directory at `path` (absolute) is on screen.
    pub fn show(&mut self, path: &[u8]) {
        if self.shown.as_deref() == Some(path) {
            return;
        }
        self.shown = Some(path.to_vec());
        self.disk = Disk::Unknown;
        // The thread ends only when the probe is dropped.
        self.requests
            .send(path.to_vec())
            .expect("the disk thread runs while the probe exists");
    }

    /// What is known of the file system of the directory on screen.
    pub fn disk(&mut self) -> Disk {
        while let Ok((path, space)) = self.results.try_recv() {
            // Answers about a directory no longer on screen are dropped.
            if self.shown.as_deref() == Some(path.as_slice()) {
                self.disk = match space {
                    Ok(FsSpace { size, free }) => Disk::Space { size, free },
                    Err(e) => Disk::Failed(strerror(&e)),
                };
            }
        }
        self.disk.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::time::Instant;

    fn path(p: &std::path::Path) -> Vec<u8> {
        p.as_os_str().as_encoded_bytes().to_vec()
    }

    /// Waits until the probe tells something other than [`Disk::Unknown`].
    fn known(probe: &mut DiskProbe) -> Disk {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let disk = probe.disk();
            if disk != Disk::Unknown {
                return disk;
            }
            assert!(Instant::now() < deadline, "the probe never answered");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn space_of(p: &std::path::Path) -> Disk {
        let fd = sys::open_dir_path(&path(p)).unwrap();
        let FsSpace { size, .. } = sys::fs_space(fd.as_fd()).unwrap();
        Disk::Space { size, free: 0 }
    }

    /// The size alone: the free space moves as others write.
    fn size(d: Disk) -> Disk {
        match d {
            Disk::Space { size, .. } => Disk::Space { size, free: 0 },
            other => other,
        }
    }

    #[test]
    fn the_probe_follows_the_directory_on_screen() {
        let d = tempfile::tempdir().unwrap();
        let temp = d.path().canonicalize().unwrap();
        let dev = std::path::Path::new("/dev");
        assert_ne!(
            std::fs::metadata(&temp).unwrap().dev(),
            std::fs::metadata(dev).unwrap().dev(),
            "the temporary directory is expected to be on another file system than /dev"
        );
        let mut probe = DiskProbe::spawn().unwrap();
        assert_eq!(probe.disk(), Disk::Unknown);
        probe.show(&path(&temp));
        assert_eq!(size(known(&mut probe)), space_of(&temp));
        probe.show(&path(dev));
        // Nothing is known of the new one at first.
        assert_eq!(probe.disk(), Disk::Unknown);
        assert_eq!(size(known(&mut probe)), space_of(dev));
        // A directory that is gone says why.
        let gone = temp.join("gone");
        probe.show(&path(&gone));
        assert_eq!(
            known(&mut probe),
            Disk::Failed("No such file or directory".to_owned())
        );
    }

    #[test]
    fn free_space_is_asked_again_while_on_screen() {
        let d = tempfile::tempdir().unwrap();
        let temp = d.path().canonicalize().unwrap();
        let mut probe = DiskProbe::spawn().unwrap();
        probe.show(&path(&temp));
        known(&mut probe);
        // A second answer comes without being asked for.
        let deadline = Instant::now() + REFRESH * 5;
        loop {
            match probe.results.try_recv() {
                Ok((p, _)) => {
                    assert_eq!(p, path(&temp));
                    break;
                }
                Err(_) => {
                    assert!(Instant::now() < deadline, "no second answer");
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}
