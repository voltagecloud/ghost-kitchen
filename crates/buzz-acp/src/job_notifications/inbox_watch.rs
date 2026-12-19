//! Wake the bound thread's inbox reader on local job registration and receipts.
//! A change never authorizes a wake. The reader always checks the durable files.
use std::path::Path;
use tokio::sync::mpsc;

pub(super) struct InboxWatch {
    #[cfg(target_os = "linux")]
    _stop: std::os::unix::net::UnixStream,
    changes: mpsc::Receiver<()>,
}

impl InboxWatch {
    #[cfg(target_os = "linux")]
    pub(super) fn arm(path: &Path) -> Option<Self> {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        use nix::sys::inotify::{AddWatchFlags as Flags, InitFlags, Inotify};
        use std::os::unix::{fs::DirBuilderExt, io::AsFd, net::UnixStream};

        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .ok()?;
        let watch = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK).ok()?;
        watch
            .add_watch(
                path,
                Flags::IN_CREATE
                    | Flags::IN_MOVED_TO
                    | Flags::IN_CLOSE_WRITE
                    | Flags::IN_DELETE
                    | Flags::IN_DELETE_SELF
                    | Flags::IN_MOVE_SELF,
            )
            .ok()?;
        let (stop, closed) = UnixStream::pair().ok()?;
        let (notify, changes) = mpsc::channel(1);
        // One reader per bound harness. Dropping the task closes the socket
        // and wakes poll even when the inbox is completely idle.
        std::thread::Builder::new()
            .name("job-inbox".into())
            .spawn(move || {
                let mut fds = [
                    PollFd::new(closed.as_fd(), PollFlags::POLLIN),
                    PollFd::new(watch.as_fd(), PollFlags::POLLIN),
                ];
                loop {
                    match poll(&mut fds, PollTimeout::NONE) {
                        Err(nix::errno::Errno::EINTR) => continue,
                        Err(_) => break,
                        Ok(_) if fds[0].any() != Some(false) => break,
                        Ok(_) => {}
                    }
                    let Ok(events) = watch.read_events() else {
                        break;
                    };
                    if events.iter().any(|e| e.name.is_none()) {
                        // Lost watch or overflow. Closing the channel forces
                        // a fresh subscription and a full scan.
                        break;
                    }
                    if events.iter().any(|e| {
                        e.name
                            .as_deref()
                            .and_then(|s| s.to_str())
                            .is_some_and(|name| {
                                // Requests are hard-linked into place. A queue
                                // receipt is written directly, so wait for close.
                                name.strip_suffix(".request")
                                    .is_some_and(super::valid_job_id)
                                    || (e
                                        .mask
                                        .intersects(Flags::IN_CLOSE_WRITE | Flags::IN_MOVED_TO)
                                        && name
                                            .strip_suffix(".enqueued")
                                            .is_some_and(super::valid_job_id))
                            })
                    }) {
                        let _ = notify.try_send(());
                    }
                }
            })
            .ok()?;
        Some(Self {
            _stop: stop,
            changes,
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn arm(_: &Path) -> Option<Self> {
        None
    }

    pub(super) async fn wait(&mut self, retry: bool) -> bool {
        tokio::select! {
            change = self.changes.recv() => change.is_some(),
            _ = tokio::time::sleep(super::POLL_INTERVAL), if retry => true,
        }
    }
}
