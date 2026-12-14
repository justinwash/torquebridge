//! GTA VI under larp (reLarper): the game has no force feedback, so larp
//! sends the player's car motion over localhost UDP (`LARP_CAR_UDP`, 64-byte
//! `LRPC` packets) and this frontend makes the wheel's forces from it,
//! straight to wheel commands (the Forza packet translation in
//! `effect_engine` does not apply; the profile's Calibration gains do).
//!
//! The model, all from the profile's `Larp` section:
//! - spring: centering that firms up with speed; its center moves toward
//!   countersteer as the car slides (front tyres align with the direction
//!   of travel), so the wheel catches a slide by itself;
//! - damper: firms up with speed;
//! - constant: centering that builds within a few degrees of center and
//!   firms up with speed (the spring alone is a slope over the whole 900
//!   degrees, so nearly nothing near center: 2026-12-13, "a dead zone");
//!   cornering weight, toward center by where the wheel is (read
//!   here, not through the game) times sideways g, as tyres pull the wheel
//!   straight; zero at center, so the game's lag cannot throw the wheel
//!   across it (2026-12-13: a push by sideways g alone swung the wheel side
//!   to side every 0.7 s after a turn); and an optional push toward the
//!   slide;
//! - sine: the strongest of the game's pad rumble, a jolt on impacts and
//!   landings (a sudden change of speed, in g), and road texture (the car's
//!   vertical motion);
//! - on foot, paused or no packets: a light spring only.

use crate::config::CalibrationConfig;
use crate::core::domain::{
    ConditionCommand, ConstantCommand, EffectKind, EffectMetadata, PeriodicCommand, WheelCommand,
};
use crate::frontends::forza_vjoy::RuntimeUpdate;
use serde::{Deserialize, Serialize};
use std::net::UdpSocket;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct LarpConfig {
    /// Take forces from larp instead of a game's vJoy packets.
    pub enabled: bool,
    /// The UDP port larp sends to (`LARP_CAR_UDP`), on 127.0.0.1.
    pub port: u16,
    /// Speed (m/s) at which the speed-dependent parts are full.
    pub full_speed_mps: f32,
    /// Spring coefficient (0-1 of full) standing still and added at full speed.
    pub spring_base: f32,
    pub spring_speed: f32,
    /// Spring saturation (0-1): the most force the spring gives.
    pub spring_saturation: f32,
    pub damper_base: f32,
    pub damper_speed: f32,
    /// How far the spring's center moves per degree of slide, as a part of
    /// the wheel's half travel (0.025: 40 degrees of slide is full lock).
    pub slide_center_per_deg: f32,
    /// The most the center moves (0-1 of half travel).
    pub slide_center_max: f32,
    /// Constant push toward the slide at `slide_full_deg` (0-1 of full force).
    pub slide_push: f32,
    pub slide_full_deg: f32,
    /// Below this speed (m/s) no slide is worked out; it fades in over the
    /// next 2 m/s.
    pub slide_min_speed_mps: f32,
    /// Rumble as vibration: strength (0-1) at full rumble, and the period of
    /// the low and high motor (ms).
    pub rumble_gain: f32,
    pub rumble_low_period_ms: i32,
    pub rumble_high_period_ms: i32,
    /// Constant force toward center (0-1 of full) at `corner_full_g` of
    /// sideways acceleration with the wheel `corner_band` (0-1 of half
    /// travel) or more off center: the wheel weighs more in a hard corner.
    pub corner_weight: f32,
    pub corner_full_g: f32,
    pub corner_band: f32,
    /// Constant force toward center (0-1 of full) with the wheel
    /// `center_band` (0-1 of half travel) or more off center: `center_base`
    /// standing still, plus `center_speed` at full speed.
    pub center_base: f32,
    pub center_speed: f32,
    pub center_band: f32,
    /// Impacts and landings: a change of speed between frames past
    /// `jolt_from_g` starts a jolt, full at `jolt_full_g`; it dies away over
    /// about `jolt_ms`, as vibration of `jolt_period_ms`.
    pub jolt_gain: f32,
    pub jolt_from_g: f32,
    pub jolt_full_g: f32,
    pub jolt_ms: f32,
    pub jolt_period_ms: i32,
    /// Road texture from the car's vertical motion, as `jolt_*` but small.
    pub texture_gain: f32,
    pub texture_from_g: f32,
    pub texture_full_g: f32,
    pub texture_ms: f32,
    pub texture_period_ms: i32,
    /// Spring when not at the wheel (on foot, paused, no packets).
    pub idle_spring: f32,
    /// A CSV file each game frame is written to (time, speeds, turn rate,
    /// the stick the game got, the wheel's position), anew at each start of
    /// the bridge; empty: none.
    pub log_file: String,
    /// Flip the direction of the slide center and push (if the wheel turns
    /// into the slide the wrong way). Cornering weight is not flipped: its
    /// direction was felt on the wheel (2026-12-13).
    pub invert: bool,
}

impl Default for LarpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 47820,
            full_speed_mps: 30.0,
            spring_base: 0.15,
            spring_speed: 0.35,
            spring_saturation: 0.4,
            damper_base: 0.08,
            damper_speed: 0.3,
            slide_center_per_deg: 0.025,
            slide_center_max: 0.6,
            slide_push: 0.0,
            slide_full_deg: 20.0,
            slide_min_speed_mps: 3.0,
            rumble_gain: 0.35,
            rumble_low_period_ms: 60,
            rumble_high_period_ms: 25,
            corner_weight: 0.35,
            corner_full_g: 0.8,
            corner_band: 0.1,
            center_base: 0.05,
            center_speed: 0.25,
            center_band: 0.08,
            jolt_gain: 0.7,
            jolt_from_g: 2.5,
            jolt_full_g: 12.0,
            jolt_ms: 180.0,
            jolt_period_ms: 45,
            texture_gain: 0.15,
            texture_from_g: 0.3,
            texture_full_g: 2.0,
            texture_ms: 80.0,
            texture_period_ms: 20,
            idle_spring: 0.1,
            log_file: String::new(),
            invert: false,
        }
    }
}

/// larp's packet (see reLarper `crates/larp-hle/src/carstate.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CarState {
    pub flags: u8,
    pub seat: u8,
    pub vehicle_type: u32,
    pub seq: u32,
    pub t_us: u64,
    pub speed_fwd: f32,
    pub speed_right: f32,
    pub speed_up: f32,
    pub yaw_rate: f32,
    pub accel_fwd: f32,
    pub accel_right: f32,
    pub rumble_low: f32,
    pub rumble_high: f32,
    pub steer: f32,
    pub frame_dt: f32,
}

pub const PLAYING: u8 = 1;
pub const SEATED: u8 = 2;
pub const AT_WHEEL: u8 = 4;
/// The packet carries a new game frame (not a heartbeat).
pub const FRESH: u8 = 8;

impl CarState {
    pub fn parse(b: &[u8]) -> Option<CarState> {
        if b.len() < 64 || &b[0..4] != b"LRPC" || u16::from_le_bytes([b[4], b[5]]) != 1 {
            return None;
        }
        let f = |i: usize| f32::from_le_bytes(b[24 + i * 4..28 + i * 4].try_into().unwrap());
        let s = CarState {
            flags: b[6],
            seat: b[7],
            vehicle_type: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            seq: u32::from_le_bytes(b[12..16].try_into().unwrap()),
            t_us: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            speed_fwd: f(0),
            speed_right: f(1),
            speed_up: f(2),
            yaw_rate: f(3),
            accel_fwd: f(4),
            accel_right: f(5),
            rumble_low: f(6),
            rumble_high: f(7),
            steer: f(8),
            frame_dt: f(9),
        };
        let floats = [
            s.speed_fwd, s.speed_right, s.speed_up, s.yaw_rate, s.accel_fwd, s.accel_right,
            s.rumble_low, s.rumble_high, s.steer, s.frame_dt,
        ];
        floats.iter().all(|v| v.is_finite()).then_some(s)
    }

    pub fn at_wheel(&self) -> bool {
        self.flags & (PLAYING | AT_WHEEL) == PLAYING | AT_WHEEL
    }
}

/// The forces for one moment, before calibration: coefficients and
/// saturations 0 to 1, center and constant -1 to 1, rumble 0 to 1.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Forces {
    pub spring: f32,
    pub spring_saturation: f32,
    pub spring_center: f32,
    pub damper: f32,
    pub constant: f32,
    pub rumble: f32,
    pub rumble_period_ms: i32,
}

/// The body's slide angle in degrees: positive when the car moves to the
/// right of where its nose points (its rear stepping out to the left).
pub fn slide_deg(state: &CarState) -> f32 {
    state.speed_right.atan2(state.speed_fwd.abs()).to_degrees()
}

const G: f32 = 9.81;

/// Impacts and road feel from the change between frames, each 0 to 1 and
/// dying away between packets.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Shocks {
    pub jolt: f32,
    pub texture: f32,
}

fn ramp(v: f32, from: f32, full: f32) -> f32 {
    ((v - from) / (full - from).max(0.01)).clamp(0.0, 1.0)
}

#[derive(Debug, Default)]
pub struct ShockTracker {
    last: Option<CarState>,
    pub shocks: Shocks,
}

impl ShockTracker {
    /// A packet: a fresh frame at the wheel is compared with the last one.
    pub fn feed(&mut self, s: &CarState, c: &LarpConfig) {
        if !s.at_wheel() {
            self.last = None;
            return;
        }
        if s.flags & FRESH == 0 {
            return;
        }
        if let Some(p) = self.last {
            let dt_us = s.t_us.saturating_sub(p.t_us);
            if (1_000..=200_000).contains(&dt_us) {
                let dt = dt_us as f32 * 1e-6;
                let horizontal = (s.speed_fwd - p.speed_fwd).hypot(s.speed_right - p.speed_right) / dt / G;
                let vertical = (s.speed_up - p.speed_up).abs() / dt / G;
                let jolt = ramp(horizontal.max(vertical), c.jolt_from_g, c.jolt_full_g);
                let texture = ramp(vertical, c.texture_from_g, c.texture_full_g);
                self.shocks.jolt = self.shocks.jolt.max(jolt);
                self.shocks.texture = self.shocks.texture.max(texture);
            }
        }
        self.last = Some(*s);
    }

    /// Time passing: each dies away over its time.
    pub fn decay(&mut self, elapsed: Duration, c: &LarpConfig) {
        let ms = elapsed.as_secs_f32() * 1000.0;
        self.shocks.jolt *= (-ms / c.jolt_ms.max(1.0)).exp();
        self.shocks.texture *= (-ms / c.texture_ms.max(1.0)).exp();
    }
}

/// `wheel`: the wheel's position, -1 (full left) to 1 (full right) of its
/// travel, read by the bridge; `None` while it cannot be read.
pub fn forces(state: Option<&CarState>, shocks: Shocks, wheel: Option<f32>, c: &LarpConfig) -> Forces {
    let idle = Forces {
        spring: c.idle_spring,
        spring_saturation: c.spring_saturation,
        ..Forces::default()
    };
    let Some(s) = state.filter(|s| s.at_wheel()) else {
        return idle;
    };
    let speed = s.speed_fwd.abs();
    let sf = (speed / c.full_speed_mps.max(1.0)).clamp(0.0, 1.0);
    let fade = ((speed - c.slide_min_speed_mps) / 2.0).clamp(0.0, 1.0);
    let slide = slide_deg(s) * fade;
    let sign = if c.invert { -1.0 } else { 1.0 };
    let rumble = s.rumble_low.max(s.rumble_high).clamp(0.0, 1.0);
    let rumble_period_ms = if s.rumble_low >= s.rumble_high {
        c.rumble_low_period_ms
    } else {
        c.rumble_high_period_ms
    };
    // The strongest vibration wins the one sine effect, with its period.
    let (vibration, period) = [
        (rumble * c.rumble_gain, rumble_period_ms),
        (shocks.jolt * c.jolt_gain, c.jolt_period_ms),
        (shocks.texture * c.texture_gain, c.texture_period_ms),
    ]
    .into_iter()
    .fold((0.0, rumble_period_ms), |best, v| if v.0 > best.0 { v } else { best });
    let push = c.slide_push * (slide / c.slide_full_deg.max(1.0)).clamp(-1.0, 1.0);
    let spring_center =
        sign * (slide * c.slide_center_per_deg).clamp(-c.slide_center_max, c.slide_center_max);
    // The tyres pull the wheel toward where the spring centers, harder the
    // harder the car corners.
    let load = (s.accel_right.abs() / (c.corner_full_g.max(0.1) * G)).clamp(0.0, 1.0);
    let toward_center = |weight: f32, band: f32| {
        wheel.map_or(0.0, |pos| -weight * ((pos - spring_center) / band.max(0.01)).clamp(-1.0, 1.0))
    };
    let corner = toward_center(c.corner_weight * load, c.corner_band);
    let centering = toward_center(c.center_base + c.center_speed * sf, c.center_band);
    Forces {
        spring: (c.spring_base + c.spring_speed * sf).clamp(0.0, 1.0),
        spring_saturation: c.spring_saturation.clamp(0.0, 1.0),
        spring_center,
        damper: (c.damper_base + c.damper_speed * sf).clamp(0.0, 1.0),
        constant: (centering + corner + sign * push).clamp(-1.0, 1.0),
        rumble: vibration.clamp(0.0, 1.0),
        rumble_period_ms: period,
    }
}

fn metadata() -> EffectMetadata {
    EffectMetadata {
        duration_ms: -1,
        gain: 10_000,
        raw_gain: 255,
        direction: 0,
        sample_period: 0,
        trigger_button: -1,
        trigger_repeat_interval: 0,
    }
}

fn k(v: f32) -> i32 {
    (v * 10_000.0).round().clamp(-10_000.0, 10_000.0) as i32
}

/// DirectInput's constant force on the FFBeast pushes toward the axis' low
/// end for a positive magnitude (felt 2026-12-13: cornering weight pulled
/// into turns), the opposite of the condition's center offset, so
/// [`Forces::constant`] (positive to the right) goes out negated.
const CONSTANT_SIGN: f32 = -1.0;

/// Wheel commands for `f`, with the profile's Calibration gains.
pub fn commands(f: &Forces, cal: &CalibrationConfig) -> Vec<WheelCommand> {
    let out = cal.output_gain.clamp(0.0, 2.0);
    let spring = f.spring * out * cal.spring_gain.clamp(0.0, 2.0);
    let damper = f.damper * out * cal.damper_gain.clamp(0.0, 2.0);
    let condition = |kind, coefficient: f32, saturation: f32, center: f32| {
        WheelCommand::Condition(ConditionCommand {
            metadata: metadata(),
            kind,
            dead_band: 0,
            center_point_offset: k(center) as i16,
            positive_coefficient: k(coefficient),
            negative_coefficient: k(coefficient),
            positive_saturation: k(saturation),
            negative_saturation: k(saturation),
        })
    };
    vec![
        condition(
            EffectKind::Spring,
            spring,
            (f.spring_saturation * out).min(1.0),
            f.spring_center,
        ),
        condition(EffectKind::Damper, damper, 1.0, 0.0),
        WheelCommand::Constant(ConstantCommand {
            metadata: metadata(),
            magnitude: k(CONSTANT_SIGN * f.constant * out * cal.const_gain.clamp(0.0, 2.0)),
        }),
        WheelCommand::Periodic(PeriodicCommand {
            metadata: metadata(),
            magnitude: k(f.rumble * out * cal.sine_gain.clamp(0.0, 2.0)),
            offset: 0,
            period: f.rumble_period_ms.max(5),
            phase: 0,
        }),
    ]
}

/// No packet for this long: larp or the game is gone, the wheel idles.
const STALE: Duration = Duration::from_millis(250);
/// The commands are sent again at least this often even when unchanged.
const REFRESH: Duration = Duration::from_millis(250);
/// ... and no more often than this (jolts change them at every poll).
const MIN_GAP: Duration = Duration::from_millis(15);

pub struct LarpRuntime {
    socket: UdpSocket,
    config: LarpConfig,
    calibration: CalibrationConfig,
    state: Option<(CarState, Instant)>,
    sent: Option<(Vec<WheelCommand>, Instant)>,
    packets: u64,
    shocks: ShockTracker,
    polled: Option<Instant>,
    wheel: Option<f32>,
    log: Option<FrameLog>,
}

/// `LarpConfig::log_file`, open.
struct FrameLog {
    path: String,
    out: std::io::BufWriter<std::fs::File>,
    flushed: Instant,
}

impl FrameLog {
    fn open(path: &str) -> std::io::Result<FrameLog> {
        use std::io::Write;
        let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
        writeln!(out, "t_s,at_wheel,speed_fwd,speed_right,speed_up,yaw_rate,accel_right,steer,wheel")?;
        Ok(FrameLog { path: path.to_owned(), out, flushed: Instant::now() })
    }

    fn write(&mut self, s: &CarState, wheel: Option<f32>) {
        use std::io::Write;
        let _ = writeln!(
            self.out,
            "{:.3},{},{:.3},{:.3},{:.3},{:.4},{:.3},{:.4},{}",
            s.t_us as f64 * 1e-6,
            s.at_wheel() as u8,
            s.speed_fwd,
            s.speed_right,
            s.speed_up,
            s.yaw_rate,
            s.accel_right,
            s.steer,
            wheel.map_or(String::new(), |w| format!("{w:.4}")),
        );
        if self.flushed.elapsed() >= Duration::from_millis(500) {
            let _ = self.out.flush();
            self.flushed = Instant::now();
        }
    }
}

impl LarpRuntime {
    pub fn bind(config: LarpConfig, calibration: CalibrationConfig) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(("127.0.0.1", config.port))?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            config,
            calibration,
            state: None,
            sent: None,
            packets: 0,
            shocks: ShockTracker::default(),
            polled: None,
            wheel: None,
            log: None,
        }
        .with_log())
    }

    pub fn port(&self) -> u16 {
        self.config.port
    }

    pub fn packets(&self) -> u64 {
        self.packets
    }

    pub fn latest(&self) -> Option<CarState> {
        self.state.map(|(s, _)| s)
    }

    /// The wheel's X as the bridge reads it (WinMM, 0 to 65535).
    pub fn set_wheel(&mut self, x: i32) {
        self.wheel = Some(((x as f32 - 32_767.5) / 32_767.5).clamp(-1.0, 1.0));
    }

    pub fn replace(&mut self, config: LarpConfig, calibration: CalibrationConfig) {
        self.config = config;
        self.calibration = calibration;
        self.sent = None;
        self.open_log();
    }

    fn with_log(mut self) -> Self {
        self.open_log();
        self
    }

    /// Opens `log_file` when it is set and not open yet.
    fn open_log(&mut self) {
        let path = self.config.log_file.trim();
        if path.is_empty() {
            self.log = None;
            return;
        }
        if self.log.as_ref().is_some_and(|l| l.path == path) {
            return;
        }
        self.log = FrameLog::open(path).ok();
    }

    /// Reads every waiting packet, keeps the newest, and returns the wheel
    /// commands when they changed (or are due again).
    pub fn poll(&mut self) -> Option<RuntimeUpdate> {
        let now = Instant::now();
        if let Some(at) = self.polled.replace(now) {
            self.shocks.decay(now - at, &self.config);
        }
        let mut buf = [0u8; 128];
        while let Ok(n) = self.socket.recv(&mut buf) {
            if let Some(s) = CarState::parse(&buf[..n]) {
                self.shocks.feed(&s, &self.config);
                if s.flags & FRESH != 0 {
                    if let Some(log) = self.log.as_mut() {
                        log.write(&s, self.wheel);
                    }
                }
                self.state = Some((s, now));
                self.packets += 1;
            }
        }
        let live = self.state.filter(|(_, at)| at.elapsed() < STALE).map(|(s, _)| s);
        let shocks = if live.is_some() { self.shocks.shocks } else { Shocks::default() };
        let commands = commands(&forces(live.as_ref(), shocks, self.wheel, &self.config), &self.calibration);
        let due = match &self.sent {
            None => true,
            Some((last, at)) => {
                (*last != commands && at.elapsed() >= MIN_GAP) || at.elapsed() >= REFRESH
            }
        };
        if !due {
            return None;
        }
        self.sent = Some((commands.clone(), Instant::now()));
        Some(RuntimeUpdate { updates: Vec::new(), commands })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(flags: u8, fwd: f32, right: f32, rumble: (f32, f32)) -> Vec<u8> {
        moving(flags, 0, [fwd, right, 0.0], 0.0, rumble)
    }

    fn moving(flags: u8, t_us: u64, speed: [f32; 3], accel_right: f32, rumble: (f32, f32)) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(b"LRPC");
        b[4..6].copy_from_slice(&1u16.to_le_bytes());
        b[6] = flags;
        b[16..24].copy_from_slice(&t_us.to_le_bytes());
        let [fwd, right, up] = speed;
        let floats = [fwd, right, up, 0.0, 0.0, accel_right, rumble.0, rumble.1, 0.0, 0.033];
        for (i, v) in floats.iter().enumerate() {
            b[24 + i * 4..28 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    #[test]
    fn parses_larps_packet_and_refuses_others() {
        let s = CarState::parse(&packet(PLAYING | AT_WHEEL, 20.0, 1.0, (0.5, 0.0))).unwrap();
        assert!(s.at_wheel());
        assert_eq!(s.speed_fwd, 20.0);
        assert_eq!(s.rumble_low, 0.5);
        assert!(CarState::parse(&[0u8; 64]).is_none());
        assert!(CarState::parse(&packet(0, 0.0, 0.0, (0.0, 0.0))[..40]).is_none());
    }

    #[test]
    fn idle_without_a_driver() {
        let c = LarpConfig::default();
        let on_foot = CarState::parse(&packet(PLAYING, 1.4, 0.0, (0.0, 0.0))).unwrap();
        assert_eq!(forces(Some(&on_foot), Shocks::default(), None, &c).spring, c.idle_spring);
        assert_eq!(forces(None, Shocks::default(), None, &c).constant, 0.0);
    }

    #[test]
    fn spring_firms_with_speed_and_its_center_follows_the_slide() {
        let c = LarpConfig::default();
        let slow = CarState::parse(&packet(PLAYING | AT_WHEEL, 2.0, 0.0, (0.0, 0.0))).unwrap();
        let fast = CarState::parse(&packet(PLAYING | AT_WHEEL, 30.0, 0.0, (0.0, 0.0))).unwrap();
        assert!(forces(Some(&fast), Shocks::default(), None, &c).spring > forces(Some(&slow), Shocks::default(), None, &c).spring);
        assert_eq!(forces(Some(&fast), Shocks::default(), None, &c).spring_center, 0.0);
        // 10 degrees of slide to the right: center moves right by 0.25.
        let r = 30.0 * 10f32.to_radians().tan();
        let sliding = CarState::parse(&packet(PLAYING | AT_WHEEL, 30.0, r, (0.0, 0.0))).unwrap();
        let f = forces(Some(&sliding), Shocks::default(), None, &c);
        assert!((f.spring_center - 0.25).abs() < 1e-3, "{f:?}");
        let inverted = LarpConfig { invert: true, ..c.clone() };
        assert!((forces(Some(&sliding), Shocks::default(), None, &inverted).spring_center + 0.25).abs() < 1e-3);
        // no slide worked out while barely moving
        let creeping = CarState::parse(&packet(PLAYING | AT_WHEEL, 1.0, 1.0, (0.0, 0.0))).unwrap();
        assert_eq!(forces(Some(&creeping), Shocks::default(), None, &c).spring_center, 0.0);
    }

    #[test]
    fn rumble_picks_the_stronger_motor_period() {
        let c = LarpConfig::default();
        let low = CarState::parse(&packet(PLAYING | AT_WHEEL, 5.0, 0.0, (0.8, 0.2))).unwrap();
        let high = CarState::parse(&packet(PLAYING | AT_WHEEL, 5.0, 0.0, (0.1, 0.6))).unwrap();
        assert_eq!(forces(Some(&low), Shocks::default(), None, &c).rumble_period_ms, c.rumble_low_period_ms);
        assert_eq!(forces(Some(&high), Shocks::default(), None, &c).rumble_period_ms, c.rumble_high_period_ms);
        assert!((forces(Some(&low), Shocks::default(), None, &c).rumble - 0.8 * c.rumble_gain).abs() < 1e-6);
    }

    #[test]
    fn corners_weigh_toward_center_by_where_the_wheel_is() {
        let c = LarpConfig { center_base: 0.0, center_speed: 0.0, ..LarpConfig::default() };
        let s = |a: f32| CarState::parse(&moving(PLAYING | AT_WHEEL, 0, [20.0, 0.0, 0.0], a, (0.0, 0.0))).unwrap();
        let at = |a: f32, wheel: Option<f32>| forces(Some(&s(a)), Shocks::default(), wheel, &c).constant;
        // no sideways g, no wheel reading, or the wheel at center: nothing
        assert_eq!(at(0.0, Some(0.3)), 0.0);
        assert_eq!(at(G, None), 0.0);
        assert_eq!(at(G, Some(0.0)), 0.0);
        // wheel right in a corner: pulled left, full past the band at full g
        assert!((at(G, Some(0.5)) + c.corner_weight).abs() < 1e-5);
        let half = at(0.4 * G, Some(c.corner_band / 2.0));
        assert!((half + c.corner_weight * 0.5 * 0.5).abs() < 1e-5, "{half}");
        // the car still turning right with the wheel back past center (the
        // game's lag): the pull is toward center, now to the right
        assert!(at(G, Some(-0.1)) > 0.0);
        // either way the car turns, only the wheel's side matters
        assert_eq!(at(-G, Some(0.5)), at(G, Some(0.5)));
        let inverted = LarpConfig { invert: true, ..c.clone() };
        assert_eq!(forces(Some(&s(G)), Shocks::default(), Some(0.5), &inverted).constant, at(G, Some(0.5)));
        // to the wheel: negated (DirectInput's constant on the FFBeast)
        let f = Forces { constant: -0.5, ..Forces::default() };
        let sent = commands(&f, &CalibrationConfig::default()).into_iter().find_map(|c| match c {
            WheelCommand::Constant(c) => Some(c.magnitude),
            _ => None,
        });
        assert_eq!(sent, Some(5_000));
    }

    #[test]
    fn centering_builds_near_center_and_firms_with_speed() {
        let c = LarpConfig { corner_weight: 0.0, ..LarpConfig::default() };
        let at = |speed: f32, wheel: f32| {
            let s = CarState::parse(&moving(PLAYING | AT_WHEEL, 0, [speed, 0.0, 0.0], 0.0, (0.0, 0.0))).unwrap();
            forces(Some(&s), Shocks::default(), Some(wheel), &c).constant
        };
        assert_eq!(at(30.0, 0.0), 0.0);
        // half the band off center at full speed: half the weight, pulled back
        assert!((at(30.0, c.center_band / 2.0) + (c.center_base + c.center_speed) / 2.0).abs() < 1e-5);
        assert!((at(30.0, -0.5) - (c.center_base + c.center_speed)).abs() < 1e-5);
        assert!((at(0.0, 0.5) + c.center_base).abs() < 1e-5);
        // on foot: none
        let foot = CarState::parse(&moving(PLAYING, 0, [1.0, 0.0, 0.0], 0.0, (0.0, 0.0))).unwrap();
        assert_eq!(forces(Some(&foot), Shocks::default(), Some(0.5), &c).constant, 0.0);
    }

    #[test]
    fn the_frame_log_has_a_line_a_fresh_frame() {
        let path = std::env::temp_dir().join(format!("larp-frame-log-{}.csv", std::process::id()));
        let c = LarpConfig {
            enabled: true,
            port: 0,
            log_file: path.display().to_string(),
            ..LarpConfig::default()
        };
        let mut rt = LarpRuntime::bind(c, CalibrationConfig::default()).unwrap();
        let to = rt.socket.local_addr().unwrap();
        rt.set_wheel(40_000);
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.send_to(&moving(PLAYING | AT_WHEEL | FRESH, 1_500_000, [12.0, 0.5, 0.0], 2.0, (0.0, 0.0)), to).unwrap();
        tx.send_to(&moving(PLAYING | AT_WHEEL, 1_510_000, [12.0, 0.5, 0.0], 2.0, (0.0, 0.0)), to).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        rt.poll();
        drop(rt);
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[1].starts_with("1.500,1,12.000,0.500,"), "{}", lines[1]);
        assert!(lines[1].ends_with(",0.2207"), "{}", lines[1]);
    }

    #[test]
    fn the_wheel_position_reads_from_winmm_x() {
        let c = LarpConfig { enabled: true, port: 0, ..LarpConfig::default() };
        let mut rt = LarpRuntime::bind(c, CalibrationConfig::default()).unwrap();
        rt.set_wheel(65_535);
        assert!((rt.wheel.unwrap() - 1.0).abs() < 1e-4);
        rt.set_wheel(0);
        assert!((rt.wheel.unwrap() + 1.0).abs() < 1e-4);
        rt.set_wheel(32_768);
        assert!(rt.wheel.unwrap().abs() < 1e-4);
    }

    #[test]
    fn impacts_jolt_and_die_away_and_braking_does_not() {
        let c = LarpConfig::default();
        let at = PLAYING | AT_WHEEL | FRESH;
        let feed = |t: &mut ShockTracker, t_us: u64, v: [f32; 3]| {
            t.feed(&CarState::parse(&moving(at, t_us, v, 0.0, (0.0, 0.0))).unwrap(), &c)
        };
        let mut t = ShockTracker::default();
        feed(&mut t, 0, [20.0, 0.0, 0.0]);
        // hard braking, 1 g
        feed(&mut t, 33_000, [20.0 - 0.033 * G, 0.0, 0.0]);
        assert_eq!(t.shocks.jolt, 0.0);
        // a wall: 19.7 m/s to 2 m/s in 33 ms, about 55 g
        feed(&mut t, 66_000, [2.0, 0.0, 0.0]);
        assert_eq!(t.shocks.jolt, 1.0);
        let f = forces(Some(&CarState::parse(&moving(at, 66_000, [2.0, 0.0, 0.0], 0.0, (0.0, 0.0))).unwrap()), t.shocks, None, &c);
        assert_eq!((f.rumble, f.rumble_period_ms), (c.jolt_gain, c.jolt_period_ms));
        t.decay(Duration::from_millis(500), &c);
        assert!(t.shocks.jolt < 0.1);
        // a landing reads as vertical
        let mut t = ShockTracker::default();
        feed(&mut t, 0, [10.0, 0.0, -6.0]);
        feed(&mut t, 33_000, [10.0, 0.0, 0.0]);
        assert!(t.shocks.jolt > 0.5 && t.shocks.texture == 1.0, "{:?}", t.shocks);
        // heartbeats (not fresh) and getting out leave it alone
        let mut t = ShockTracker::default();
        feed(&mut t, 0, [20.0, 0.0, 0.0]);
        t.feed(&CarState::parse(&moving(PLAYING | AT_WHEEL, 33_000, [0.0; 3], 0.0, (0.0, 0.0))).unwrap(), &c);
        assert_eq!(t.shocks.jolt, 0.0);
    }

    #[test]
    fn runtime_sends_on_change_only() {
        let c = LarpConfig { enabled: true, port: 0, ..LarpConfig::default() };
        let mut rt = LarpRuntime::bind(c, CalibrationConfig::default()).unwrap();
        let to = rt.socket.local_addr().unwrap();
        assert!(rt.poll().is_some(), "first poll sends the idle forces");
        assert!(rt.poll().is_none(), "unchanged");
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.send_to(&packet(PLAYING | AT_WHEEL, 25.0, 0.0, (0.0, 0.0)), to).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let update = rt.poll().expect("driving changes the forces");
        assert_eq!(update.commands.len(), 4);
        assert_eq!(rt.packets(), 1);
    }
}
