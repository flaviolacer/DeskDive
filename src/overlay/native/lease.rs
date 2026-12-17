//! Concurrent Codex transports keep independent MCP sessions. Only one may
//! display the HUD. An active session can ask an idle owner to yield it.
use super::*;
use std::{
    fs::{File, TryLockError},
    io,
    path::Path,
};

pub(super) struct Lease {
    display: File,
    demand: File,
    owned: bool,
    next: Instant,
}

fn acquire(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn backend(e: io::Error) -> OverlayError {
    OverlayError::Backend(format!("MCP HUD lock: {e}"))
}

impl Lease {
    pub(super) fn current() -> ResultOf<Option<Self>> {
        if !crate::mcp::startup::is_mcp() && !crate::settings::is_app() {
            return Ok(None);
        }
        let home = std::env::home_dir()
            .ok_or_else(|| OverlayError::Unavailable("home directory".into()))?;
        Self::new(&home.join(".config/deskdive"))
            .map(Some)
            .map_err(backend)
    }

    fn new(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        // Never unlink these files. The kernel frees the locks even after a crash.
        let open = |name: &str| {
            File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join(name))
        };
        Ok(Self {
            display: open("mcp-display.lock")?,
            demand: open("mcp-demand.lock")?,
            owned: false,
            next: Instant::now(),
        })
    }

    pub(super) fn update(
        &mut self,
        active: bool,
        force: bool,
        mut visible: impl FnMut(bool) -> ResultOf<()>,
    ) -> ResultOf<()> {
        if !force && Instant::now() < self.next {
            return Ok(());
        }
        self.next = Instant::now() + Duration::from_millis(150);
        let show = crate::settings::take_show_request();
        if self.owned {
            if !active {
                if acquire(&self.demand).map_err(backend)? {
                    self.demand.unlock().map_err(backend)?;
                } else {
                    visible(false)?;
                    self.display.unlock().map_err(backend)?;
                    self.owned = false;
                }
            }
            return Ok(());
        }
        if active || show {
            // Wait on the overlay worker only. Never acknowledge an invisible review.
            let busy = || OverlayError::Backend("Another DeskDive session is using the bar".into());
            if !acquire(&self.demand).map_err(backend)? {
                return if active { Err(busy()) } else { Ok(()) };
            }
            let start = Instant::now();
            let result = loop {
                match acquire(&self.display) {
                    Ok(false) if start.elapsed() < Duration::from_millis(750) => {
                        thread::sleep(Duration::from_millis(15))
                    }
                    result => break result,
                }
            };
            self.demand.unlock().map_err(backend)?;
            if !result.map_err(backend)? {
                return if active { Err(busy()) } else { Ok(()) };
            }
        } else {
            if !acquire(&self.display).map_err(backend)? {
                return Ok(());
            }
            if !acquire(&self.demand).map_err(backend)? {
                self.display.unlock().map_err(backend)?;
                return Ok(());
            }
            self.demand.unlock().map_err(backend)?;
        }
        self.owned = true;
        visible(true)
    }

    pub(super) fn owned(&self) -> bool {
        self.owned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_handoff_and_exit() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = Lease::new(dir.path()).unwrap();
        let mut b = Lease::new(dir.path()).unwrap();
        a.update(false, true, |v| {
            assert!(v);
            Ok(())
        })
        .unwrap();
        b.update(false, true, |_| panic!()).unwrap();
        assert!(acquire(&b.demand).unwrap());
        a.update(true, true, |_| panic!()).unwrap();
        a.update(false, true, |v| {
            assert!(!v);
            Ok(())
        })
        .unwrap();
        b.demand.unlock().unwrap();
        b.update(true, true, |v| {
            assert!(v);
            Ok(())
        })
        .unwrap();
        drop(b);
        a.update(false, true, |v| {
            assert!(v);
            Ok(())
        })
        .unwrap();
    }
}
