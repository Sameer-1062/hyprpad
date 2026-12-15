use crate::device::{VIRTUAL_KEYBOARD_NAME, VIRTUAL_TOUCHPAD_NAME};
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AbsoluteAxisType, AttributeSet, Device, EventType, InputEvent, Key, UinputAbsSetup,
};
use std::io;
use std::thread;
use std::time::Duration;

const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;

pub struct VirtualTouchpad {
    dev: VirtualDevice,
    last_emitted_slot: i32,
}

impl VirtualTouchpad {
    pub fn clone_from(src: &Device) -> Result<Self, String> {
        let mut builder = VirtualDeviceBuilder::new()
            .map_err(|e| format!("Failed to open /dev/uinput: {e} (check udev/permissions)"))?
            .name(VIRTUAL_TOUCHPAD_NAME)
            .input_id(src.input_id());

        if let Some(keys) = src.supported_keys() {
            builder = builder
                .with_keys(keys)
                .map_err(|e| format!("Failed to set virtual touchpad keys: {e}"))?;
        }

        if let Some(rel) = src.supported_relative_axes() {
            builder = builder
                .with_relative_axes(rel)
                .map_err(|e| format!("Failed to set virtual touchpad rel axes: {e}"))?;
        }

        if let Some(switches) = src.supported_switches() {
            builder = builder
                .with_switches(switches)
                .map_err(|e| format!("Failed to set virtual touchpad switches: {e}"))?;
        }

        let props = src.properties();
        builder = builder
            .with_properties(props)
            .map_err(|e| format!("Failed to set virtual touchpad properties: {e}"))?;

        if let Some(axes) = src.supported_absolute_axes() {
            let abs_state = src
                .get_abs_state()
                .map_err(|e| format!("Failed to read abs state for cloning: {e}"))?;

            for axis in axes.iter() {
                let info = abs_state[axis.0 as usize];
                let abs_info = AbsInfo::new(
                    info.value,
                    info.minimum,
                    info.maximum,
                    info.fuzz,
                    info.flat,
                    info.resolution,
                );
                let setup = UinputAbsSetup::new(axis, abs_info);
                builder = builder
                    .with_absolute_axis(&setup)
                    .map_err(|e| format!("Failed to set virtual touchpad axis {axis:?}: {e}"))?;
            }
        }

        let dev = builder
            .build()
            .map_err(|e| format!("Failed to create virtual touchpad: {e}"))?;

        Ok(Self {
            dev,
            last_emitted_slot: 0,
        })
    }

    /// Forward one or more SYN_REPORT-delimited frames to the virtual touchpad.
    /// Splits on SYN_REPORT (since `VirtualDevice::emit()` appends SYN_REPORT automatically)
    /// and skips any `SYN_DROPPED` events. Prepends `ABS_MT_SLOT` on the first frame if
    /// `resync_slot` differs from `last_emitted_slot` after swallowed edge gestures.
    pub fn forward_frames(
        &mut self,
        events: &[InputEvent],
        resync_slot: Option<i32>,
    ) -> io::Result<()> {
        let mut need_resync = resync_slot.filter(|&s| s >= 0 && s != self.last_emitted_slot);
        let mut start = 0;

        for (i, ev) in events.iter().enumerate() {
            if ev.event_type() == EventType::SYNCHRONIZATION && ev.code() == SYN_REPORT {
                if i > start {
                    self.emit_frame(&events[start..i], need_resync.take())?;
                }
                start = i + 1;
            }
        }
        if start < events.len() {
            self.emit_frame(&events[start..], need_resync.take())?;
        }
        Ok(())
    }

    fn emit_frame(&mut self, slice: &[InputEvent], prepend_slot: Option<i32>) -> io::Result<()> {
        // Filter out any SYN_DROPPED events before forwarding to uinput
        let has_dropped = slice
            .iter()
            .any(|e| e.event_type() == EventType::SYNCHRONIZATION && e.code() == SYN_DROPPED);

        let starts_with_slot = slice.first().is_some_and(|e| {
            e.event_type() == EventType::ABSOLUTE
                && AbsoluteAxisType(e.code()) == AbsoluteAxisType::ABS_MT_SLOT
        });

        let mut patched = Vec::new();
        let to_emit: &[InputEvent] = if has_dropped || (prepend_slot.is_some() && !starts_with_slot)
        {
            patched.reserve(slice.len() + 1);
            if let (Some(slot), false) = (prepend_slot, starts_with_slot) {
                patched.push(InputEvent::new(
                    EventType::ABSOLUTE,
                    AbsoluteAxisType::ABS_MT_SLOT.0,
                    slot,
                ));
            }
            for &ev in slice {
                if ev.event_type() == EventType::SYNCHRONIZATION && ev.code() == SYN_DROPPED {
                    continue;
                }
                patched.push(ev);
            }
            if patched.is_empty() {
                return Ok(());
            }
            &patched
        } else {
            slice
        };

        self.dev.emit(to_emit)?;

        // Only update slot cache after emit() succeeds
        if let Some(slot) = prepend_slot {
            self.last_emitted_slot = slot;
        }
        for ev in to_emit {
            if ev.event_type() == EventType::ABSOLUTE
                && AbsoluteAxisType(ev.code()) == AbsoluteAxisType::ABS_MT_SLOT
                && ev.value() >= 0
            {
                self.last_emitted_slot = ev.value();
            }
        }
        Ok(())
    }
}

pub struct VirtualKeyboard {
    dev: VirtualDevice,
}

impl VirtualKeyboard {
    pub fn new() -> Result<Self, String> {
        let mut keys = AttributeSet::<Key>::new();
        for code in 1..=248u16 {
            keys.insert(Key::new(code));
        }

        let dev = VirtualDeviceBuilder::new()
            .map_err(|e| format!("Failed to open /dev/uinput for virtual keyboard: {e}"))?
            .name(VIRTUAL_KEYBOARD_NAME)
            .with_keys(&keys)
            .map_err(|e| format!("Failed to register virtual keyboard keys: {e}"))?
            .build()
            .map_err(|e| format!("Failed to build virtual keyboard: {e}"))?;

        Ok(Self { dev })
    }

    /// Press all keys in order, wait briefly for compositor registration, then release in reverse.
    pub fn send_combo(&mut self, keys: &[Key]) -> io::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }

        let press: Vec<InputEvent> = keys
            .iter()
            .map(|&k| InputEvent::new(EventType::KEY, k.0, 1))
            .collect();
        self.dev.emit(&press)?;

        thread::sleep(Duration::from_millis(12));

        let release: Vec<InputEvent> = keys
            .iter()
            .rev()
            .map(|&k| InputEvent::new(EventType::KEY, k.0, 0))
            .collect();
        if let Err(e) = self.dev.emit(&release) {
            // Retry release once so modifier keys never stay stuck
            let _ = self.dev.emit(&release);
            return Err(e);
        }

        Ok(())
    }
}
