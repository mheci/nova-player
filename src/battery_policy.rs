//! UI-free power/battery playback policy.
//!
//! Turns a host-supplied power snapshot into a single, pure [`Decision`]: the
//! playback options to apply, whether to idle the library worker, whether to
//! suppress update checks, and plain warnings for the host to render. It never
//! reads a battery, clock or thermal sensor itself, never touches files or
//! settings, and imports no GUI code: the host owns all hardware and effects.

use std::time::{Duration, Instant};

/// Optional thermal constraint reported by the host. `None` means no reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThermalState {
    Nominal,
    Warm,
    Critical,
}

/// Power conditions supplied by the host. All fields are plain data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerState {
    pub on_battery: bool,
    /// 0..=100; out-of-range values are clamped by the evaluator.
    pub battery_percent: u8,
    pub charging: bool,
    pub thermal: Option<ThermalState>,
}

/// Playback settings the host would use with no power policy applied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackBaseline {
    /// Hardware decoding on/off (`Engine::hwdec` / native `hwdec`).
    pub hwdec: bool,
    /// Demux/cache seconds; `0` means the backend default.
    pub cache_secs: u32,
    pub loop_file: bool,
    pub max_speed: f32,
}

impl Default for PlaybackBaseline {
    fn default() -> Self {
        Self {
            hwdec: true,
            cache_secs: 30,
            loop_file: false,
            max_speed: 16.0,
        }
    }
}

/// User-tunable choices and thresholds. Defaults favor quiet, conservative
/// playback: light reductions whenever unplugged, stronger ones when low.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PowerPolicy {
    /// Prefer native/software decode: turn hardware decoding off while saving.
    pub hwdec_off_on_battery: bool,
    /// Shrink the decode/cache buffer to lower memory and wake-ups.
    pub reduce_buffering: bool,
    /// Pause playback once the battery reaches the low tier.
    pub pause_on_low_battery: bool,
    /// Pause background library scan and metadata enrichment.
    pub pause_background_work: bool,
    /// Suppress periodic update checks while saving.
    pub suppress_update_checks: bool,
    /// Cap playback speed while saving.
    pub lower_max_speed: bool,

    /// Enter the low tier at or below this percent.
    pub low_percent: u8,
    /// Enter the critical tier at or below this percent.
    pub critical_percent: u8,
    /// Leave the low/critical tier only at or above this percent (hysteresis).
    pub resume_percent: u8,
    /// A candidate tier must hold this long before it is committed.
    pub debounce: Duration,

    /// Cache ceiling used by `reduce_buffering`.
    pub reduced_cache_secs: u32,
    /// Speed ceiling used by `lower_max_speed`.
    pub reduced_max_speed: f32,
}

impl Default for PowerPolicy {
    fn default() -> Self {
        Self {
            hwdec_off_on_battery: true,
            reduce_buffering: true,
            pause_on_low_battery: true,
            pause_background_work: true,
            suppress_update_checks: true,
            lower_max_speed: true,
            low_percent: 15,
            critical_percent: 5,
            resume_percent: 20,
            debounce: Duration::from_secs(30),
            reduced_cache_secs: 2,
            reduced_max_speed: 2.0,
        }
    }
}

/// Committed power severity. Ordered so a thermal constraint can raise a tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BatteryTier {
    Normal,
    Low,
    Critical,
}

/// Informational warnings; the host decides how (or whether) to render them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warning {
    LowBattery { percent: u8 },
    CriticalBattery { percent: u8 },
    ThermalCritical,
}

impl Warning {
    pub fn message(self) -> &'static str {
        match self {
            Self::LowBattery { .. } => "Running on battery power; power-saving playback is active.",
            Self::CriticalBattery { .. } => "Battery critically low; playback has been paused.",
            Self::ThermalCritical => "Device is running hot; playback has been limited.",
        }
    }
}

/// The effective playback options after applying the policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackOptions {
    pub hwdec: bool,
    pub cache_secs: u32,
    pub loop_file: bool,
    pub paused: bool,
    pub max_speed: f32,
}

/// Complete, side-effect-free result of one evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub playback: PlaybackOptions,
    pub pause_library_worker: bool,
    pub suppress_update_checks: bool,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pending {
    tier: BatteryTier,
    since: Instant,
}

/// Holds only hysteresis state between evaluations. No I/O, no clock reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatteryPolicy {
    policy: PowerPolicy,
    tier: BatteryTier,
    pending: Option<Pending>,
}

impl BatteryPolicy {
    pub fn new(policy: PowerPolicy) -> Self {
        Self {
            policy,
            tier: BatteryTier::Normal,
            pending: None,
        }
    }

    pub fn policy(&self) -> &PowerPolicy {
        &self.policy
    }

    pub fn tier(&self) -> BatteryTier {
        self.tier
    }

    /// Whether a tier change is waiting out the debounce window.
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Evaluate the current power state against `baseline` at host time `now`.
    /// `baseline` is copied, never mutated; repeated calls with the same state
    /// and clock produce the same decision.
    pub fn evaluate(
        &mut self,
        power: PowerState,
        baseline: PlaybackBaseline,
        now: Instant,
    ) -> Decision {
        self.advance_tier(power, now);

        let tier = self.tier;
        let battery_saving = power.on_battery && !power.charging;
        let thermal = power.thermal.unwrap_or(ThermalState::Nominal);
        let protecting =
            battery_saving || matches!(thermal, ThermalState::Warm | ThermalState::Critical);
        let severe = battery_saving && tier >= BatteryTier::Low;
        let percent = power.battery_percent.clamp(0, 100);

        // Looping stays a user choice: pausing already stops playback.
        let playback = PlaybackOptions {
            hwdec: baseline.hwdec && !(self.policy.hwdec_off_on_battery && protecting),
            cache_secs: if self.policy.reduce_buffering && protecting {
                baseline.cache_secs.min(self.policy.reduced_cache_secs)
            } else {
                baseline.cache_secs
            },
            loop_file: baseline.loop_file,
            paused: self.policy.pause_on_low_battery && severe,
            max_speed: if self.policy.lower_max_speed && protecting {
                baseline.max_speed.min(self.policy.reduced_max_speed)
            } else {
                baseline.max_speed
            },
        };

        let mut warnings = Vec::new();
        if battery_saving {
            match tier {
                BatteryTier::Critical => warnings.push(Warning::CriticalBattery { percent }),
                BatteryTier::Low => warnings.push(Warning::LowBattery { percent }),
                BatteryTier::Normal => {}
            }
        }
        if thermal == ThermalState::Critical {
            warnings.push(Warning::ThermalCritical);
        }

        Decision {
            playback,
            pause_library_worker: self.policy.pause_background_work && protecting,
            suppress_update_checks: self.policy.suppress_update_checks && protecting,
            warnings,
        }
    }

    fn advance_tier(&mut self, power: PowerState, now: Instant) {
        let raw = self.raw_tier(power);
        // AC or charging clears a battery tier at once; a thermal floor may remain.
        if !power.on_battery || power.charging {
            self.tier = raw;
            self.pending = None;
            return;
        }
        if raw == self.tier {
            self.pending = None;
            return;
        }
        // Keep waiting only while the same candidate persists. A host clock
        // regression restarts the dwell instead of committing on bogus time.
        let since = match self.pending {
            Some(Pending { tier, since }) if tier == raw && since <= now => since,
            _ => now,
        };
        if now.duration_since(since) >= self.policy.debounce {
            self.tier = raw;
            self.pending = None;
        } else {
            self.pending = Some(Pending { tier: raw, since });
        }
    }

    fn raw_tier(&self, power: PowerState) -> BatteryTier {
        // Keep the bands ordered even if a caller supplies odd thresholds.
        let critical = self.policy.critical_percent.min(self.policy.low_percent);
        let low = self.policy.low_percent.max(critical);
        let resume = self.policy.resume_percent.max(low);

        let mut tier = if power.on_battery && !power.charging {
            let percent = power.battery_percent.clamp(0, 100);
            if percent <= critical {
                BatteryTier::Critical
            } else if percent >= resume {
                BatteryTier::Normal
            } else if percent <= low {
                BatteryTier::Low
            } else {
                // Hysteresis band: keep a saving tier until `resume`, but do
                // not enter one from Normal until `low`.
                match self.tier {
                    BatteryTier::Normal => BatteryTier::Normal,
                    BatteryTier::Low | BatteryTier::Critical => BatteryTier::Low,
                }
            }
        } else {
            BatteryTier::Normal
        };
        if power.thermal == Some(ThermalState::Critical) {
            tier = tier.max(BatteryTier::Low);
        }
        tier
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast() -> PowerPolicy {
        PowerPolicy {
            debounce: Duration::ZERO,
            ..PowerPolicy::default()
        }
    }

    fn power(percent: u8) -> PowerState {
        PowerState {
            on_battery: true,
            battery_percent: percent,
            charging: false,
            thermal: None,
        }
    }

    fn baseline() -> PlaybackBaseline {
        PlaybackBaseline {
            hwdec: true,
            cache_secs: 60,
            loop_file: true,
            max_speed: 8.0,
        }
    }

    fn base() -> Instant {
        Instant::now()
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn thresholds_drive_tiers_with_zero_debounce() {
        let now = base();
        for (percent, expected) in [
            (100, BatteryTier::Normal),
            (15, BatteryTier::Low),
            (16, BatteryTier::Normal),
            (5, BatteryTier::Critical),
            (6, BatteryTier::Low),
            (0, BatteryTier::Critical),
            (u8::MAX, BatteryTier::Normal), // clamped to 100
        ] {
            let mut evaluator = BatteryPolicy::new(fast());
            let decision = evaluator.evaluate(power(percent), baseline(), now);
            assert_eq!(evaluator.tier(), expected, "percent {percent}");
            match expected {
                BatteryTier::Normal => assert!(decision.warnings.is_empty(), "percent {percent}"),
                BatteryTier::Low => assert_eq!(
                    decision.warnings,
                    vec![Warning::LowBattery {
                        percent: percent.min(100)
                    }]
                ),
                BatteryTier::Critical => {
                    assert_eq!(
                        decision.warnings,
                        vec![Warning::CriticalBattery {
                            percent: percent.min(100)
                        }]
                    );
                    assert!(decision.playback.paused, "percent {percent}");
                }
            }
        }
    }

    #[test]
    fn hysteresis_holds_until_resume_and_requires_dwell() {
        let now = base();
        let mut evaluator = BatteryPolicy::new(PowerPolicy::default());
        assert_eq!(evaluator.policy().debounce, Duration::from_secs(30));

        let first = evaluator.evaluate(power(14), baseline(), now);
        assert!(!first.playback.paused);
        assert_eq!(evaluator.tier(), BatteryTier::Normal);
        assert!(evaluator.has_pending());
        evaluator.evaluate(power(14), baseline(), at(now, 29));
        assert_eq!(evaluator.tier(), BatteryTier::Normal);

        let low = evaluator.evaluate(power(14), baseline(), at(now, 30));
        assert_eq!(evaluator.tier(), BatteryTier::Low);
        assert!(low.playback.paused);
        assert_eq!(low.warnings, vec![Warning::LowBattery { percent: 14 }]);

        // Between low and resume a saving tier must not clear.
        for (secs, percent) in [(31, 18), (32, 19), (33, 20)] {
            evaluator.evaluate(power(percent), baseline(), at(now, secs));
            assert_eq!(evaluator.tier(), BatteryTier::Low, "at {secs}s");
        }
        // Resume has its own dwell window.
        evaluator.evaluate(power(20), baseline(), at(now, 62));
        assert_eq!(evaluator.tier(), BatteryTier::Low);
        let resumed = evaluator.evaluate(power(20), baseline(), at(now, 63));
        assert_eq!(evaluator.tier(), BatteryTier::Normal);
        assert!(!resumed.playback.paused);
        assert!(resumed.warnings.is_empty());
    }

    #[test]
    fn clock_regression_restarts_the_dwell() {
        let now = base();
        let mut evaluator = BatteryPolicy::new(PowerPolicy::default());
        evaluator.evaluate(power(14), baseline(), at(now, 100));
        evaluator.evaluate(power(14), baseline(), at(now, 10));
        evaluator.evaluate(power(14), baseline(), at(now, 39));
        assert_eq!(evaluator.tier(), BatteryTier::Normal);
        evaluator.evaluate(power(14), baseline(), at(now, 40));
        assert_eq!(evaluator.tier(), BatteryTier::Low);
    }

    #[test]
    fn desktop_and_charging_restore_the_baseline() {
        let now = base();
        let base_opts = baseline();
        let desktop = PowerState {
            on_battery: false,
            battery_percent: 0,
            charging: false,
            thermal: None,
        };
        let mut evaluator = BatteryPolicy::new(PowerPolicy::default());
        let decision = evaluator.evaluate(desktop, base_opts, now);
        assert_eq!(evaluator.tier(), BatteryTier::Normal);
        assert_eq!(
            decision.playback,
            PlaybackOptions {
                hwdec: base_opts.hwdec,
                cache_secs: base_opts.cache_secs,
                loop_file: base_opts.loop_file,
                paused: false,
                max_speed: base_opts.max_speed,
            }
        );
        assert!(!decision.pause_library_worker);
        assert!(!decision.suppress_update_checks);
        assert!(decision.warnings.is_empty());

        let mut evaluator = BatteryPolicy::new(PowerPolicy::default());
        evaluator.evaluate(power(4), base_opts, now);
        let critical = evaluator.evaluate(power(4), base_opts, at(now, 30));
        assert_eq!(evaluator.tier(), BatteryTier::Critical);
        assert!(critical.playback.paused);

        let charging = PowerState {
            charging: true,
            ..power(4)
        };
        let restored = evaluator.evaluate(charging, base_opts, at(now, 31));
        assert_eq!(evaluator.tier(), BatteryTier::Normal);
        assert!(!evaluator.has_pending());
        assert_eq!(restored.playback.hwdec, base_opts.hwdec);
        assert_eq!(restored.playback.cache_secs, base_opts.cache_secs);
        assert_eq!(restored.playback.max_speed, base_opts.max_speed);
        assert!(!restored.playback.paused);
        assert!(!restored.pause_library_worker);
        assert!(!restored.suppress_update_checks);
        assert!(restored.warnings.is_empty());
    }

    #[test]
    fn policy_toggles_override_each_reduction() {
        let now = base();
        let base_opts = baseline();
        let critical = power(3);
        let decide = |policy| BatteryPolicy::new(policy).evaluate(critical, base_opts, now);

        let full = decide(fast());
        assert!(!full.playback.hwdec);
        assert_eq!(full.playback.cache_secs, 2);
        assert!(full.playback.loop_file);
        assert!(full.playback.paused);
        assert_eq!(full.playback.max_speed, 2.0);
        assert!(full.pause_library_worker);
        assert!(full.suppress_update_checks);

        let mut policy = fast();
        policy.hwdec_off_on_battery = false;
        assert!(decide(policy).playback.hwdec);
        let mut policy = fast();
        policy.reduce_buffering = false;
        assert_eq!(decide(policy).playback.cache_secs, base_opts.cache_secs);
        let mut policy = fast();
        policy.pause_on_low_battery = false;
        assert!(!decide(policy).playback.paused);
        let mut policy = fast();
        policy.lower_max_speed = false;
        assert_eq!(decide(policy).playback.max_speed, base_opts.max_speed);
        let mut policy = fast();
        policy.pause_background_work = false;
        assert!(!decide(policy).pause_library_worker);
        let mut policy = fast();
        policy.suppress_update_checks = false;
        assert!(!decide(policy).suppress_update_checks);

        let mut all_off = fast();
        all_off.hwdec_off_on_battery = false;
        all_off.reduce_buffering = false;
        all_off.pause_on_low_battery = false;
        all_off.pause_background_work = false;
        all_off.suppress_update_checks = false;
        all_off.lower_max_speed = false;
        let untouched = decide(all_off);
        assert_eq!(
            untouched.playback,
            PlaybackOptions {
                hwdec: base_opts.hwdec,
                cache_secs: base_opts.cache_secs,
                loop_file: base_opts.loop_file,
                paused: false,
                max_speed: base_opts.max_speed,
            }
        );
        assert!(!untouched.pause_library_worker);
        assert!(!untouched.suppress_update_checks);
        // Warnings stay informational even when every reduction is disabled.
        assert_eq!(
            untouched.warnings,
            vec![Warning::CriticalBattery { percent: 3 }]
        );
    }

    #[test]
    fn threshold_overrides_move_the_tiers() {
        let now = base();
        let custom = PowerPolicy {
            critical_percent: 10,
            low_percent: 30,
            resume_percent: 40,
            ..fast()
        };
        let mut evaluator = BatteryPolicy::new(custom);
        evaluator.evaluate(power(25), baseline(), now);
        assert_eq!(evaluator.tier(), BatteryTier::Low);
        let mut evaluator = BatteryPolicy::new(custom);
        evaluator.evaluate(power(9), baseline(), now);
        assert_eq!(evaluator.tier(), BatteryTier::Critical);
        let mut evaluator = BatteryPolicy::new(custom);
        evaluator.evaluate(power(35), baseline(), now);
        assert_eq!(evaluator.tier(), BatteryTier::Normal);
    }

    #[test]
    fn thermal_signals_reduce_work_without_pausing_on_ac() {
        let now = base();
        let base_opts = baseline();
        let desktop = PowerState {
            on_battery: false,
            battery_percent: 100,
            charging: false,
            thermal: Some(ThermalState::Critical),
        };
        let mut evaluator = BatteryPolicy::new(fast());
        let decision = evaluator.evaluate(desktop, base_opts, now);
        assert_eq!(evaluator.tier(), BatteryTier::Low);
        assert!(!decision.playback.hwdec);
        assert_eq!(decision.playback.cache_secs, 2);
        assert_eq!(decision.playback.max_speed, 2.0);
        assert!(!decision.playback.paused);
        assert!(decision.pause_library_worker);
        assert!(decision.suppress_update_checks);
        assert_eq!(decision.warnings, vec![Warning::ThermalCritical]);
        assert_eq!(
            Warning::ThermalCritical.message(),
            "Device is running hot; playback has been limited."
        );

        let warm = PowerState {
            thermal: Some(ThermalState::Warm),
            ..desktop
        };
        let mut evaluator = BatteryPolicy::new(fast());
        let decision = evaluator.evaluate(warm, base_opts, now);
        assert_eq!(evaluator.tier(), BatteryTier::Normal);
        assert!(!decision.playback.hwdec);
        assert!(decision.pause_library_worker);
        assert!(decision.warnings.is_empty());
    }

    #[test]
    fn evaluation_is_pure_and_host_driven() {
        let now = base();
        let base_opts = baseline();
        let inputs = [
            (power(100), at(now, 0)),
            (power(14), at(now, 0)),
            (power(14), at(now, 30)),
            (power(3), at(now, 31)),
            (
                PowerState {
                    charging: true,
                    ..power(3)
                },
                at(now, 32),
            ),
            (
                PowerState {
                    on_battery: false,
                    battery_percent: 50,
                    charging: false,
                    thermal: None,
                },
                at(now, 33),
            ),
        ];
        let mut a = BatteryPolicy::new(PowerPolicy::default());
        let mut b = BatteryPolicy::new(PowerPolicy::default());
        for (state, instant) in inputs {
            assert_eq!(
                a.evaluate(state, base_opts, instant),
                b.evaluate(state, base_opts, instant)
            );
        }
        assert_eq!(a.tier(), b.tier());
        // The baseline is copied in, never mutated.
        assert_eq!(base_opts, baseline());
    }
}
