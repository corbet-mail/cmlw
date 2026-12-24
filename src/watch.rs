//! Change detection: a recursive inotify watch of the data directory, and the loop that runs passes from it.

use std::collections::HashMap;
use std::fmt;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

use crate::snapshot::os_error_name;

/// A steady stream of events still gets a pass at least this often.
pub const MAX_WAIT: f64 = 30.0;

#[derive(Debug)]
pub enum WatchError {
    Os {
        call: &'static str,
        errno: Errno,
    },
    /// The watch cannot be relied on any more.
    Lost(&'static str),
}

impl fmt::Display for WatchError {
    /// `<Python exception name>: <its text>`, as the log lines show it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WatchError::Os { call, errno } => {
                let code = errno.raw_os_error();
                let e = std::io::Error::from_raw_os_error(code);
                let text = e.to_string();
                let text = text.split(" (os error").next().unwrap_or(&text);
                write!(f, "{}: [Errno {code}] {call}: {text}", os_error_name(&e))
            }
            WatchError::Lost(why) => write!(f, "WatchLost: {why}"),
        }
    }
}

pub trait Watch {
    /// `Some(true)`: something changed. `Some(false)`: the timeout passed. `None`: stop.
    fn wait(&mut self, timeout: Option<f64>) -> Result<Option<bool>, WatchError>;
}

pub struct Watcher {
    root: PathBuf,
    fd: OwnedFd,
    paths: HashMap<i32, PathBuf>,
}

fn mask() -> WatchFlags {
    WatchFlags::MODIFY
        | WatchFlags::CLOSE_WRITE
        | WatchFlags::MOVED_FROM
        | WatchFlags::MOVED_TO
        | WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF
        | WatchFlags::ONLYDIR
        | WatchFlags::DONT_FOLLOW
}

impl Watcher {
    pub fn new(root: &Path) -> Result<Watcher, WatchError> {
        // as os.path.abspath: an empty path is the working directory
        let root = if root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            root
        };
        let root = std::path::absolute(root).map_err(|e| WatchError::Os {
            call: "getcwd",
            errno: Errno::from_io_error(&e).unwrap_or(Errno::IO),
        })?;
        let root: PathBuf = root.components().collect();
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).map_err(|errno| {
            WatchError::Os {
                call: "inotify_init1",
                errno,
            }
        })?;
        let mut watcher = Watcher {
            root: root.clone(),
            fd,
            paths: HashMap::new(),
        };
        watcher.add_dir(&root)?;
        watcher.add_below(&root)?;
        Ok(watcher)
    }

    fn add_dir(&mut self, path: &Path) -> Result<(), WatchError> {
        let wd = inotify::add_watch(&self.fd, path, mask()).map_err(|errno| WatchError::Os {
            call: "inotify_add_watch",
            errno,
        })?;
        self.paths.insert(wd, path.to_path_buf());
        Ok(())
    }

    /// A subdirectory may be gone again before it is watched; that is a change like any other, not a lost watch.
    fn add_sub(&mut self, path: &Path) -> Result<(), WatchError> {
        match self.add_dir(path) {
            Err(WatchError::Os {
                errno: Errno::NOENT | Errno::NOTDIR,
                ..
            }) => Ok(()),
            done => done,
        }
    }

    fn add_below(&mut self, dir: &Path) -> Result<(), WatchError> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        let dirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect();
        for path in &dirs {
            self.add_sub(path)?;
        }
        for path in &dirs {
            self.add_below(path)?;
        }
        Ok(())
    }

    /// Reads what is queued; `true` when it means a change.
    fn read_events(&mut self) -> Result<bool, WatchError> {
        let mut events = Vec::new();
        let mut buf = [MaybeUninit::<u8>::uninit(); 65536];
        let mut reader = inotify::Reader::new(&self.fd, &mut buf);
        loop {
            match reader.next() {
                Ok(e) => events.push((
                    e.wd(),
                    e.events(),
                    e.file_name().map(|n| n.to_bytes().to_vec()),
                )),
                Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                Err(errno) => {
                    return Err(WatchError::Os {
                        call: "read",
                        errno,
                    });
                }
            }
            // one read per wait, as the Python program does
            if reader.is_buffer_empty() {
                break;
            }
        }
        let mut changed = false;
        for (wd, mask, name) in events {
            let parent = self.paths.get(&wd).cloned();
            let is_root = parent.as_deref() == Some(self.root.as_path());
            if mask.contains(ReadFlags::QUEUE_OVERFLOW) {
                changed = true; // events were lost: assume a change, the checksum decides
                continue;
            }
            if mask.contains(ReadFlags::IGNORED) {
                self.paths.remove(&wd);
                if is_root {
                    return Err(WatchError::Lost(
                        "the watch of the data directory itself is gone",
                    ));
                }
                continue;
            }
            if mask.intersects(ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF) && is_root {
                return Err(WatchError::Lost("the data directory was removed or moved"));
            }
            changed = true;
            if mask.contains(ReadFlags::ISDIR)
                && mask.intersects(ReadFlags::CREATE | ReadFlags::MOVED_TO)
                && let (Some(parent), Some(name)) = (parent, name)
            {
                let sub = parent.join(std::ffi::OsStr::from_bytes(&name));
                // files already inside are covered by the pass that follows the debounce
                if std::fs::symlink_metadata(&sub).is_ok_and(|m| m.is_dir()) {
                    self.add_sub(&sub)?;
                    self.add_below(&sub)?;
                }
            }
        }
        Ok(changed)
    }
}

impl Watch for Watcher {
    fn wait(&mut self, timeout: Option<f64>) -> Result<Option<bool>, WatchError> {
        let deadline = timeout.map(|t| (Instant::now(), t));
        loop {
            let left = deadline.map(|(start, t)| {
                let left = (t - start.elapsed().as_secs_f64()).clamp(0.0, 1e9);
                Timespec {
                    tv_sec: left as _,
                    tv_nsec: (left.fract() * 1e9) as _,
                }
            });
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            match poll(&mut fds, left.as_ref()) {
                Ok(0) => return Ok(Some(false)),
                Ok(_) => return self.read_events().map(Some),
                Err(Errno::INTR) => continue,
                Err(errno) => {
                    return Err(WatchError::Os {
                        call: "select",
                        errno,
                    });
                }
            }
        }
    }
}

/// Seconds on a clock that never goes back.
pub fn monotonic() -> impl Fn() -> f64 {
    let start = Instant::now();
    move || start.elapsed().as_secs_f64()
}

#[derive(Debug)]
pub enum LoopError {
    Watch(WatchError),
    Pass(String),
}

/// Runs `do_pass` once at start, then once after each burst of events (`debounce` seconds of quiet, at most
/// `max_wait` seconds after the first event of the burst). A pass that reports a failed write (`false`), the one at
/// start included, is run again after `retry_after` seconds. Blocks without a timeout while there is nothing to do.
pub fn watch_loop(
    watcher: &mut impl Watch,
    mut do_pass: impl FnMut() -> Result<bool, String>,
    debounce: f64,
    retry_after: f64,
    max_wait: f64,
    clock: &impl Fn() -> f64,
) -> Result<(), LoopError> {
    let mut burst: Option<(f64, f64)> = None; // first and last event
    let mut retry_at = None;
    if !do_pass().map_err(LoopError::Pass)? {
        retry_at = Some(clock() + retry_after);
    }
    loop {
        let now = clock();
        let burst_due = burst.map(|(first, last)| (last + debounce).min(first + max_wait));
        let timeout = [burst_due, retry_at]
            .into_iter()
            .flatten()
            .reduce(f64::min)
            .map(|d| (d - now).max(0.0));
        let Some(changed) = watcher.wait(timeout).map_err(LoopError::Watch)? else {
            return Ok(());
        };
        let now = clock();
        if changed {
            burst = Some((burst.map_or(now, |b| b.0), now));
        }
        // looked at after an event too: events that never pause must not keep the pass from running
        let due_burst =
            burst.is_some_and(|(first, last)| now >= (last + debounce).min(first + max_wait));
        let due_retry = retry_at.is_some_and(|at| now >= at);
        if due_burst || due_retry {
            burst = None;
            retry_at = None;
            if !do_pass().map_err(LoopError::Pass)? {
                retry_at = Some(clock() + retry_after);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    /// A scripted watcher on a fake clock: items are (seconds until the event, result of the wait).
    struct Fake {
        script: VecDeque<(f64, Option<bool>)>,
        now: Rc<Cell<f64>>,
        timeouts: Vec<Option<f64>>,
    }

    impl Watch for Fake {
        fn wait(&mut self, timeout: Option<f64>) -> Result<Option<bool>, WatchError> {
            self.timeouts.push(timeout);
            let (dt, result) = self.script[0];
            if let Some(t) = timeout.filter(|&t| dt >= t) {
                self.script[0] = (dt - t, result); // the timeout came first; the event is still ahead
                self.now.set(self.now.get() + t);
                return Ok(Some(false));
            }
            self.script.pop_front();
            self.now.set(self.now.get() + dt);
            Ok(result)
        }
    }

    fn run(
        script: &[(f64, Option<bool>)],
        max_wait: f64,
        results: &[bool],
    ) -> (Vec<Option<f64>>, Vec<f64>) {
        let now = Rc::new(Cell::new(0.0));
        let mut fake = Fake {
            script: script.iter().copied().collect(),
            now: now.clone(),
            timeouts: Vec::new(),
        };
        let passes = RefCell::new(Vec::new());
        let mut answers: VecDeque<bool> = results.iter().copied().collect();
        watch_loop(
            &mut fake,
            || {
                passes.borrow_mut().push(now.get());
                Ok(answers.pop_front().unwrap_or(true))
            },
            2.0,
            60.0,
            max_wait,
            &|| now.get(),
        )
        .unwrap();
        (fake.timeouts, passes.into_inner())
    }

    #[test]
    fn a_subdirectory_that_is_gone_again_does_not_end_the_watch() {
        let dir = std::env::temp_dir().join(format!("cmlw-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = Watcher::new(&dir).unwrap();
        let gone = w.add_sub(&dir.join("gone-again"));
        std::fs::remove_dir(&dir).unwrap();
        gone.unwrap();
    }

    /// An event is queued at every wait, so no wait ever times out.
    struct Stream(Rc<Cell<f64>>);

    impl Watch for Stream {
        fn wait(&mut self, _: Option<f64>) -> Result<Option<bool>, WatchError> {
            self.0.set(self.0.get() + 1.0);
            Ok((self.0.get() <= 100.0).then_some(true))
        }
    }

    #[test]
    fn events_that_never_pause_still_get_their_passes() {
        let now = Rc::new(Cell::new(0.0));
        let passes = RefCell::new(Vec::new());
        watch_loop(
            &mut Stream(now.clone()),
            || {
                passes.borrow_mut().push(now.get());
                Ok(true)
            },
            2.0,
            60.0,
            30.0,
            &|| now.get(),
        )
        .unwrap();
        assert_eq!(passes.into_inner(), [0.0, 31.0, 62.0, 93.0]);
    }

    const STOP: Option<bool> = None;
    const EVENT: Option<bool> = Some(true);

    #[test]
    fn idle_blocks_without_a_timeout_and_never_acts() {
        let (timeouts, passes) = run(&[(3600.0, STOP)], 30.0, &[]);
        assert_eq!(passes, [0.0]);
        assert_eq!(timeouts, [None]);
    }

    #[test]
    fn one_event_gives_one_pass_after_the_debounce() {
        let (timeouts, passes) = run(&[(5.0, EVENT), (10.0, STOP)], 30.0, &[]);
        assert_eq!(passes, [0.0, 7.0]);
        assert_eq!(timeouts, [None, Some(2.0), None]);
    }

    #[test]
    fn a_burst_gives_one_pass() {
        let mut script = vec![(1.0, EVENT)];
        script.extend([(0.5, EVENT); 9]);
        script.push((10.0, STOP));
        assert_eq!(run(&script, 30.0, &[]).1, [0.0, 7.5]);
    }

    #[test]
    fn an_endless_stream_still_gets_a_pass() {
        let mut script = vec![(1.0, EVENT); 40];
        script.push((100.0, STOP));
        let passes = run(&script, 5.0, &[]).1;
        assert_eq!(passes[1], 6.0);
        assert!(passes.len() > 2);
    }

    #[test]
    fn a_failed_write_is_retried_then_stops() {
        let (timeouts, passes) = run(&[(1.0, EVENT), (500.0, STOP)], 30.0, &[true, false, true]);
        assert_eq!(passes, [0.0, 3.0, 63.0]);
        assert_eq!(timeouts, [None, Some(2.0), Some(60.0), None]);
    }

    #[test]
    fn a_failed_pass_at_start_is_retried_until_it_works() {
        let (_, passes) = run(&[(900.0, STOP)], 30.0, &[false, false, false, true]);
        assert_eq!(passes, [0.0, 60.0, 120.0, 180.0]);
    }
}
