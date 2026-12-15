use crate::config::{parse_key, ActionSpec, AppConfig, Binding};
use crate::gesture::GestureEvent;
use crate::hyprland;
use crate::virtual_dev::VirtualKeyboard;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SEEK_SOCKET_FILENAME: &str = "hyprpad-seek-osd.sock";
const SESSION_IDLE_MS: u64 = 1150;
const SEEK_APPLY_INTERVAL_MS: u64 = 110;
const SEEK_TRAILING_FLUSH_MS: u64 = 80;
const ACTIVE_CLASS_CACHE_MS: u64 = 120;
const COMMAND_QUEUE_BOUND: usize = 128;
const MAX_TRACKED_CHILDREN: usize = 32;

fn seek_socket_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join(SEEK_SOCKET_FILENAME));
        }
    }
    // Safe per-UID runtime directory fallback (never world-writable /tmp)
    let uid = unsafe { libc::geteuid() };
    let run_dir = PathBuf::from(format!("/run/user/{uid}"));
    if run_dir.is_dir() {
        return Some(run_dir.join(SEEK_SOCKET_FILENAME));
    }
    None
}

/// Persistent non-blocking Unix domain socket client to Quickshell's `SeekOsd.qml` SocketServer.
/// Verifies peer socket UID ownership before connecting, performs non-blocking I/O outside
/// mutexes, and strictly preserves FIFO ordering.
struct SeekOsdClient {
    path: Option<PathBuf>,
    stream: Option<UnixStream>,
}

impl SeekOsdClient {
    fn new() -> Self {
        Self {
            path: seek_socket_path(),
            stream: None,
        }
    }

    fn verify_socket_owner(path: &PathBuf) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        let uid = unsafe { libc::geteuid() };
        meta.file_type().is_socket() && meta.uid() == uid
    }

    fn send_line(&mut self, line: &str) {
        let Some(ref path) = self.path else {
            return;
        };

        for _attempt in 0..2 {
            if self.stream.is_none() {
                if !Self::verify_socket_owner(path) {
                    return;
                }
                if let Ok(s) = UnixStream::connect(path) {
                    let _ = s.set_nonblocking(true);
                    self.stream = Some(s);
                } else {
                    return;
                }
            }
            if let Some(ref mut s) = self.stream {
                if s.write_all(line.as_bytes()).is_ok() {
                    return;
                }
                self.stream = None;
            }
        }
    }
}

fn format_osd_update(
    seq: u64,
    session_id: u64,
    pos_sec: f64,
    total_sec: f64,
    net_delta: i32,
    scrubbing: bool,
) -> String {
    let safe_pos = if pos_sec.is_finite() { pos_sec } else { -1.0 };
    let safe_total = if total_sec.is_finite() {
        total_sec.max(0.0)
    } else {
        0.0
    };
    format!(
        "U {seq} {session_id} {safe_pos:.2} {safe_total:.2} {net_delta} {}\n",
        if scrubbing { 1 } else { 0 }
    )
}

fn format_osd_hide(seq: u64, session_id: u64) -> String {
    format!("H {seq} {session_id}\n")
}

#[derive(Debug, Clone, PartialEq)]
struct PlayerSnapshot {
    instance: String,
    playing: bool,
    pos_sec: f64,
    len_sec: f64,
}

fn parse_finite_nonneg_us(s: Option<&str>) -> f64 {
    s.and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
        / 1_000_000.0
}

fn parse_playerctl_snapshots(text: &str) -> Option<PlayerSnapshot> {
    let mut best_playing_local: Option<PlayerSnapshot> = None;
    let mut best_local_with_len: Option<PlayerSnapshot> = None;
    let mut best_playing_any: Option<PlayerSnapshot> = None;
    let mut best_any_with_len: Option<PlayerSnapshot> = None;
    let mut best_any: Option<PlayerSnapshot> = None;

    for line in text.lines() {
        let mut parts = line.split('\t');
        let instance = parts.next().unwrap_or("").trim().to_string();
        if instance.is_empty() {
            continue;
        }
        let status = parts.next().unwrap_or("").trim();
        let pos_sec = parse_finite_nonneg_us(parts.next());
        let len_sec = parse_finite_nonneg_us(parts.next());

        let snap = PlayerSnapshot {
            playing: status.eq_ignore_ascii_case("playing"),
            pos_sec,
            len_sec,
            instance,
        };

        let is_kde = snap.instance.to_lowercase().contains("kdeconnect");

        if snap.playing && snap.len_sec > 1.0 && !is_kde {
            return Some(snap);
        }
        if snap.playing && !is_kde && best_playing_local.is_none() {
            best_playing_local = Some(snap.clone());
        }
        if snap.len_sec > 1.0 && !is_kde && best_local_with_len.is_none() {
            best_local_with_len = Some(snap.clone());
        }
        if snap.playing && best_playing_any.is_none() {
            best_playing_any = Some(snap.clone());
        }
        if snap.len_sec > 1.0 && best_any_with_len.is_none() {
            best_any_with_len = Some(snap.clone());
        }
        if best_any.is_none() && (snap.pos_sec > 0.0 || snap.len_sec > 0.0) {
            best_any = Some(snap);
        }
    }

    best_playing_local
        .or(best_local_with_len)
        .or(best_playing_any)
        .or(best_any_with_len)
        .or(best_any)
}

fn query_best_player() -> Option<PlayerSnapshot> {
    let out = Command::new("playerctl")
        .args([
            "-a",
            "metadata",
            "--format",
            "{{playerInstance}}\t{{status}}\t{{position}}\t{{mpris:length}}",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut snap = parse_playerctl_snapshots(&text)?;

    if snap.pos_sec <= 0.1 {
        if let Some(p) = query_instance_position(&snap.instance) {
            snap.pos_sec = p;
        }
    }
    Some(snap)
}

fn query_instance_position(instance: &str) -> Option<f64> {
    let out = Command::new("playerctl")
        .args(["-p", instance, "position"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn apply_pinned_relative_seek(instance: Option<&str>, delta_secs: i32) {
    if delta_secs == 0 {
        return;
    }
    let mag = delta_secs.unsigned_abs();
    let arg = if delta_secs > 0 {
        format!("{mag}+")
    } else {
        format!("{mag}-")
    };
    let mut cmd = Command::new("playerctl");
    if let Some(inst) = instance {
        cmd.args(["-p", inst]);
    }
    let _ = cmd
        .args(["position", &arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

struct SeekShared {
    session_id: u64,
    seq: u64,
    active: bool,
    /// True once initial `playerctl` lookup completed (even if no player was found)
    snapshot_done: bool,
    /// True when initial lookup returned valid player position metadata
    has_pos: bool,
    need_snapshot: bool,
    pinned_instance: Option<String>,
    playing: bool,
    ui_pos: f64,
    start_pos: f64,
    last_pos_tick: Instant,
    total_len: f64,
    pre_snapshot_delta: i32,
    net_delta: i32,
    pending_apply_delta: i32,
    last_input: Instant,
    shutdown: bool,
}

impl SeekShared {
    fn new() -> Self {
        let now = Instant::now();
        let pid = u64::from(std::process::id());
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // Mix wall-clock ms with PID so rapid restarts never reuse a session_id
        let initial_sid = (ms & 0x0000_FFFF_FFFF_FFFF) ^ (pid << 16);
        Self {
            session_id: initial_sid,
            seq: 0,
            active: false,
            snapshot_done: false,
            has_pos: false,
            need_snapshot: false,
            pinned_instance: None,
            playing: false,
            ui_pos: 0.0,
            start_pos: 0.0,
            last_pos_tick: now,
            total_len: 0.0,
            pre_snapshot_delta: 0,
            net_delta: 0,
            pending_apply_delta: 0,
            last_input: now,
            shutdown: false,
        }
    }

    /// Advances `ui_pos` by `delta` (clamped to `[0, total_len]`) and returns the actual
    /// clamped integer delta to forward to the media player so seeking past track end never
    /// triggers MPRIS Next / YouTube autoplay.
    fn advance_and_clamp(&mut self, delta: i32, now: Instant) -> i32 {
        if self.has_pos {
            if self.playing {
                let dt = now
                    .saturating_duration_since(self.last_pos_tick)
                    .as_secs_f64();
                self.ui_pos += dt;
                if self.total_len > 1.0 {
                    self.ui_pos = self.ui_pos.min(self.total_len);
                }
            }
            self.last_pos_tick = now;
            let before = self.ui_pos;
            let next = (before + f64::from(delta)).max(0.0);
            self.ui_pos = if self.total_len > 1.0 {
                next.min(self.total_len)
            } else {
                next
            };
            self.net_delta = (self.ui_pos - self.start_pos)
                .round()
                .clamp(f64::from(i32::MIN + 1), f64::from(i32::MAX))
                as i32;
            (self.ui_pos - before)
                .round()
                .clamp(f64::from(i32::MIN + 1), f64::from(i32::MAX)) as i32
        } else {
            self.net_delta = self.net_delta.saturating_add(delta);
            delta
        }
    }

    fn next_osd_update_line(&mut self, scrubbing: bool) -> String {
        self.seq = self.seq.saturating_add(1);
        let pos = if self.has_pos { self.ui_pos } else { -1.0 };
        format_osd_update(
            self.seq,
            self.session_id,
            pos,
            self.total_len,
            self.net_delta,
            scrubbing,
        )
    }

    fn next_osd_hide_line(&mut self) -> String {
        self.seq = self.seq.saturating_add(1);
        format_osd_hide(self.seq, self.session_id)
    }
}

/// Dedicated MPRIS seek pipeline:
/// - `add_seek()` writes to the non-blocking SeekOSD socket OUTSIDE `SeekShared` mutex.
/// - Background worker thread performs `playerctl` snapshot + coalesced relative seeks.
struct SeekPipeline {
    shared: Arc<(Mutex<SeekShared>, Condvar)>,
    osd: Arc<Mutex<SeekOsdClient>>,
    handle: Option<JoinHandle<()>>,
}

impl SeekPipeline {
    fn new() -> Self {
        let shared = Arc::new((Mutex::new(SeekShared::new()), Condvar::new()));
        let osd = Arc::new(Mutex::new(SeekOsdClient::new()));
        let worker_shared = Arc::clone(&shared);
        let worker_osd = Arc::clone(&osd);

        let handle = thread::spawn(move || {
            let (lock, cvar) = &*worker_shared;
            let mut last_apply = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);

            loop {
                enum Work {
                    FetchSnapshot(u64),
                    ApplySeek {
                        instance: Option<String>,
                        delta: i32,
                    },
                    Expire(String),
                    Shutdown,
                }

                let work = {
                    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if st.shutdown {
                            break Work::Shutdown;
                        }
                        if !st.active {
                            st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                            continue;
                        }

                        let now = Instant::now();
                        let idle_ms = now.saturating_duration_since(st.last_input).as_millis() as u64;

                        if st.need_snapshot {
                            st.need_snapshot = false;
                            break Work::FetchSnapshot(st.session_id);
                        }

                        if st.pending_apply_delta != 0 {
                            let since_apply =
                                now.saturating_duration_since(last_apply).as_millis() as u64;
                            if since_apply >= SEEK_APPLY_INTERVAL_MS
                                || idle_ms >= SEEK_TRAILING_FLUSH_MS
                            {
                                let delta = std::mem::take(&mut st.pending_apply_delta);
                                let instance = st.pinned_instance.clone();
                                break Work::ApplySeek { instance, delta };
                            }
                            let wait_ms = (SEEK_APPLY_INTERVAL_MS - since_apply)
                                .min(SEEK_TRAILING_FLUSH_MS.saturating_sub(idle_ms))
                                .max(15);
                            let (guard, _) = cvar
                                .wait_timeout(st, Duration::from_millis(wait_ms))
                                .unwrap_or_else(|e| e.into_inner());
                            st = guard;
                            continue;
                        }

                        if idle_ms >= SESSION_IDLE_MS {
                            st.active = false;
                            let hide_line = st.next_osd_hide_line();
                            break Work::Expire(hide_line);
                        }

                        let next_wake = SESSION_IDLE_MS - idle_ms;
                        let (guard, _) = cvar
                            .wait_timeout(st, Duration::from_millis(next_wake.clamp(20, 200)))
                            .unwrap_or_else(|e| e.into_inner());
                        st = guard;
                    }
                };

                match work {
                    Work::Shutdown => break,
                    Work::Expire(hide_line) => {
                        let mut client = worker_osd.lock().unwrap_or_else(|e| e.into_inner());
                        client.send_line(&hide_line);
                    }
                    Work::FetchSnapshot(sid) => {
                        let snap = query_best_player();
                        let now = Instant::now();
                        let osd_line = {
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            if st.active && st.session_id == sid {
                                let pre = std::mem::take(&mut st.pre_snapshot_delta);
                                st.snapshot_done = true;
                                if let Some(s) = snap {
                                    st.pinned_instance = Some(s.instance);
                                    st.playing = s.playing;
                                    st.start_pos = s.pos_sec;
                                    st.ui_pos = s.pos_sec;
                                    st.last_pos_tick = now;
                                    st.total_len = s.len_sec;
                                    st.has_pos = true;
                                } else {
                                    st.has_pos = false;
                                }
                                let applied = st.advance_and_clamp(pre, now);
                                st.pending_apply_delta =
                                    st.pending_apply_delta.saturating_add(applied);
                                Some(st.next_osd_update_line(true))
                            } else {
                                None
                            }
                        };
                        if let Some(line) = osd_line {
                            let mut client = worker_osd.lock().unwrap_or_else(|e| e.into_inner());
                            client.send_line(&line);
                        }
                    }
                    Work::ApplySeek { instance, delta } => {
                        apply_pinned_relative_seek(instance.as_deref(), delta);
                        last_apply = Instant::now();
                    }
                }
            }
        });

        Self {
            shared,
            osd,
            handle: Some(handle),
        }
    }

    fn add_seek(&self, secs: i32) {
        let now = Instant::now();
        let (lock, cvar) = &*self.shared;
        let osd_line = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());

            if !st.active {
                st.session_id = st.session_id.saturating_add(1);
                st.active = true;
                st.snapshot_done = false;
                st.has_pos = false;
                st.need_snapshot = true;
                st.pinned_instance = None;
                st.playing = false;
                st.ui_pos = 0.0;
                st.start_pos = 0.0;
                st.last_pos_tick = now;
                st.total_len = 0.0;
                st.pre_snapshot_delta = 0;
                st.net_delta = 0;
                st.pending_apply_delta = 0;
            }

            st.last_input = now;

            let line = if st.snapshot_done {
                let applied = st.advance_and_clamp(secs, now);
                st.pending_apply_delta = st.pending_apply_delta.saturating_add(applied);
                Some(st.next_osd_update_line(true))
            } else {
                st.pre_snapshot_delta = st.pre_snapshot_delta.saturating_add(secs);
                None
            };
            cvar.notify_one();
            line
        };

        // Write outside SeekShared mutex so socket I/O never contends with state updates
        if let Some(line) = osd_line {
            let mut client = self.osd.lock().unwrap_or_else(|e| e.into_inner());
            client.send_line(&line);
        }
    }
}

impl Drop for SeekPipeline {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            cvar.notify_one();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Default)]
struct PendingVolBri {
    volume_pct: i32,
    brightness_pct: i32,
    shutdown: bool,
}

struct VolBriWorker {
    state: Arc<(Mutex<PendingVolBri>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl VolBriWorker {
    fn new() -> Self {
        let state = Arc::new((Mutex::new(PendingVolBri::default()), Condvar::new()));
        let worker_state = Arc::clone(&state);

        let handle = thread::spawn(move || {
            let (lock, cvar) = &*worker_state;
            loop {
                let (vol, bri) = {
                    let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while p.volume_pct == 0 && p.brightness_pct == 0 && !p.shutdown {
                        p = cvar.wait(p).unwrap_or_else(|e| e.into_inner());
                    }
                    if p.shutdown {
                        break;
                    }
                    (
                        std::mem::take(&mut p.volume_pct),
                        std::mem::take(&mut p.brightness_pct),
                    )
                };

                if vol != 0 {
                    let mag = vol.unsigned_abs();
                    let arg = if vol > 0 {
                        format!("{mag}%+")
                    } else {
                        format!("{mag}%-")
                    };
                    let _ = Command::new("wpctl")
                        .args(["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", &arg])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }

                if bri != 0 {
                    let mag = bri.unsigned_abs();
                    let arg = if bri > 0 {
                        format!("+{mag}%")
                    } else {
                        format!("{mag}%-")
                    };
                    let _ = Command::new("brightnessctl")
                        .args(["set", &arg])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }

                thread::sleep(Duration::from_millis(20));
            }
        });

        Self {
            state,
            handle: Some(handle),
        }
    }

    fn add_volume(&self, pct: i32) {
        let (lock, cvar) = &*self.state;
        let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
        p.volume_pct = p.volume_pct.saturating_add(pct);
        cvar.notify_one();
    }

    fn add_brightness(&self, pct: i32) {
        let (lock, cvar) = &*self.state;
        let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
        p.brightness_pct = p.brightness_pct.saturating_add(pct);
        cvar.notify_one();
    }
}

impl Drop for VolBriWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut p = lock.lock().unwrap_or_else(|e| e.into_inner());
            p.shutdown = true;
            cvar.notify_one();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

enum CommandMsg {
    Gesture(GestureEvent),
    ReloadConfig(Box<AppConfig>),
}

/// Dedicated worker for `Keys`, `Hyprctl`, `Exec`, and `PerApp` resolution so the main
/// `evdev` read/forward loop NEVER blocks. Uses a bounded channel and in-place child reaping
/// (no unbounded OS thread spawning).
struct CommandWorker {
    tx: Option<mpsc::SyncSender<CommandMsg>>,
    handle: Option<JoinHandle<()>>,
}

fn reap_children(children: &mut Vec<Child>) {
    children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
}

impl CommandWorker {
    fn new(
        mut config: AppConfig,
        mut keyboard: Option<VirtualKeyboard>,
        vol_bri: Arc<VolBriWorker>,
        seek: Arc<SeekPipeline>,
        dry_run: bool,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<CommandMsg>(COMMAND_QUEUE_BOUND);

        let handle = thread::spawn(move || {
            let mut cached_class: Option<(Option<String>, Instant)> = None;
            let mut spawned_children: Vec<Child> = Vec::new();

            while let Ok(msg) = rx.recv() {
                reap_children(&mut spawned_children);

                let event = match msg {
                    CommandMsg::ReloadConfig(new_cfg) => {
                        config = *new_cfg;
                        cached_class = None;
                        continue;
                    }
                    CommandMsg::Gesture(ev) => ev,
                };

                let binding: Option<&Binding> = match event {
                    GestureEvent::SlideStep {
                        edge, direction, ..
                    }
                    | GestureEvent::Swipe { edge, direction } => {
                        config.binding_for(edge, direction)
                    }
                    GestureEvent::Tap { edge, zone } => config.tap_binding_for(edge, zone, false),
                    GestureEvent::DoubleTap { edge, zone } => {
                        config.tap_binding_for(edge, zone, true)
                    }
                };

                let Some(binding) = binding else {
                    continue;
                };

                let active_class = match binding {
                    Binding::PerApp { .. } => {
                        let now = Instant::now();
                        let fresh = cached_class.as_ref().and_then(|(cls, t)| {
                            if now.saturating_duration_since(*t).as_millis() as u64
                                <= ACTIVE_CLASS_CACHE_MS
                            {
                                Some(cls.clone())
                            } else {
                                None
                            }
                        });
                        match fresh {
                            Some(c) => c,
                            None => {
                                let c = hyprland::active_window_class();
                                cached_class = Some((c.clone(), now));
                                c
                            }
                        }
                    }
                    Binding::Direct(_) => None,
                };

                let Some(action) = binding.resolve(active_class.as_deref()).cloned() else {
                    continue;
                };

                if dry_run {
                    println!(
                        "[DRY-RUN] {event:?} (app={:?}) -> {action:?}",
                        active_class.as_deref().unwrap_or("*")
                    );
                    continue;
                }

                match action {
                    ActionSpec::Noop { .. } => {}
                    ActionSpec::Volume { volume } => vol_bri.add_volume(volume),
                    ActionSpec::Brightness { brightness } => vol_bri.add_brightness(brightness),
                    ActionSpec::Seek { seek: secs } => seek.add_seek(secs),
                    ActionSpec::Exec { exec } => {
                        if let Some((prog, args)) = exec.split_first() {
                            match Command::new(prog)
                                .args(args)
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .spawn()
                            {
                                Ok(child) => {
                                    if spawned_children.len() < MAX_TRACKED_CHILDREN {
                                        spawned_children.push(child);
                                    }
                                }
                                Err(e) => eprintln!("Failed to spawn {prog}: {e}"),
                            }
                        }
                    }
                    ActionSpec::Keys { keys } => {
                        let mut parsed = Vec::with_capacity(keys.len());
                        let mut ok = true;
                        for name in &keys {
                            match parse_key(name) {
                                Some(k) => parsed.push(k),
                                None => {
                                    eprintln!("Unknown key name in config: {name}");
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            if let Some(kb) = keyboard.as_mut() {
                                if let Err(e) = kb.send_combo(&parsed) {
                                    eprintln!("Failed to emit key combo {keys:?}: {e}");
                                }
                            }
                        }
                    }
                    ActionSpec::Hyprctl { hyprctl } => {
                        if let Err(e) = hyprland::dispatch(&hyprctl) {
                            eprintln!("Hyprland dispatch '{hyprctl}' failed: {e}");
                        }
                    }
                }
            }

            reap_children(&mut spawned_children);
        });

        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn try_send(&self, msg: CommandMsg) {
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(msg);
        }
    }

    fn send_reload(&self, cfg: AppConfig) {
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(CommandMsg::ReloadConfig(Box::new(cfg)));
        }
    }
}

impl Drop for CommandWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub struct ActionRunner {
    cmd_worker: CommandWorker,
}

impl ActionRunner {
    pub fn new(config: AppConfig, keyboard: Option<VirtualKeyboard>, dry_run: bool) -> Self {
        let vol_bri = Arc::new(VolBriWorker::new());
        let seek = Arc::new(SeekPipeline::new());
        let cmd_worker = CommandWorker::new(config, keyboard, vol_bri, seek, dry_run);
        Self { cmd_worker }
    }

    /// Always O(1) non-blocking bounded push — never stalls the `evdev` input loop!
    pub fn handle_gesture(&mut self, event: GestureEvent) {
        self.cmd_worker.try_send(CommandMsg::Gesture(event));
    }

    /// Atomically swaps in a freshly reloaded config without restarting workers.
    pub fn reload_config(&self, config: AppConfig) {
        self.cmd_worker.send_reload(config);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_playing_non_kdeconnect_mpris_player() {
        let sample = "kdeconnect.mpris_abc\tPlaying\t0\t0\nfirefox.instance_1\tPaused\t54000000\t260000000\n";
        let snap = parse_playerctl_snapshots(sample).unwrap();
        assert_eq!(snap.instance, "firefox.instance_1");

        let both = "kdeconnect.mpris_abc\tPaused\t0\t\nfirefox.instance_1\tPaused\t54000000\t260000000\n";
        let snap2 = parse_playerctl_snapshots(both).unwrap();
        assert_eq!(snap2.instance, "firefox.instance_1");
        assert_eq!(snap2.pos_sec, 54.0);
        assert_eq!(snap2.len_sec, 260.0);

        let playing = "kdeconnect.mpris_abc\tPaused\t10000000\t120000000\nfirefox.instance_1\tPlaying\t169000000\t260000000\n";
        let snap3 = parse_playerctl_snapshots(playing).unwrap();
        assert_eq!(snap3.instance, "firefox.instance_1");
        assert!(snap3.playing);
        assert_eq!(snap3.pos_sec, 169.0);
        assert_eq!(snap3.len_sec, 260.0);
    }

    #[test]
    fn sanitizes_nan_and_inf_playerctl_fields() {
        let bad = "firefox.instance_1\tPlaying\tNaN\tInf\n";
        let snap = parse_playerctl_snapshots(bad).unwrap();
        assert_eq!(snap.pos_sec, 0.0);
        assert_eq!(snap.len_sec, 0.0);
    }
}
