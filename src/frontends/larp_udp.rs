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
//! - constant: an optional push toward the slide, on top of the spring;
//! - sine: the game's pad rumble (crashes, kerbs, rough ground);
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
    /// Spring when not at the wheel (on foot, paused, no packets).
    pub idle_spring: f32,
    /// Flip the direction of the slide center and push (if the wheel turns
    /// into the slide the wrong way).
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
            damper_speed: 0.2,
            slide_center_per_deg: 0.025,
            slide_center_max: 0.6,
            slide_push: 0.0,
            slide_full_deg: 20.0,
            slide_min_speed_mps: 3.0,
            rumble_gain: 0.35,
            rumble_low_period_ms: 60,
            rumble_high_period_ms: 25,
            idle_spring: 0.1,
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

pub fn forces(state: Option<&CarState>, c: &LarpConfig) -> Forces {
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
    Forces {
        spring: (c.spring_base + c.spring_speed * sf).clamp(0.0, 1.0),
        spring_saturation: c.spring_saturation.clamp(0.0, 1.0),
        spring_center: sign
            * (slide * c.slide_center_per_deg).clamp(-c.slide_center_max, c.slide_center_max),
        damper: (c.damper_base + c.damper_speed * sf).clamp(0.0, 1.0),
        constant: sign * c.slide_push * (slide / c.slide_full_deg.max(1.0)).clamp(-1.0, 1.0),
        rumble: rumble * c.rumble_gain,
        rumble_period_ms: if s.rumble_low >= s.rumble_high {
            c.rumble_low_period_ms
        } else {
            c.rumble_high_period_ms
        },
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
            magnitude: k(f.constant * out * cal.const_gain.clamp(0.0, 2.0)),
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

pub struct LarpRuntime {
    socket: UdpSocket,
    config: LarpConfig,
    calibration: CalibrationConfig,
    state: Option<(CarState, Instant)>,
    sent: Option<(Vec<WheelCommand>, Instant)>,
    packets: u64,
}

impl LarpRuntime {
    pub fn bind(config: LarpConfig, calibration: CalibrationConfig) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(("127.0.0.1", config.port))?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket, config, calibration, state: None, sent: None, packets: 0 })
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

    pub fn replace(&mut self, config: LarpConfig, calibration: CalibrationConfig) {
        self.config = config;
        self.calibration = calibration;
        self.sent = None;
    }

    /// Reads every waiting packet, keeps the newest, and returns the wheel
    /// commands when they changed (or are due again).
    pub fn poll(&mut self) -> Option<RuntimeUpdate> {
        let mut buf = [0u8; 128];
        while let Ok(n) = self.socket.recv(&mut buf) {
            if let Some(s) = CarState::parse(&buf[..n]) {
                self.state = Some((s, Instant::now()));
                self.packets += 1;
            }
        }
        let live = self.state.filter(|(_, at)| at.elapsed() < STALE).map(|(s, _)| s);
        let commands = commands(&forces(live.as_ref(), &self.config), &self.calibration);
        let due = match &self.sent {
            None => true,
            Some((last, at)) => *last != commands || at.elapsed() >= REFRESH,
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
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(b"LRPC");
        b[4..6].copy_from_slice(&1u16.to_le_bytes());
        b[6] = flags;
        let floats = [fwd, right, 0.0, 0.0, 0.0, 0.0, rumble.0, rumble.1, 0.0, 0.033];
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
        assert_eq!(forces(Some(&on_foot), &c).spring, c.idle_spring);
        assert_eq!(forces(None, &c).constant, 0.0);
    }

    #[test]
    fn spring_firms_with_speed_and_its_center_follows_the_slide() {
        let c = LarpConfig::default();
        let slow = CarState::parse(&packet(PLAYING | AT_WHEEL, 2.0, 0.0, (0.0, 0.0))).unwrap();
        let fast = CarState::parse(&packet(PLAYING | AT_WHEEL, 30.0, 0.0, (0.0, 0.0))).unwrap();
        assert!(forces(Some(&fast), &c).spring > forces(Some(&slow), &c).spring);
        assert_eq!(forces(Some(&fast), &c).spring_center, 0.0);
        // 10 degrees of slide to the right: center moves right by 0.25.
        let r = 30.0 * 10f32.to_radians().tan();
        let sliding = CarState::parse(&packet(PLAYING | AT_WHEEL, 30.0, r, (0.0, 0.0))).unwrap();
        let f = forces(Some(&sliding), &c);
        assert!((f.spring_center - 0.25).abs() < 1e-3, "{f:?}");
        let inverted = LarpConfig { invert: true, ..c.clone() };
        assert!((forces(Some(&sliding), &inverted).spring_center + 0.25).abs() < 1e-3);
        // no slide worked out while barely moving
        let creeping = CarState::parse(&packet(PLAYING | AT_WHEEL, 1.0, 1.0, (0.0, 0.0))).unwrap();
        assert_eq!(forces(Some(&creeping), &c).spring_center, 0.0);
    }

    #[test]
    fn rumble_picks_the_stronger_motor_period() {
        let c = LarpConfig::default();
        let low = CarState::parse(&packet(PLAYING | AT_WHEEL, 5.0, 0.0, (0.8, 0.2))).unwrap();
        let high = CarState::parse(&packet(PLAYING | AT_WHEEL, 5.0, 0.0, (0.1, 0.6))).unwrap();
        assert_eq!(forces(Some(&low), &c).rumble_period_ms, c.rumble_low_period_ms);
        assert_eq!(forces(Some(&high), &c).rumble_period_ms, c.rumble_high_period_ms);
        assert!((forces(Some(&low), &c).rumble - 0.8 * c.rumble_gain).abs() < 1e-6);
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
