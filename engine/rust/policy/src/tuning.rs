// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Startup settings shared by the profile reader and the settings window.
//! All profiles share these values. No clocks or driver calls here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    pub rules: Rules,
    /// Zero uses only the effective cap for spacing.
    pub cadence_history: u8,
    /// Zero disables midpoint correction.
    pub midpoint_history: u8,
    pub early_wake: bool,
    pub late_grace: bool,
    pub history: u8,
    pub headroom: u8,
}

impl Tuning {
    pub const DEFAULT: Self = Self {
        rules: Rules::DEFAULT,
        cadence_history: 4,
        midpoint_history: 4,
        early_wake: true,
        late_grace: true,
        history: 8,
        headroom: 8,
    };
    pub const MAX_SAMPLES: u8 = 32;
    pub const MAX_HISTORY: u8 = 8;
    pub const MAX_HEADROOM: u8 = 20;

    pub fn read(flag: impl Fn(&str) -> Option<bool>, number: impl Fn(&str) -> Option<i64>) -> Self {
        let defaults = Self::DEFAULT;
        let bounded = |key: &str, min: u8, max: u8, default: u8| {
            number(key)
                .and_then(|n| u8::try_from(n).ok())
                .filter(|n| (min..=max).contains(n))
                .unwrap_or(default)
        };
        Self {
            rules: Rules::read(&number),
            cadence_history: bounded(
                "cadence_history",
                0,
                Self::MAX_SAMPLES,
                defaults.cadence_history,
            ),
            midpoint_history: bounded(
                "midpoint_history",
                0,
                Self::MAX_SAMPLES,
                defaults.midpoint_history,
            ),
            early_wake: flag("target_early_wake").unwrap_or(defaults.early_wake),
            late_grace: flag("target_late_grace").unwrap_or(defaults.late_grace),
            history: bounded(
                "target_wake_history",
                1,
                Self::MAX_HISTORY,
                defaults.history,
            ),
            headroom: bounded(
                "target_reflex_headroom",
                0,
                Self::MAX_HEADROOM,
                defaults.headroom,
            ),
        }
    }
}

impl Default for Tuning {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Numeric settings are stored as checked bytes. The renderer and UI
/// share the order, key names, bounds and factory values.
macro_rules! rules {
    ($($name:ident => ($key:literal, $min:literal, $max:literal, $default:literal),)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Rule { $($name,)* }

        impl Rule {
            pub const ALL: &'static [Rule] = &[$(Self::$name,)*];
            pub const fn spec(self) -> (&'static str, u8, u8, u8) {
                match self { $(Self::$name => ($key, $min, $max, $default),)* }
            }
        }

        impl Rules {
            pub const DEFAULT: Self = Self([$($default,)*]);
        }
    };
}

rules! {
    IntervalSource => ("pacing_interval_source", 0, 1, 0),
    HitchFilter => ("pacing_hitch_filter", 0, 8, 2),
    Smooth => ("pacing_smoothing", 0, 10, 10),
    PerImage => ("pacing_image_wait", 0, 10, 10),
    CenterStrength => ("pacing_midpoint_strength", 0, 20, 10),
    CenterLimit => ("pacing_midpoint_limit", 1, 16, 16),
    OptimizeWaits => ("pacing_optimize_waits", 0, 1, 1),
    Response => ("pacing_release_response", 0, 32, 8),
    Margin => ("pacing_release_margin", 0, 50, 10),
    Jitter => ("pacing_release_jitter", 0, 8, 3),
    JitterHistory => ("pacing_jitter_history", 1, 32, 16),
    Prediction => ("pacing_gpu_prediction", 0, 3, 1),
    GpuHistory => ("pacing_gpu_history", 1, 32, 16),
    IdleShare => ("pacing_idle_share", 2, 32, 12),
    SpreadFloor => ("pacing_spread_floor", 0, 20, 2),
    OwnWait => ("pacing_learn_game_wait", 0, 1, 1),
    ReflexPredict => ("pacing_reflex_predict", 0, 1, 1),
    ReflexLimit => ("pacing_reflex_limit", 0, 1, 1),
    Cutoff => ("pacing_wake_cutoff", 0, 16, 16),
    LeadGain => ("pacing_wake_advance", 0, 10, 10),
    GraceGain => ("pacing_wake_allowance", 0, 10, 10),
    EvenSamples => ("pacing_even_samples", 0, 1, 1),
    Multiplier => ("pacing_target_ratio", 0, 4, 0),
    Confirm => ("pacing_raise_windows", 1, 16, 5),
    Tolerance => ("pacing_cap_tolerance", 0, 50, 20),
    Short => ("pacing_recent_history", 0, 32, 8),
    Long => ("pacing_source_history", 0, 32, 32),
    Lock => ("pacing_ratio_lock", 0, 32, 16),
    Carry => ("pacing_carry_decay", 0, 32, 8),
    Blocked => ("pacing_admission_correction", 0, 1, 1),
    Hitch => ("pacing_hitch_threshold", 0, 8, 3),
    Calm => ("pacing_delay_memory", 0, 3, 3),
    Reserve => ("pacing_delay_reserve", 0, 32, 4),
    RecoveryLimit => ("pacing_recovery_limit", 0, 50, 10),
    TotalTransfer => ("pacing_display_images_transfer", 0, 8, 0),
    ReservedTransfer => ("pacing_generated_images_transfer", 0, 6, 3),
    TotalCompute => ("pacing_display_images_compute", 0, 8, 0),
    ReservedCompute => ("pacing_generated_images_compute", 0, 6, 3),
    TotalGraphics => ("pacing_display_images_graphics", 0, 8, 0),
    ReservedGraphics => ("pacing_generated_images_graphics", 0, 6, 3),
    TotalEncode => ("pacing_display_images_encode", 0, 8, 0),
    ReservedEncode => ("pacing_generated_images_encode", 0, 6, 3),
}

impl Rule {
    pub fn display_total(self) -> bool {
        matches!(
            self,
            Self::TotalTransfer | Self::TotalCompute | Self::TotalGraphics | Self::TotalEncode
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules([u8; Rule::ALL.len()]);

impl Default for Rules {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl core::ops::Index<Rule> for Rules {
    type Output = u8;
    fn index(&self, rule: Rule) -> &u8 {
        &self.0[rule as usize]
    }
}

impl Rules {
    pub fn optimize_waits(&self) -> bool {
        self[Rule::OptimizeWaits] != 0
    }

    fn read(number: impl Fn(&str) -> Option<i64>) -> Self {
        let mut rules = Self::DEFAULT;
        for &rule in Rule::ALL {
            if let Some(value) = number(rule.spec().0).and_then(|n| u8::try_from(n).ok()) {
                rules.set(rule, value);
            }
        }
        rules
    }

    pub fn set(&mut self, rule: Rule, value: u8) {
        let (_, min, max, _) = rule.spec();
        if (min..=max).contains(&value) && !(value == 1 && rule.display_total()) {
            self.0[rule as usize] = value;
        }
    }
}

/// Match a profile or GPU without putting its name in live diagnostics.
pub fn name_id(name: &str) -> u64 {
    name.bytes().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}
