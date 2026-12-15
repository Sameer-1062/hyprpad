use crate::device::is_virtual_self;
use evdev::{Device, EventType, Key};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Tracks recent keyboard typing activity across all physical keyboards (read-only, no grab)
/// using a single blocking `poll()` loop (0% idle CPU). Automatically drops disconnected
/// keyboards (`POLLERR`/`POLLHUP`) and ignores `EINTR` safely.
pub struct TypingMonitor {
    epoch: Instant,
    last_key_ms: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    keyboard_count: usize,
}

fn is_physical_keyboard(dev: &Device) -> bool {
    if is_virtual_self(dev) {
        return false;
    }
    dev.supported_keys().is_some_and(|keys| {
        keys.contains(Key::KEY_A) && keys.contains(Key::KEY_Z) && keys.contains(Key::KEY_SPACE)
    })
}

fn is_modifier(key: Key) -> bool {
    matches!(
        key,
        Key::KEY_LEFTCTRL
            | Key::KEY_RIGHTCTRL
            | Key::KEY_LEFTSHIFT
            | Key::KEY_RIGHTSHIFT
            | Key::KEY_LEFTALT
            | Key::KEY_RIGHTALT
            | Key::KEY_LEFTMETA
            | Key::KEY_RIGHTMETA
    )
}

impl TypingMonitor {
    pub fn start() -> Self {
        let epoch = Instant::now();
        let last_key_ms = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let mut keyboards: Vec<Device> = Vec::new();
        for (_path, dev) in evdev::enumerate() {
            if is_physical_keyboard(&dev) {
                keyboards.push(dev);
            }
        }
        let keyboard_count = keyboards.len();

        if keyboards.is_empty() {
            return Self {
                epoch,
                last_key_ms,
                stop,
                handle: None,
                keyboard_count: 0,
            };
        }

        let last_key_clone = Arc::clone(&last_key_ms);
        let stop_clone = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut fds: Vec<libc::pollfd> = keyboards
                .iter()
                .map(|d| libc::pollfd {
                    fd: d.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();

            while !stop_clone.load(Ordering::Relaxed) && !fds.is_empty() {
                let ret = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 250) };
                if ret == 0 {
                    continue;
                }
                if ret < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    // Avoid busy-spinning on unexpected poll failure
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }

                let mut dead_indices = Vec::new();
                for (i, pfd) in fds.iter_mut().enumerate() {
                    if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                        dead_indices.push(i);
                        continue;
                    }
                    if pfd.revents & libc::POLLIN != 0 {
                        match keyboards[i].fetch_events() {
                            Ok(events) => {
                                for ev in events {
                                    if ev.event_type() == EventType::KEY
                                        && (ev.value() == 1 || ev.value() == 2)
                                        && !is_modifier(Key(ev.code()))
                                    {
                                        let ms = epoch.elapsed().as_millis() as u64 + 1;
                                        last_key_clone.store(ms, Ordering::Relaxed);
                                    }
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::Interrupted => {}
                            Err(_) => {
                                dead_indices.push(i);
                            }
                        }
                    }
                }

                for idx in dead_indices.into_iter().rev() {
                    keyboards.remove(idx);
                    fds.remove(idx);
                }
            }
        });

        Self {
            epoch,
            last_key_ms,
            stop,
            handle: Some(handle),
            keyboard_count,
        }
    }

    pub fn keyboard_count(&self) -> usize {
        self.keyboard_count
    }

    /// Returns true if a non-modifier key was pressed within `window`.
    pub fn recently_typed(&self, window: Duration) -> bool {
        if window.is_zero() || self.keyboard_count == 0 {
            return false;
        }
        let last = self.last_key_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = self.epoch.elapsed().as_millis() as u64 + 1;
        now.saturating_sub(last) < window.as_millis() as u64
    }
}

impl Drop for TypingMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
