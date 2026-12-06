//! Normalized rich tablet frames, independent of any UI toolkit.
mod adapter;
pub use adapter::{ForceAngle, PadAction, PadInput, RawPen};
use folio_document::{Point, StrokePoint};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Tablet,
    Mouse,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Pen,
    Eraser,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Hover,
    Down,
    Move,
    Up,
    Leave,
    Cancel,
}
#[derive(Clone, Copy, Debug)]
pub struct PenEvent {
    pub device: Device,
    pub tool: Tool,
    pub phase: Phase,
    pub position: Point,
    pub pressure: f32,
    pub tilt_x: f32,
    pub tilt_y: f32,
    pub buttons: u32,
    pub timestamp: u64,
}
impl PenEvent {
    pub fn sample(self, position: Point) -> StrokePoint {
        let pressure = if self.pressure.is_finite() {
            self.pressure.clamp(0., 1.)
        } else {
            0.5
        };
        let tilt_x = if self.tilt_x.is_finite() {
            self.tilt_x.clamp(-90., 90.)
        } else {
            0.
        };
        let tilt_y = if self.tilt_y.is_finite() {
            self.tilt_y.clamp(-90., 90.)
        } else {
            0.
        };
        StrokePoint {
            x: position.x,
            y: position.y,
            pressure,
            tilt_x,
            tilt_y,
            timestamp: self.timestamp,
            buttons: self.buttons,
        }
    }
}
/// Platform timestamps wrap at u32 milliseconds. Extend monotonically without
/// inventing timing from render frames, including near the 49-day wrap boundary,
/// and without corrupting the epoch on synthetic `0` or slightly out-of-order events.
#[derive(Default)]
pub struct TimestampExtender {
    last: Option<u32>,
    epoch: u64,
}
impl TimestampExtender {
    pub fn extend(&mut self, time: u32) -> u64 {
        let Some(last) = self.last else {
            self.last = Some(time);
            return time as u64;
        };
        // Synthetic leave/cancel/up events (e.g. Windows pen cancel, Wayland tool
        // removal) report `0`. Treat `0` as missing unless `last` is right next to wrap.
        if time == 0 && last < u32::MAX - 60_000 {
            return self.epoch + last as u64;
        }
        let delta = time.wrapping_sub(last) as i32;
        if delta < 0 {
            // Clamp out-of-order backward jitter without rewinding across a wrap.
            return self.epoch + last as u64;
        }
        if time < last {
            self.epoch += 1u64 << 32;
        }
        self.last = Some(time);
        self.epoch + time as u64
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wraps() {
        let mut t = TimestampExtender::default();
        assert_eq!(t.extend(u32::MAX - 1), u32::MAX as u64 - 1);
        assert_eq!(t.extend(2), (1u64 << 32) + 2);
        let mut jitter = TimestampExtender::default();
        assert_eq!(jitter.extend(1000), 1000);
        // Zero timestamp from drivers that omit it must not trigger a 49.7-day wrap.
        assert_eq!(jitter.extend(0), 1000);
        // Out-of-order jitter must not double-wrap.
        assert_eq!(jitter.extend(990), 1000);
    }
}
