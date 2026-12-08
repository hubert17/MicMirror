//! Zero-lookahead-latency DSP hum filter and Goertzel mains-frequency detector.
//!
//! Architecture:
//! - 4th-order (24 dB/oct) 80 Hz Butterworth high-pass filter (two cascaded RBJ biquads).
//! - 6-harmonic mains notch cascade (1st–6th harmonics at 50 Hz or 60 Hz, Q = 30.0).
//! - Double-precision (`f64`) Transposed Direct Form II biquads with denormal/NaN safety.
//! - 128-sample clickless linear crossfade on mode or detected-frequency transitions.
//! - Zero-allocation Goertzel harmonic comb detector (non-overlapping harmonics 1–4 vs +5 Hz refs)
//!   with 1.0 s quadrature Hann windowing and 2-window hysteresis lock.

use std::f64::consts::PI;

const BASE_SAMPLE_RATE: f64 = 48_000.0;
const HPF_CUTOFF_HZ: f64 = 80.0;
const BUTTERWORTH_4TH_Q1: f64 = 0.541196100146197;
const BUTTERWORTH_4TH_Q2: f64 = 1.3065629648763766;
const NOTCH_Q: f64 = 30.0;
const NOTCH_HARMONICS: usize = 6;
const XFADE_SAMPLES: usize = 128;
const DENORMAL_THRESHOLD: f64 = 1.0e-25;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HumFilterMode {
    Off = 0,
    LowCut80Hz = 1,
    HumAuto = 2,
    Hum50Hz = 3,
    Hum60Hz = 4,
}

impl HumFilterMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            1 => Self::LowCut80Hz,
            2 => Self::HumAuto,
            3 => Self::Hum50Hz,
            4 => Self::Hum60Hz,
            _ => Self::Off,
        }
    }
}

pub fn default_mode_for_platform(has_internal_battery: bool) -> HumFilterMode {
    if has_internal_battery {
        HumFilterMode::Off
    } else {
        HumFilterMode::HumAuto
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainsFrequency {
    Hz50 = 50,
    Hz60 = 60,
}

impl MainsFrequency {
    pub fn from_u8(v: u8) -> Self {
        match v {
            60 => Self::Hz60,
            _ => Self::Hz50,
        }
    }

    #[inline(always)]
    pub fn hz_f64(self) -> f64 {
        match self {
            Self::Hz50 => 50.0,
            Self::Hz60 => 60.0,
        }
    }
}

/// Map ISO 3166-1 alpha-2 country code to nominal AC mains frequency (50 Hz vs 60 Hz).
pub fn mains_hz_for_region_code(country_code: Option<&str>) -> MainsFrequency {
    let Some(code) = country_code else {
        return MainsFrequency::Hz50;
    };
    let trimmed = code.trim();
    if trimmed.len() != 2 {
        return MainsFrequency::Hz50;
    }
    let upper = trimmed.to_ascii_uppercase();
    match upper.as_str() {
        "US" | "CA" | "MX" | "PH" | "TW" | "KR" | "BR" | "CO" | "PE" | "VE" | "EC" | "PA"
        | "CR" | "GT" | "HN" | "SV" | "NI" | "DO" | "PR" | "VI" | "GU" | "AS" | "MP" | "BS"
        | "BB" | "BM" | "KY" | "JM" | "TT" | "AG" | "DM" | "GD" | "KN" | "LC" | "VC" | "AW"
        | "BZ" | "CU" | "GY" | "HT" | "SR" | "SA" | "LR" | "FM" | "MH" | "PW" | "JP" => {
            MainsFrequency::Hz60
        }
        _ => MainsFrequency::Hz50,
    }
}

#[inline(always)]
fn sanitize_sample_rate(sample_rate: f64) -> f64 {
    if sample_rate.is_finite() {
        sample_rate.clamp(8_000.0, 384_000.0)
    } else {
        BASE_SAMPLE_RATE
    }
}

#[inline(always)]
fn flush_denormal(v: f64) -> f64 {
    if !v.is_finite() || v.abs() < DENORMAL_THRESHOLD {
        0.0
    } else {
        v
    }
}

#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    const fn unity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn highpass(fc: f64, q: f64, fs: f64) -> Self {
        if !fc.is_finite() || !q.is_finite() || !fs.is_finite() || fc <= 0.0 || q <= 0.0 || fc >= fs * 0.45 {
            return Self::unity();
        }
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;

        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn notch(fc: f64, q: f64, fs: f64) -> Self {
        if !fc.is_finite() || !q.is_finite() || !fs.is_finite() || fc <= 0.0 || q <= 0.0 || fc >= fs * 0.45 {
            return Self::unity();
        }
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;

        Self {
            b0: 1.0 / a0,
            b1: (-2.0 * cos_w0) / a0,
            b2: 1.0 / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline(always)]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        let next_z1 = self.b1 * x - self.a1 * y + self.z2;
        let next_z2 = self.b2 * x - self.a2 * y;
        self.z1 = flush_denormal(next_z1);
        self.z2 = flush_denormal(next_z2);
        flush_denormal(y)
    }
}

#[derive(Clone, Copy)]
struct FilterStage {
    mode: HumFilterMode,
    notch_hz: Option<MainsFrequency>,
    hpf: [Biquad; 2],
    notches: [Biquad; NOTCH_HARMONICS],
}

impl FilterStage {
    fn new() -> Self {
        Self {
            mode: HumFilterMode::Off,
            notch_hz: None,
            hpf: [Biquad::unity(); 2],
            notches: [Biquad::unity(); NOTCH_HARMONICS],
        }
    }

    fn configure(
        &mut self,
        sample_rate: f64,
        mode: HumFilterMode,
        notch_hz: Option<MainsFrequency>,
    ) {
        self.mode = mode;
        self.notch_hz = notch_hz;
        self.hpf[0] = Biquad::highpass(HPF_CUTOFF_HZ, BUTTERWORTH_4TH_Q1, sample_rate);
        self.hpf[1] = Biquad::highpass(HPF_CUTOFF_HZ, BUTTERWORTH_4TH_Q2, sample_rate);

        if let Some(hz) = notch_hz {
            let base = hz.hz_f64();
            for (idx, notch) in self.notches.iter_mut().enumerate() {
                let harmonic_hz = base * ((idx + 1) as f64);
                *notch = Biquad::notch(harmonic_hz, NOTCH_Q, sample_rate);
            }
        } else {
            self.notches = [Biquad::unity(); NOTCH_HARMONICS];
        }
        self.reset();
    }

    fn reset(&mut self) {
        for b in self.hpf.iter_mut() {
            b.reset();
        }
        for b in self.notches.iter_mut() {
            b.reset();
        }
    }

    #[inline(always)]
    fn process(&mut self, x: f32) -> f32 {
        if !x.is_finite() {
            return 0.0;
        }
        match self.mode {
            HumFilterMode::Off => x,
            HumFilterMode::LowCut80Hz => {
                let mut y = x as f64;
                y = self.hpf[0].process(y);
                y = self.hpf[1].process(y);
                y as f32
            }
            HumFilterMode::HumAuto | HumFilterMode::Hum50Hz | HumFilterMode::Hum60Hz => {
                let mut y = x as f64;
                y = self.hpf[0].process(y);
                y = self.hpf[1].process(y);
                if self.notch_hz.is_some() {
                    for b in self.notches.iter_mut() {
                        y = b.process(y);
                    }
                }
                y as f32
            }
        }
    }
}

#[inline(always)]
fn resolve_notch_hz(mode: HumFilterMode, auto_hz: MainsFrequency) -> Option<MainsFrequency> {
    match mode {
        HumFilterMode::Off | HumFilterMode::LowCut80Hz => None,
        HumFilterMode::HumAuto => Some(auto_hz),
        HumFilterMode::Hum50Hz => Some(MainsFrequency::Hz50),
        HumFilterMode::Hum60Hz => Some(MainsFrequency::Hz60),
    }
}

/// Click-free real-time hum filter with 128-sample transition crossfade.
pub struct NoiseFilter {
    sample_rate: f64,
    active: FilterStage,
    fade_from: FilterStage,
    xfade_remaining: usize,
    effective_mode: HumFilterMode,
    effective_notch_hz: Option<MainsFrequency>,
}

impl NoiseFilter {
    pub fn new(
        sample_rate: f64,
        initial_mode: HumFilterMode,
        initial_auto_hz: MainsFrequency,
    ) -> Self {
        let valid_rate = sanitize_sample_rate(sample_rate);
        let resolved_notch = resolve_notch_hz(initial_mode, initial_auto_hz);
        let mut active = FilterStage::new();
        active.configure(valid_rate, initial_mode, resolved_notch);

        Self {
            sample_rate: valid_rate,
            active,
            fade_from: FilterStage::new(),
            xfade_remaining: 0,
            effective_mode: initial_mode,
            effective_notch_hz: resolved_notch,
        }
    }

    pub fn set_config(&mut self, mode: HumFilterMode, auto_hz: MainsFrequency) {
        let new_notch = resolve_notch_hz(mode, auto_hz);
        if mode == self.effective_mode && new_notch == self.effective_notch_hz {
            return;
        }
        std::mem::swap(&mut self.fade_from, &mut self.active);
        self.active.configure(self.sample_rate, mode, new_notch);
        self.xfade_remaining = XFADE_SAMPLES;
        self.effective_mode = mode;
        self.effective_notch_hz = new_notch;
    }

    pub fn reset(&mut self) {
        self.active.reset();
        self.fade_from.reset();
        self.xfade_remaining = 0;
    }

    #[inline(always)]
    pub fn process(&mut self, input: f32) -> f32 {
        let clean = if input.is_finite() { input } else { 0.0 };
        if self.xfade_remaining == 0 {
            return self.active.process(clean);
        }

        let old_y = self.fade_from.process(clean);
        let new_y = self.active.process(clean);
        let t = (XFADE_SAMPLES - self.xfade_remaining + 1) as f32 / (XFADE_SAMPLES + 1) as f32;
        self.xfade_remaining -= 1;
        old_y * (1.0 - t) + new_y * t
    }
}

#[derive(Clone, Copy)]
struct GoertzelBin {
    coeff: f64,
    s1: f64,
    s2: f64,
}

impl GoertzelBin {
    fn new(freq_hz: f64, sample_rate: f64) -> Self {
        let omega = 2.0 * PI * freq_hz / sample_rate;
        Self {
            coeff: 2.0 * omega.cos(),
            s1: 0.0,
            s2: 0.0,
        }
    }

    #[inline(always)]
    fn push(&mut self, x: f64) {
        let s0 = x + self.coeff * self.s1 - self.s2;
        self.s2 = self.s1;
        self.s1 = s0;
    }

    #[inline(always)]
    fn power(&self) -> f64 {
        (self.s1 * self.s1 + self.s2 * self.s2 - self.coeff * self.s1 * self.s2).max(0.0)
    }

    fn reset(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }
}

// Non-overlapping harmonics 1–4 (excludes 300 Hz shared by 6*50 and 5*60)
const COMB_50_HZ: [f64; 4] = [50.0, 100.0, 150.0, 200.0];
const COMB_60_HZ: [f64; 4] = [60.0, 120.0, 180.0, 240.0];
const REF_50_HZ: [f64; 4] = [55.0, 105.0, 155.0, 205.0];
const REF_60_HZ: [f64; 4] = [65.0, 125.0, 185.0, 245.0];

/// Zero-allocation Goertzel harmonic comb detector for 50 Hz vs 60 Hz AC mains hum.
pub struct HumDetector {
    comb_50: [GoertzelBin; 4],
    comb_60: [GoertzelBin; 4],
    ref_50: [GoertzelBin; 4],
    ref_60: [GoertzelBin; 4],
    window_len: usize,
    sample_idx: usize,
    sum_sq: f64,
    osc_cos: f64,
    osc_sin: f64,
    cos_step: f64,
    sin_step: f64,
    last_vote: Option<MainsFrequency>,
    streak: u8,
    locked: bool,
}

impl HumDetector {
    pub fn new(sample_rate: f64) -> Self {
        let valid_rate = sanitize_sample_rate(sample_rate);
        let window_len = (valid_rate.round() as usize).max(1000);
        let step = 2.0 * PI / (window_len as f64);

        let make_bins = |freqs: [f64; 4]| -> [GoertzelBin; 4] {
            [
                GoertzelBin::new(freqs[0], valid_rate),
                GoertzelBin::new(freqs[1], valid_rate),
                GoertzelBin::new(freqs[2], valid_rate),
                GoertzelBin::new(freqs[3], valid_rate),
            ]
        };

        Self {
            comb_50: make_bins(COMB_50_HZ),
            comb_60: make_bins(COMB_60_HZ),
            ref_50: make_bins(REF_50_HZ),
            ref_60: make_bins(REF_60_HZ),
            window_len,
            sample_idx: 0,
            sum_sq: 0.0,
            osc_cos: 1.0,
            osc_sin: 0.0,
            cos_step: step.cos(),
            sin_step: step.sin(),
            last_vote: None,
            streak: 0,
            locked: false,
        }
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.reset_window();
        self.last_vote = None;
        self.streak = 0;
        self.locked = false;
    }

    fn reset_window(&mut self) {
        for b in self.comb_50.iter_mut() {
            b.reset();
        }
        for b in self.comb_60.iter_mut() {
            b.reset();
        }
        for b in self.ref_50.iter_mut() {
            b.reset();
        }
        for b in self.ref_60.iter_mut() {
            b.reset();
        }
        self.sample_idx = 0;
        self.sum_sq = 0.0;
        self.osc_cos = 1.0;
        self.osc_sin = 0.0;
    }

    fn evaluate_comb(comb: &[GoertzelBin; 4], refs: &[GoertzelBin; 4]) -> (bool, f64) {
        let mut peaks = 0u32;
        let mut max_snr = 0.0f64;
        let mut score = 0.0f64;

        for i in 0..4 {
            let p = comb[i].power();
            let r = refs[i].power();
            let snr = p / (r + 1.0e-18);
            if snr > 8.0 {
                peaks += 1;
            }
            if snr > max_snr {
                max_snr = snr;
            }
            if snr > 6.0 {
                score += p - r;
            }
        }

        let tonal = peaks >= 2 || max_snr > 16.0;
        (tonal, score)
    }

    #[inline(always)]
    pub fn push_sample(&mut self, sample: f32) -> Option<MainsFrequency> {
        if self.locked {
            return None;
        }

        let x = if sample.is_finite() {
            sample as f64
        } else {
            0.0
        };

        self.sum_sq += x * x;
        let hann = 0.5 * (1.0 - self.osc_cos);
        let wx = x * hann;

        for b in self.comb_50.iter_mut() {
            b.push(wx);
        }
        for b in self.comb_60.iter_mut() {
            b.push(wx);
        }
        for b in self.ref_50.iter_mut() {
            b.push(wx);
        }
        for b in self.ref_60.iter_mut() {
            b.push(wx);
        }

        let next_cos = self.osc_cos * self.cos_step - self.osc_sin * self.sin_step;
        let next_sin = self.osc_sin * self.cos_step + self.osc_cos * self.sin_step;
        self.osc_cos = next_cos;
        self.osc_sin = next_sin;
        self.sample_idx += 1;

        if self.sample_idx < self.window_len {
            return None;
        }

        let rms = (self.sum_sq / (self.window_len as f64)).sqrt();
        let (tonal_50, score_50) = Self::evaluate_comb(&self.comb_50, &self.ref_50);
        let (tonal_60, score_60) = Self::evaluate_comb(&self.comb_60, &self.ref_60);
        self.reset_window();

        // Ignore silence or loud active speech
        if rms < 1.0e-6 || rms > 0.05 {
            return None;
        }

        let vote = if tonal_50 && score_50 > 4.0 * score_60 {
            Some(MainsFrequency::Hz50)
        } else if tonal_60 && score_60 > 4.0 * score_50 {
            Some(MainsFrequency::Hz60)
        } else {
            None
        };

        match vote {
            Some(freq) => {
                if self.last_vote == Some(freq) {
                    self.streak = self.streak.saturating_add(1);
                } else {
                    self.last_vote = Some(freq);
                    self.streak = 1;
                }
                if self.streak >= 2 {
                    self.locked = true;
                    return Some(freq);
                }
            }
            None => {
                self.last_vote = None;
                self.streak = 0;
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_steady_state_gain_db(
        sample_rate: f64,
        mode: HumFilterMode,
        auto_hz: MainsFrequency,
        test_freq_hz: f64,
    ) -> f64 {
        let mut filter = NoiseFilter::new(sample_rate, mode, auto_hz);
        let settle_samples = (sample_rate * 1.5) as usize;
        let measure_samples = (sample_rate * 0.5) as usize;
        let omega = 2.0 * PI * test_freq_hz / sample_rate;

        let mut in_sq = 0.0f64;
        let mut out_sq = 0.0f64;

        for i in 0..(settle_samples + measure_samples) {
            let x = (i as f64 * omega).sin() as f32;
            let y = filter.process(x);
            assert!(y.is_finite());
            if i >= settle_samples {
                in_sq += (x as f64) * (x as f64);
                out_sq += (y as f64) * (y as f64);
            }
        }

        let rms_in = (in_sq / measure_samples as f64).sqrt();
        let rms_out = (out_sq / measure_samples as f64).sqrt().max(1.0e-12);
        20.0 * (rms_out / rms_in).log10()
    }

    #[test]
    fn test_butterworth_80hz_response() {
        for &rate in &[44_100.0, 48_000.0, 96_000.0] {
            let g30 = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 30.0);
            let g50 = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 50.0);
            let g60 = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 60.0);
            let g80 = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 80.0);
            let g200 = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 200.0);
            let g1k = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 1000.0);
            let g4k = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 4000.0);

            assert!(g30 < -30.0, "30 Hz at {rate}Hz: {g30} dB");
            assert!((g50 - (-16.4)).abs() < 1.0, "50 Hz at {rate}Hz: {g50} dB");
            assert!((g60 - (-10.4)).abs() < 1.0, "60 Hz at {rate}Hz: {g60} dB");
            assert!((g80 - (-3.0)).abs() < 0.5, "80 Hz at {rate}Hz: {g80} dB");
            assert!(g200.abs() < 0.2, "200 Hz at {rate}Hz: {g200} dB");
            assert!(g1k.abs() < 0.2, "1 kHz at {rate}Hz: {g1k} dB");
            assert!(g4k.abs() < 0.2, "4 kHz at {rate}Hz: {g4k} dB");
        }
    }

    #[test]
    fn test_notch_cascade_60hz_and_50hz() {
        for &rate in &[48_000.0, 96_000.0] {
            for k in 1..=6 {
                let f60 = 60.0 * (k as f64);
                let g = measure_steady_state_gain_db(rate, HumFilterMode::Hum60Hz, MainsFrequency::Hz60, f60);
                assert!(g < -35.0, "60Hz harmonic {f60} Hz at {rate}Hz: {g} dB");
            }
            let g90_hpf = measure_steady_state_gain_db(rate, HumFilterMode::LowCut80Hz, MainsFrequency::Hz60, 90.0);
            let g90_notch = measure_steady_state_gain_db(rate, HumFilterMode::Hum60Hz, MainsFrequency::Hz60, 90.0);
            assert!(
                (g90_notch - g90_hpf).abs() < 0.15,
                "60Hz notches colored 90 Hz at {rate}Hz: hpf={g90_hpf} dB, notch={g90_notch} dB"
            );
            for &pass in &[150.0, 210.0, 440.0, 1000.0] {
                let g = measure_steady_state_gain_db(rate, HumFilterMode::Hum60Hz, MainsFrequency::Hz60, pass);
                assert!(g.abs() < 0.5, "60Hz passband {pass} Hz at {rate}Hz: {g} dB");
            }

            for k in 1..=6 {
                let f50 = 50.0 * (k as f64);
                let g = measure_steady_state_gain_db(rate, HumFilterMode::Hum50Hz, MainsFrequency::Hz50, f50);
                assert!(g < -35.0, "50Hz harmonic {f50} Hz at {rate}Hz: {g} dB");
            }
            for &pass in &[125.0, 175.0, 225.0, 440.0, 1000.0] {
                let g = measure_steady_state_gain_db(rate, HumFilterMode::Hum50Hz, MainsFrequency::Hz50, pass);
                assert!(g.abs() < 0.5, "50Hz passband {pass} Hz at {rate}Hz: {g} dB");
            }
        }
    }

    #[test]
    fn test_off_mode_is_bit_exact() {
        let mut filter = NoiseFilter::new(48_000.0, HumFilterMode::Off, MainsFrequency::Hz60);
        for i in 0..2048 {
            let x = ((i as f32) * 0.137).sin() * 0.42;
            let y = filter.process(x);
            assert_eq!(y.to_bits(), x.to_bits());
        }
    }

    #[test]
    fn test_click_free_mode_transitions() {
        let sr = 48_000.0;
        let mut filter = NoiseFilter::new(sr, HumFilterMode::Off, MainsFrequency::Hz60);
        let omega = 2.0 * PI * 440.0 / sr;
        let modes = [
            HumFilterMode::Off,
            HumFilterMode::LowCut80Hz,
            HumFilterMode::HumAuto,
            HumFilterMode::Hum50Hz,
            HumFilterMode::Hum60Hz,
            HumFilterMode::Off,
        ];

        let mut prev = 0.0f32;
        let mut sample_idx = 0usize;
        for &m in &modes {
            filter.set_config(m, MainsFrequency::Hz50);
            for _ in 0..2000 {
                let x = ((sample_idx as f64 * omega).sin() * 0.25) as f32;
                let y = filter.process(x);
                assert!(y.is_finite());
                if sample_idx > 0 {
                    let delta = (y - prev).abs();
                    assert!(
                        delta < 0.05,
                        "Click detected switching to {:?} at sample {}: delta={}",
                        m,
                        sample_idx,
                        delta
                    );
                }
                prev = y;
                sample_idx += 1;
            }
        }
    }

    #[test]
    fn test_nan_inf_and_denormal_safety() {
        let mut filter = NoiseFilter::new(48_000.0, HumFilterMode::Hum60Hz, MainsFrequency::Hz60);
        assert_eq!(filter.process(f32::NAN), 0.0);
        assert_eq!(filter.process(f32::INFINITY), 0.0);
        assert_eq!(filter.process(f32::NEG_INFINITY), 0.0);

        for i in 0..2000 {
            let y = filter.process(((i as f32) * 0.05).sin() * 0.3);
            assert!(y.is_finite());
        }
        for _ in 0..200_000 {
            let y = filter.process(0.0);
            assert!(y.is_finite());
            assert!(!y.is_subnormal());
        }
        filter.reset();
        assert_eq!(filter.process(0.0), 0.0);
    }

    fn lcg_noise(seed: &mut u64) -> f32 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let u = ((*seed >> 33) as f32) / (u32::MAX as f32);
        (u - 0.5) * 2.0
    }

    #[test]
    fn test_hum_detector_locks_60hz_and_50hz_including_drift() {
        let sr = 48_000.0;
        let cases = [
            (60.0f64, MainsFrequency::Hz60),
            (59.85f64, MainsFrequency::Hz60),
            (50.0f64, MainsFrequency::Hz50),
            (50.15f64, MainsFrequency::Hz50),
        ];

        for &(base_hz, expected) in &cases {
            let mut detector = HumDetector::new(sr);
            let mut seed = 0x1234_5678_9abc_def0u64;
            let mut locked = None;

            for i in 0..(48_000 * 3) {
                let t = (i as f64) / sr;
                let hum = (2.0 * PI * base_hz * t).sin() * 0.008
                    + (2.0 * PI * 2.0 * base_hz * t).sin() * 0.004
                    + (2.0 * PI * 3.0 * base_hz * t).sin() * 0.002;
                let noise = (lcg_noise(&mut seed) as f64) * 0.0005;
                if let Some(freq) = detector.push_sample((hum + noise) as f32) {
                    locked = Some(freq);
                    break;
                }
            }
            assert_eq!(locked, Some(expected), "Failed to lock for {base_hz} Hz");
        }
    }

    #[test]
    fn test_hum_detector_rejects_noise_silence_and_loud_speech() {
        let sr = 48_000.0;
        // Silence
        let mut det = HumDetector::new(sr);
        for _ in 0..(48_000 * 3) {
            assert_eq!(det.push_sample(0.0), None);
        }

        // Pure white noise
        det.reset();
        let mut seed = 0xdead_beef_cafe_babeu64;
        for _ in 0..(48_000 * 3) {
            let n = lcg_noise(&mut seed) * 0.01;
            assert_eq!(det.push_sample(n), None);
        }

        // Loud broadband signal (> 0.05 RMS) even with a 60 Hz component buried inside
        det.reset();
        for i in 0..(48_000 * 3) {
            let t = (i as f64) / sr;
            let speech_proxy = ((2.0 * PI * 220.0 * t).sin() * 0.25)
                + ((2.0 * PI * 60.0 * t).sin() * 0.01);
            assert_eq!(det.push_sample(speech_proxy as f32), None);
        }
    }

    #[test]
    fn test_platform_and_region_defaults() {
        assert_eq!(default_mode_for_platform(false), HumFilterMode::HumAuto);
        assert_eq!(default_mode_for_platform(true), HumFilterMode::Off);

        assert_eq!(mains_hz_for_region_code(Some("US")), MainsFrequency::Hz60);
        assert_eq!(mains_hz_for_region_code(Some("ph")), MainsFrequency::Hz60);
        assert_eq!(mains_hz_for_region_code(Some("TW")), MainsFrequency::Hz60);
        assert_eq!(mains_hz_for_region_code(Some("JP")), MainsFrequency::Hz60);

        assert_eq!(mains_hz_for_region_code(Some("GB")), MainsFrequency::Hz50);
        assert_eq!(mains_hz_for_region_code(Some("DE")), MainsFrequency::Hz50);
        assert_eq!(mains_hz_for_region_code(Some("AU")), MainsFrequency::Hz50);
        assert_eq!(mains_hz_for_region_code(Some("SG")), MainsFrequency::Hz50);
        assert_eq!(mains_hz_for_region_code(None), MainsFrequency::Hz50);
    }
}
