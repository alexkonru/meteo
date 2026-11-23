use embassy_time::{Duration, Instant};
use esp_hal::delay::Delay;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_hal::Blocking;

pub const DEFAULT_SWAP_XY: bool = true;

fn unpack_xpt2046(frame: &[u8; 3]) -> u16 {
    ((((frame[1] as u16) << 8) | (frame[2] as u16)) >> 3) & 0x0FFF
}

#[derive(Debug, Clone, Copy)]
pub struct TouchCalibration {
    pub raw_min_x: u16,
    pub raw_max_x: u16,
    pub raw_min_y: u16,
    pub raw_max_y: u16,
    pub swap_xy: bool,
    pub invert_x: bool,
    pub invert_y: bool,
}

impl Default for TouchCalibration {
    fn default() -> Self {
        Self {
            raw_min_x: 240,
            raw_max_x: 3860,
            raw_min_y: 240,
            raw_max_y: 3860,
            swap_xy: DEFAULT_SWAP_XY,
            invert_x: true,
            invert_y: true,
        }
    }
}

impl TouchCalibration {
    pub fn map(&self, raw_x: u16, raw_y: u16) -> (u16, u16) {
        let (rx, ry) = if self.swap_xy {
            (raw_y, raw_x)
        } else {
            (raw_x, raw_y)
        };
        let mut x = normalize(rx, self.raw_min_x, self.raw_max_x, 480);
        let mut y = normalize(ry, self.raw_min_y, self.raw_max_y, 320);
        if self.invert_x {
            x = 479u16.saturating_sub(x);
        }
        if self.invert_y {
            y = 319u16.saturating_sub(y);
        }
        (x, y)
    }
}

fn normalize(value: u16, min: u16, max: u16, size: u16) -> u16 {
    if max <= min {
        return 0;
    }
    let clamped = value.clamp(min, max);
    let scaled = (clamped - min) as u32 * (size - 1) as u32 / (max - min) as u32;
    scaled.min((size - 1) as u32) as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchPoint {
    pub raw_x: u16,
    pub raw_y: u16,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchEvent {
    Tap(TouchPoint),
    SwipeLeft,
    SwipeRight,
}

pub struct Touch {
    spi: Spi<'static, Blocking>,
    cs: Output<'static>,
    irq: Input<'static>,
    calibration: TouchCalibration,
    pressed: bool,
    start: Option<TouchPoint>,
    last: Option<TouchPoint>,
    previous: Option<TouchPoint>,
    last_sample: Instant,
    release_started: Option<Instant>,
    last_swipe: Option<Instant>,
    last_diag: Option<Instant>,
    down_logged: bool,
    swipe_fired: bool,
    delay: Delay,
}

impl Touch {
    pub fn new(
        spi: esp_hal::peripherals::SPI3<'static>,
        sck: esp_hal::peripherals::GPIO7<'static>,
        mosi: esp_hal::peripherals::GPIO8<'static>,
        miso: esp_hal::peripherals::GPIO13<'static>,
        cs: esp_hal::peripherals::GPIO16<'static>,
        irq: esp_hal::peripherals::GPIO17<'static>,
    ) -> Self {
        Self {
            spi: Spi::new(
                spi,
                SpiConfig::default()
                    .with_frequency(Rate::from_mhz(1))
                    .with_mode(Mode::_0),
            )
            .unwrap()
            .with_sck(sck)
            .with_mosi(mosi)
            .with_miso(miso),
            cs: Output::new(cs, Level::High, OutputConfig::default()),
            irq: Input::new(irq, InputConfig::default().with_pull(Pull::Up)),
            calibration: TouchCalibration::default(),
            pressed: false,
            start: None,
            last: None,
            previous: None,
            last_sample: Instant::now(),
            release_started: None,
            last_swipe: None,
            last_diag: None,
            down_logged: false,
            swipe_fired: false,
            delay: Delay::new(),
        }
    }

    pub fn calibration(&self) -> TouchCalibration {
        self.calibration
    }

    fn read_channel(&mut self, cmd: u8) -> u16 {
        let mut buf = [cmd, 0x00, 0x00];
        self.cs.set_low();
        self.delay.delay_micros(15);
        let _ = self.spi.transfer(&mut buf);
        self.cs.set_high();
        self.delay.delay_micros(10);
        unpack_xpt2046(&buf)
    }

    fn read_raw(&mut self) -> (u16, u16) {
        let x = self.read_channel(0xD0);
        let y = self.read_channel(0x90);
        (x, y)
    }

    fn read_z1(&mut self) -> u16 {
        self.read_channel(0xB0)
    }

    pub fn probe(&mut self) -> (bool, u16, u16, u16) {
        let irq_low = self.irq.is_low();
        let z1 = self.read_z1();
        let (raw_x, raw_y) = self.read_raw();
        (irq_low, z1, raw_x, raw_y)
    }

    fn sample_median(&mut self) -> Option<(u16, u16)> {
        let mut xs = [0u16; 7];
        let mut ys = [0u16; 7];
        let mut count = 0usize;
        for _ in 0..7 {
            let (x, y) = self.read_raw();
            if !(20..=4075).contains(&x) || !(20..=4075).contains(&y) {
                continue;
            }
            xs[count] = x;
            ys[count] = y;
            count += 1;
        }
        if count < 3 {
            return None;
        }
        xs[..count].sort_unstable();
        ys[..count].sort_unstable();
        let mid = count / 2;
        if xs[mid + 1] - xs[mid - 1] > 400 || ys[mid + 1] - ys[mid - 1] > 400 {
            return None;
        }
        Some((xs[mid], ys[mid]))
    }

    fn sample_point(&mut self) -> Option<TouchPoint> {
        let (raw_x, raw_y) = self.sample_median()?;
        let (x, y) = self.calibration.map(raw_x, raw_y);
        Some(TouchPoint { raw_x, raw_y, x, y })
    }

    pub fn poll(&mut self) -> Option<TouchEvent> {
        let now = Instant::now();
        let irq_low = self.irq.is_low();
        let touched = irq_low;
        if !touched {
            self.down_logged = false;
            if self.release_started.is_none() {
                self.release_started = Some(now);
            }
            if self.pressed
                && self
                    .release_started
                    .is_some_and(|started| now - started >= Duration::from_millis(25))
            {
                let start = self.start.take();
                let end = self
                    .previous
                    .filter(|point| Some(*point) != start)
                    .or(self.last)
                    .or(start);
                let swipe_already_fired = self.swipe_fired;
                self.start = None;
                self.last = None;
                self.previous = None;
                self.pressed = false;
                self.release_started = None;
                self.swipe_fired = false;
                if let (Some(start), Some(end)) = (start, end) {
                    let dx = end.x as i32 - start.x as i32;
                    let dy = end.y as i32 - start.y as i32;
                    if swipe_already_fired {
                        crate::uart_println(format_args!(
                            "touch: up irq_low={} dx={} dy={} -> None (swipe already fired)",
                            irq_low, dx, dy
                        ));
                        return None;
                    }
                    let near_arrow = start.x < 60 || start.x >= 420;
                    let min_swipe = if near_arrow { 70 } else { 35 };
                    if dx.abs() >= min_swipe && dx.abs() > dy.abs() {
                        let cooldown = Duration::from_millis(180);
                        if self
                            .last_swipe
                            .is_some_and(|at| now.saturating_duration_since(at) < cooldown)
                        {
                            crate::uart_println(format_args!(
                                "touch: up irq_low={} dx={} dy={} -> None",
                                irq_low, dx, dy
                            ));
                            return None;
                        }
                        self.last_swipe = Some(now);
                        if dx < 0 {
                            crate::uart_println(format_args!(
                                "touch: up irq_low={} dx={} dy={} -> SwipeLeft",
                                irq_low, dx, dy
                            ));
                            return Some(TouchEvent::SwipeLeft);
                        }
                        crate::uart_println(format_args!(
                            "touch: up irq_low={} dx={} dy={} -> SwipeRight",
                            irq_low, dx, dy
                        ));
                        return Some(TouchEvent::SwipeRight);
                    }
                    crate::uart_println(format_args!(
                        "touch: up irq_low={} dx={} dy={} -> Tap",
                        irq_low, dx, dy
                    ));
                    return Some(TouchEvent::Tap(start));
                }
                crate::uart_println(format_args!(
                    "touch: up irq_low={} dx=0 dy=0 -> None",
                    irq_low
                ));
            }
            return None;
        }

        self.release_started = None;
        if !self.pressed {
            if let Some(point) = self.sample_point() {
                if !self.down_logged {
                    crate::uart_println(format_args!(
                        "touch: down irq_low={} raw=({}, {}) px=({}, {})",
                        irq_low, point.raw_x, point.raw_y, point.x, point.y
                    ));
                    self.down_logged = true;
                }
                self.start = Some(point);
                self.last = Some(point);
                self.previous = None;
                self.last_sample = now;
                self.swipe_fired = false;
                self.pressed = true;
            } else if irq_low
                && self.last_diag.is_none_or(|at| {
                    now.saturating_duration_since(at) >= Duration::from_millis(500)
                })
            {
                let (rx, ry) = self.read_raw();
                crate::uart_println(format_args!(
                    "touch: diag rejected irq_low={} raw=({}, {})",
                    irq_low, rx, ry
                ));
                self.last_diag = Some(now);
            }
            return None;
        }

        if now - self.last_sample >= Duration::from_millis(10) {
            if let Some(point) = self.sample_point() {
                self.previous = self.last;
                self.last = Some(point);
                if !self.swipe_fired {
                    if let (Some(start), Some(last)) = (self.start, self.last) {
                        let dx = last.x as i32 - start.x as i32;
                        let dy = last.y as i32 - start.y as i32;
                        if dx.abs() >= 85 && dx.abs() > dy.abs() * 2 {
                            self.swipe_fired = true;
                            self.last_swipe = Some(now);
                            if dx < 0 {
                                crate::uart_println(format_args!(
                                    "touch: swipe irq_low={} dx={} dy={} -> SwipeLeft",
                                    irq_low, dx, dy
                                ));
                                return Some(TouchEvent::SwipeLeft);
                            }
                            crate::uart_println(format_args!(
                                "touch: swipe irq_low={} dx={} dy={} -> SwipeRight",
                                irq_low, dx, dy
                            ));
                            return Some(TouchEvent::SwipeRight);
                        }
                    }
                }
            }
            self.last_sample = now;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{unpack_xpt2046, TouchCalibration};

    #[test]
    fn xpt2046_sample_is_unpacked_with_three_bit_shift() {
        assert_eq!(unpack_xpt2046(&[0x00, 0x3D, 0x18]), 1955);
    }

    #[test]
    fn default_calibration_maps_bottom_right_to_bottom_right() {
        let mapped = TouchCalibration::default().map(364, 440);
        assert_eq!(mapped, (453, 309));
    }
}
