mod action;
mod config;
mod device;
mod dwt;
mod gesture;
mod hyprland;
mod virtual_dev;

use action::ActionRunner;
use config::AppConfig;
use device::{list_touchpads, open_touchpad};
use dwt::TypingMonitor;
use gesture::GestureEngine;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use virtual_dev::{VirtualKeyboard, VirtualTouchpad};

/// Blocks SIGINT/SIGTERM/SIGHUP on the calling thread (so all subsequently spawned worker
/// threads inherit the blocked mask and never receive process signals) and returns a
/// non-blocking `signalfd` for race-free `poll()` multiplexing on the main loop.
struct SignalFd {
    fd: libc::c_int,
}

#[derive(Default)]
struct SignalEvents {
    stop: bool,
    reload: bool,
}

impl SignalFd {
    fn install() -> Result<Self, String> {
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGHUP);

            if libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
                return Err(format!(
                    "pthread_sigmask failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if fd < 0 {
                return Err(format!(
                    "signalfd failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self { fd })
        }
    }

    fn raw_fd(&self) -> libc::c_int {
        self.fd
    }

    fn drain(&self) -> SignalEvents {
        let mut events = SignalEvents::default();
        loop {
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let n = unsafe {
                libc::read(
                    self.fd,
                    (&mut info as *mut libc::signalfd_siginfo).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::signalfd_siginfo>(),
                )
            };
            if n != std::mem::size_of::<libc::signalfd_siginfo>() as isize {
                break;
            }
            match info.ssi_signo as libc::c_int {
                libc::SIGINT | libc::SIGTERM => events.stop = true,
                libc::SIGHUP => events.reload = true,
                _ => {}
            }
        }
        events
    }
}

impl Drop for SignalFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

fn sleep_or_signal(sigfd: &SignalFd, ms: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd: sigfd.raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ret = unsafe { libc::poll(&mut pfd, 1, ms) };
    if ret > 0 && (pfd.revents & libc::POLLIN) != 0 {
        return sigfd.drain().stop;
    }
    false
}

fn file_mtime(path: Option<&Path>) -> Option<SystemTime> {
    fs::metadata(path?).ok()?.modified().ok()
}

fn print_usage() {
    println!("hyprpad - Lightweight touchpad edge-gesture daemon for Hyprland");
    println!();
    println!("Usage:");
    println!("  hyprpad                         Run daemon (grabs touchpad, forwards via uinput)");
    println!("  hyprpad --list                  List detected touchpads");
    println!("  hyprpad --monitor               Read-only monitor (no grab, prints gestures)");
    println!("  hyprpad --dry-run               Grab & passthrough via uinput, print actions only");
    println!("  hyprpad --debug                 Print touch-down coordinates & state transitions");
    println!("  hyprpad --device <PATH>         Explicitly specify /dev/input/eventX");
    println!("  hyprpad --config <PATH>         Path to config.toml");
    println!();
    println!("Signals:");
    println!("  SIGHUP                          Hot-reload config.toml without restarting");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut mode_list = false;
    let mut mode_monitor = false;
    let mut mode_dry_run = false;
    let mut debug = false;
    let mut device_path: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--list" | "-l" => mode_list = true,
            "--monitor" | "-m" => mode_monitor = true,
            "--dry-run" | "-n" => mode_dry_run = true,
            "--debug" => debug = true,
            "--device" | "-d" => {
                i += 1;
                if i < args.len() {
                    device_path = Some(PathBuf::from(&args[i]));
                } else {
                    eprintln!("Error: --device requires a path");
                    std::process::exit(1);
                }
            }
            "--config" | "-c" => {
                i += 1;
                if i < args.len() {
                    config_path = Some(PathBuf::from(&args[i]));
                } else {
                    eprintln!("Error: --config requires a path");
                    std::process::exit(1);
                }
            }
            "--help" | "-h" => {
                print_usage();
                return;
            }
            other => {
                eprintln!("Unknown argument: {other}");
                print_usage();
                std::process::exit(1);
            }
        }
        i += 1;
    }

    if mode_list {
        let pads = list_touchpads();
        if pads.is_empty() {
            println!("No touchpads detected (check uaccess/permissions or 'input' group).");
        } else {
            for pad in pads {
                println!(
                    "{} — {} (X: {}..{}, Y: {}..{}, {:.1}mm x {:.1}mm)",
                    pad.path.display(),
                    pad.name,
                    pad.bounds.min_x,
                    pad.bounds.max_x,
                    pad.bounds.min_y,
                    pad.bounds.max_y,
                    pad.bounds.width_mm(),
                    pad.bounds.height_mm()
                );
            }
        }
        return;
    }

    let (mut app_config, mut loaded_from) = match AppConfig::load(config_path.as_deref()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Config error: {e}");
            std::process::exit(1);
        }
    };

    if let Some(ref p) = loaded_from {
        println!("Loaded config: {}", p.display());
    } else {
        println!("No config.toml found — using built-in defaults.");
    }

    // Block SIGINT/SIGTERM/SIGHUP BEFORE spawning any background worker threads!
    let sigfd = match SignalFd::install() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Signal setup error: {e}");
            std::process::exit(1);
        }
    };

    let watch_path: Option<PathBuf> = config_path
        .clone()
        .or_else(|| loaded_from.clone())
        .or_else(AppConfig::default_config_path);
    let mut last_mtime = file_mtime(watch_path.as_deref());
    let mut last_mtime_check = Instant::now();

    let mut dwt_window = Duration::from_millis(app_config.dwt_ms);
    let mut typing_monitor = if app_config.dwt_ms > 0 {
        Some(TypingMonitor::start())
    } else {
        None
    };

    if let Some(ref tm) = typing_monitor {
        println!(
            "Disable-While-Typing active ({}ms, monitoring {} keyboard(s))",
            app_config.dwt_ms,
            tm.keyboard_count()
        );
    }

    if mode_monitor {
        let effective_device = device_path
            .clone()
            .or_else(|| app_config.device.as_ref().map(PathBuf::from));
        let (mut dev, info) = match open_touchpad(effective_device.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        };
        let mut engine =
            GestureEngine::new(info.bounds, app_config.to_gesture_config()).with_debug(debug);
        println!(
            "Monitoring (read-only) {} ({}) [{:.1}mm x {:.1}mm]",
            info.name,
            info.path.display(),
            info.bounds.width_mm(),
            info.bounds.height_mm()
        );
        let mut fds = [
            libc::pollfd {
                fd: dev.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sigfd.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let ret = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if ret < 0 {
                if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if (fds[1].revents & libc::POLLIN) != 0 && sigfd.drain().stop {
                break;
            }
            if (fds[0].revents & libc::POLLIN) != 0 {
                match dev.fetch_events() {
                    Ok(events) => {
                        let suppress = typing_monitor
                            .as_ref()
                            .is_some_and(|tm| tm.recently_typed(dwt_window));
                        for ev in events {
                            if let Some(decision) = engine.push_event(ev, suppress) {
                                for g in decision.gestures {
                                    println!("[GESTURE] {g:?}");
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("Read error: {e}");
                        std::process::exit(1);
                    }
                }
            }
        }
        println!("Stopped.");
        return;
    }

    let vkeyboard = if mode_dry_run {
        None
    } else {
        match VirtualKeyboard::new() {
            Ok(kb) => Some(kb),
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
    };

    let mut runner = ActionRunner::new(app_config.clone(), vkeyboard, mode_dry_run);
    let mut consecutive_failures: u32 = 0;
    let mut running = true;

    // Resilient outer loop: automatically recovers after laptop suspend/resume or device change
    while running {
        let effective_device = device_path
            .clone()
            .or_else(|| app_config.device.as_ref().map(PathBuf::from));

        let (mut dev, info) = match open_touchpad(effective_device.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                consecutive_failures += 1;
                eprintln!("Touchpad open failed (attempt {consecutive_failures}): {e}");
                if consecutive_failures >= 15 {
                    eprintln!("Giving up after {consecutive_failures} failed attempts.");
                    std::process::exit(1);
                }
                if sleep_or_signal(&sigfd, 1200) {
                    break;
                }
                continue;
            }
        };

        let mut vtouchpad = match VirtualTouchpad::clone_from(&dev) {
            Ok(v) => v,
            Err(e) => {
                consecutive_failures += 1;
                eprintln!("Virtual touchpad setup failed (attempt {consecutive_failures}): {e}");
                if consecutive_failures >= 15 {
                    eprintln!("Giving up after {consecutive_failures} failed attempts.");
                    std::process::exit(1);
                }
                if sleep_or_signal(&sigfd, 1200) {
                    break;
                }
                continue;
            }
        };

        if let Err(e) = dev.grab() {
            consecutive_failures += 1;
            eprintln!(
                "Failed to grab {} (attempt {consecutive_failures}): {e}",
                info.path.display()
            );
            if consecutive_failures >= 15 {
                eprintln!("Giving up after {consecutive_failures} failed grab attempts.");
                std::process::exit(1);
            }
            if sleep_or_signal(&sigfd, 1200) {
                break;
            }
            continue;
        }

        consecutive_failures = 0;
        println!(
            "Active on {} ({}) [{:.1}mm x {:.1}mm]{}",
            info.name,
            info.path.display(),
            info.bounds.width_mm(),
            info.bounds.height_mm(),
            if mode_dry_run { " [DRY-RUN]" } else { "" }
        );

        let mut engine =
            GestureEngine::new(info.bounds, app_config.to_gesture_config()).with_debug(debug);
        let mut need_reopen = false;

        let mut fds = [
            libc::pollfd {
                fd: dev.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sigfd.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        while running {
            // Poll touchpad + signalfd with 2000ms timeout so config mtime hot-reloads even while idle
            let ret = unsafe { libc::poll(fds.as_mut_ptr(), 2, 2000) };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                eprintln!("poll() error: {err}");
                need_reopen = true;
                break;
            }

            let mut should_reload = false;
            if (fds[1].revents & libc::POLLIN) != 0 {
                let sig = sigfd.drain();
                if sig.stop {
                    running = false;
                    break;
                }
                if sig.reload {
                    should_reload = true;
                }
            }

            if !should_reload && last_mtime_check.elapsed() >= Duration::from_secs(2) {
                last_mtime_check = Instant::now();
                let current_mtime = file_mtime(watch_path.as_deref());
                if current_mtime != last_mtime {
                    last_mtime = current_mtime;
                    should_reload = true;
                }
            }

            if should_reload {
                match AppConfig::load(config_path.as_deref()) {
                    Ok((new_cfg, path)) => {
                        loaded_from = path;
                        last_mtime = file_mtime(watch_path.as_deref());
                        let device_changed =
                            device_path.is_none() && new_cfg.device != app_config.device;
                        let was_dwt_enabled = dwt_window > Duration::ZERO;
                        let now_dwt_enabled = new_cfg.dwt_ms > 0;
                        dwt_window = Duration::from_millis(new_cfg.dwt_ms);
                        if was_dwt_enabled != now_dwt_enabled {
                            typing_monitor = if now_dwt_enabled {
                                Some(TypingMonitor::start())
                            } else {
                                None
                            };
                        }
                        engine.update_config(new_cfg.to_gesture_config());
                        runner.reload_config(new_cfg.clone());
                        app_config = new_cfg;
                        println!(
                            "Hot-reloaded config: {}",
                            loaded_from
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "built-in defaults".to_string())
                        );
                        if device_changed {
                            println!("Configured device changed — switching touchpad...");
                            need_reopen = true;
                            break;
                        }
                    }
                    Err(e) => {
                        eprintln!("Config hot-reload failed (keeping previous config): {e}");
                    }
                }
            }

            if (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                eprintln!("Touchpad disconnected — reconnecting after sleep/reset...");
                need_reopen = true;
                break;
            }

            if (fds[0].revents & libc::POLLIN) != 0 {
                match dev.fetch_events() {
                    Ok(events) => {
                        let suppress = typing_monitor
                            .as_ref()
                            .is_some_and(|tm| tm.recently_typed(dwt_window));
                        for ev in events {
                            if let Some(decision) = engine.push_event(ev, suppress) {
                                if !decision.forward_events.is_empty() {
                                    if let Err(e) = vtouchpad.forward_frames(
                                        &decision.forward_events,
                                        decision.resync_slot,
                                    ) {
                                        eprintln!("Virtual touchpad write error: {e}");
                                    }
                                }
                                for g in decision.gestures {
                                    runner.handle_gesture(g);
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => {
                        eprintln!("Touchpad read error ({e}) — reconnecting after sleep/reset...");
                        need_reopen = true;
                        break;
                    }
                }
            }
        }

        let _ = dev.ungrab();
        drop(vtouchpad);
        drop(dev);

        if need_reopen && running {
            if sleep_or_signal(&sigfd, 1200) {
                break;
            }
            if app_config.dwt_ms > 0 {
                typing_monitor = Some(TypingMonitor::start());
            }
        }
    }

    drop(runner);
    drop(typing_monitor);
    println!("Cleanly ungrabbed touchpad and exited.");
}
