//! Enhanced Freeverb with room-size scaling from intimate room to concert hall.
//!
//! Architecture:
//! - Optional pre-delay (0–40ms) simulating distance to first wall reflection.
//! - 8 parallel lowpass feedback comb filters per channel with stereo spread.
//! - 4 series allpass filters per channel for dense phase diffusion.
//! - Soft-clip output limiter for safe headphone monitoring at high reverb.
//! - Single composite slider maps 0.0–1.0 to musical parameter curves.
//! - Real-time safe: NaN/Inf sanitized, denormals flushed, sample-rate scaled.

const BASE_SAMPLE_RATE: f64 = 48_000.0;
const STEREO_SPREAD: usize = 23;
const MAX_PREDELAY_SAMPLES: usize = 1920; // 40ms at 48kHz
const DENORMAL_THRESHOLD: f32 = 1.0e-20;

// Comb filter delay lengths tuned for 48kHz (scaled from 44.1kHz Freeverb reference)
const COMB_TUNING_L: [usize; 8] = [1217, 1293, 1417, 1494, 1556, 1653, 1726, 1803];
const ALLPASS_TUNING_L: [usize; 4] = [245, 372, 480, 606];

#[inline(always)]
fn flush_denormal_and_sanitize(v: f32) -> f32 {
    if !v.is_finite() || v.abs() < DENORMAL_THRESHOLD {
        0.0
    } else {
        v
    }
}

#[inline(always)]
fn sanitize_unit_float(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn scale_samples(base: usize, scale: f64) -> usize {
    ((base as f64) * scale).round().max(1.0) as usize
}

struct CombFilter {
    buffer: Vec<f32>,
    buf_idx: usize,
    filter_store: f32,
    damp: f32,
    feedback: f32,
}

impl CombFilter {
    fn new(size: usize) -> Self {
        let len = size.max(1);
        Self {
            buffer: vec![0.0; len],
            buf_idx: 0,
            filter_store: 0.0,
            damp: 0.2,
            feedback: 0.5,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.buf_idx = 0;
        self.filter_store = 0.0;
    }

    #[inline(always)]
    fn process(&mut self, input: f32) -> f32 {
        let output = flush_denormal_and_sanitize(self.buffer[self.buf_idx]);
        self.filter_store = flush_denormal_and_sanitize(
            output * (1.0 - self.damp) + self.filter_store * self.damp,
        );
        self.buffer[self.buf_idx] =
            flush_denormal_and_sanitize(input + self.filter_store * self.feedback);
        self.buf_idx += 1;
        if self.buf_idx >= self.buffer.len() {
            self.buf_idx = 0;
        }
        output
    }

    fn set_damp(&mut self, val: f32) {
        self.damp = sanitize_unit_float(val);
    }

    fn set_feedback(&mut self, val: f32) {
        self.feedback = if val.is_finite() {
            val.clamp(0.0, 0.98)
        } else {
            0.0
        };
    }
}

struct AllpassFilter {
    buffer: Vec<f32>,
    buf_idx: usize,
    feedback: f32,
}

impl AllpassFilter {
    fn new(size: usize) -> Self {
        let len = size.max(1);
        Self {
            buffer: vec![0.0; len],
            buf_idx: 0,
            feedback: 0.5,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.buf_idx = 0;
    }

    #[inline(always)]
    fn process(&mut self, input: f32) -> f32 {
        let buf_out = flush_denormal_and_sanitize(self.buffer[self.buf_idx]);
        let output = flush_denormal_and_sanitize(-input + buf_out);
        self.buffer[self.buf_idx] = flush_denormal_and_sanitize(input + buf_out * self.feedback);
        self.buf_idx += 1;
        if self.buf_idx >= self.buffer.len() {
            self.buf_idx = 0;
        }
        output
    }
}

struct PreDelay {
    buffer: Vec<f32>,
    write_idx: usize,
    delay_samples: usize,
}

impl PreDelay {
    fn new(max_samples: usize) -> Self {
        Self {
            buffer: vec![0.0; max_samples.max(1) + 1],
            write_idx: 0,
            delay_samples: 0,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write_idx = 0;
    }

    fn set_delay(&mut self, samples: usize) {
        self.delay_samples = samples.min(self.buffer.len() - 1);
    }

    #[inline(always)]
    fn process(&mut self, input: f32) -> f32 {
        let len = self.buffer.len();
        self.buffer[self.write_idx] = input;
        let read_idx = (self.write_idx + len - self.delay_samples) % len;
        let output = self.buffer[read_idx];
        self.write_idx = (self.write_idx + 1) % len;
        output
    }
}

pub struct Freeverb {
    combs_l: Vec<CombFilter>,
    combs_r: Vec<CombFilter>,
    allpasses_l: Vec<AllpassFilter>,
    allpasses_r: Vec<AllpassFilter>,
    predelay: PreDelay,
    max_predelay_samples: usize,
    room_size: f32,
    damp: f32,
    wet: f32,
    dry: f32,
    width: f32,
    input_scale: f32,
    last_amount: f32,
}

impl Default for Freeverb {
    fn default() -> Self {
        Self::new(BASE_SAMPLE_RATE)
    }
}

impl Freeverb {
    pub fn new(sample_rate: f64) -> Self {
        let valid_rate = if sample_rate.is_finite() {
            sample_rate.clamp(8_000.0, 384_000.0)
        } else {
            BASE_SAMPLE_RATE
        };
        let scale = valid_rate / BASE_SAMPLE_RATE;
        let spread = scale_samples(STEREO_SPREAD, scale);
        let max_predelay_samples = scale_samples(MAX_PREDELAY_SAMPLES, scale);

        let mut combs_l = Vec::with_capacity(COMB_TUNING_L.len());
        let mut combs_r = Vec::with_capacity(COMB_TUNING_L.len());

        for &len in COMB_TUNING_L.iter() {
            let scaled = scale_samples(len, scale);
            combs_l.push(CombFilter::new(scaled));
            combs_r.push(CombFilter::new(scaled + spread));
        }

        let mut allpasses_l = Vec::with_capacity(ALLPASS_TUNING_L.len());
        let mut allpasses_r = Vec::with_capacity(ALLPASS_TUNING_L.len());

        for &len in ALLPASS_TUNING_L.iter() {
            let scaled = scale_samples(len, scale);
            allpasses_l.push(AllpassFilter::new(scaled));
            allpasses_r.push(AllpassFilter::new(scaled + spread));
        }

        Self {
            combs_l,
            combs_r,
            allpasses_l,
            allpasses_r,
            predelay: PreDelay::new(max_predelay_samples),
            max_predelay_samples,
            room_size: 0.5,
            damp: 0.5,
            wet: 0.0,
            dry: 1.0,
            width: 1.0,
            input_scale: 0.015,
            last_amount: -1.0, // Force first update
        }
    }

    /// Zero all internal delay lines so stale tails never burst on unmute or device switch.
    pub fn reset(&mut self) {
        for c in self.combs_l.iter_mut() {
            c.reset();
        }
        for c in self.combs_r.iter_mut() {
            c.reset();
        }
        for a in self.allpasses_l.iter_mut() {
            a.reset();
        }
        for a in self.allpasses_r.iter_mut() {
            a.reset();
        }
        self.predelay.reset();
    }

    /// Map a 0.0–1.0 slider value to musical reverb parameters.
    ///
    /// | Slider  | Room Type    | Wet   | Feedback | Damp | Pre-delay |
    /// |---------|-------------|-------|----------|------|-----------|
    /// | 0%      | Off         | 0%    | —        | —    | 0ms       |
    /// | ~15%    | Small Room  | ~1.2% | 0.80     | 0.61 | ~0.9ms    |
    /// | ~35%    | Studio      | ~6.7% | 0.83     | 0.48 | ~5ms      |
    /// | ~55%    | Large Hall  | ~16%  | 0.86     | 0.36 | ~12ms     |
    /// | ~80%    | Concert Hall| ~35%  | 0.90     | 0.20 | ~26ms     |
    /// | 100%    | Cathedral   | ~55%  | 0.95     | 0.08 | ~40ms     |
    pub fn set_reverb_amount(&mut self, amount: f32) {
        let amount = sanitize_unit_float(amount);

        // Skip update if value hasn't meaningfully changed
        if (amount - self.last_amount).abs() < 0.001 {
            return;
        }
        self.last_amount = amount;

        if amount <= 0.001 {
            self.wet = 0.0;
            self.dry = 1.0;
            return;
        }

        // Wet mix curve:
        // - 1%–9%: Gentle subtle onset (starts low so 1-9 is kept subtle as requested)
        // - 10%–24% [Small Room]: Noticeable boost so intimate room acoustics are clearly heard
        // - 25%–49% [Studio]: Audible and present studio room ambiance
        // - 50%–100% [Large Hall, Concert Hall, Cathedral]: Smoothly transitions into hall/cathedral levels
        self.wet = if amount < 0.10 {
            amount * 0.50
        } else if amount < 0.50 {
            0.05 + (amount - 0.10) * (0.15 / 0.40)
        } else {
            0.20 + (amount - 0.50) * (0.35 / 0.50)
        };

        // Room size -> comb feedback: 0.40 (clear reflections) to 0.95 (cathedral)
        self.room_size = 0.40 + amount * 0.55;

        // Damping: 0.65 (warm room) to 0.08 (bright cathedral shimmer)
        self.damp = 0.65 - amount * 0.57;

        // Stereo width: 0.6 (studio stereo) to 1.0 (full panoramic spread)
        self.width = 0.6 + amount * 0.4;

        // Pre-delay: 0ms to ~40ms
        self.predelay
            .set_delay((amount * amount * self.max_predelay_samples as f32) as usize);

        // Input gain into comb network
        self.input_scale = 0.022 + amount * 0.015;

        // Dry stays locked at 100% — direct zero-latency voice is never compromised
        self.dry = 1.0;

        self.update_parameters();
    }

    fn update_parameters(&mut self) {
        let feedback = (self.room_size * 0.28 + 0.7).min(0.95);
        for c in self.combs_l.iter_mut() {
            c.set_feedback(feedback);
            c.set_damp(self.damp);
        }
        for c in self.combs_r.iter_mut() {
            c.set_feedback(feedback);
            c.set_damp(self.damp);
        }
    }

    /// Process one mono input sample -> stereo (left, right) with reverb.
    ///
    /// The dry path passes through at zero latency. The wet (reverb) tail
    /// blossoms behind it naturally — no perceivable delay on the direct voice.
    #[inline(always)]
    pub fn process(&mut self, input: f32) -> (f32, f32) {
        let clean_input = if input.is_finite() {
            input.clamp(-4.0, 4.0)
        } else {
            0.0
        };

        if self.wet <= 0.0001 {
            return (
                soft_clip(clean_input * self.dry),
                soft_clip(clean_input * self.dry),
            );
        }

        // Pre-delay for spatial depth (only affects wet path)
        let delayed = self.predelay.process(clean_input);
        let scaled_in = delayed * self.input_scale;

        let mut out_l = 0.0f32;
        let mut out_r = 0.0f32;

        for c in self.combs_l.iter_mut() {
            out_l += c.process(scaled_in);
        }
        for c in self.combs_r.iter_mut() {
            out_r += c.process(scaled_in);
        }

        for a in self.allpasses_l.iter_mut() {
            out_l = a.process(out_l);
        }
        for a in self.allpasses_r.iter_mut() {
            out_r = a.process(out_r);
        }

        // Stereo width matrix
        let wet1 = self.wet * (self.width * 0.5 + 0.5);
        let wet2 = self.wet * ((1.0 - self.width) * 0.5);

        let left = clean_input * self.dry + out_l * wet1 + out_r * wet2;
        let right = clean_input * self.dry + out_r * wet1 + out_l * wet2;

        // Soft-clip to prevent headphone distortion at high reverb + loud input
        (soft_clip(left), soft_clip(right))
    }
}

/// Fast tanh approximation (Padé approximant, accurate to ~0.1% for |x| < 3).
/// Prevents clipping artifacts while preserving natural vocal dynamics.
#[inline(always)]
fn soft_clip(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    if x.abs() >= 3.0 {
        return x.signum();
    }
    let x2 = x * x;
    x * (27.0 + x2) / (27.0 + 9.0 * x2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nan_and_inf_safety() {
        let mut verb = Freeverb::new(48_000.0);
        verb.set_reverb_amount(f32::NAN);
        let (l, r) = verb.process(f32::NAN);
        assert!(l.is_finite() && r.is_finite());

        verb.set_reverb_amount(0.8);
        let (l, r) = verb.process(f32::INFINITY);
        assert!(l.is_finite() && r.is_finite());
        let (l, r) = verb.process(f32::NEG_INFINITY);
        assert!(l.is_finite() && r.is_finite());
        let (l, r) = verb.process(f32::NAN);
        assert!(l.is_finite() && r.is_finite());

        // Subsequent valid audio remains finite and unpoisoned
        for _ in 0..2000 {
            let (l, r) = verb.process(0.25);
            assert!(l.is_finite() && r.is_finite());
            assert!(l.abs() <= 1.0 && r.abs() <= 1.0);
        }
    }

    #[test]
    fn test_denormal_flush_and_reset() {
        let mut verb = Freeverb::new(48_000.0);
        verb.set_reverb_amount(1.0);
        for _ in 0..500 {
            let _ = verb.process(0.5);
        }
        verb.reset();
        let (l, r) = verb.process(0.0);
        assert_eq!(l, 0.0);
        assert_eq!(r, 0.0);

        // Long silence should decay cleanly to exact 0.0 without subnormals
        verb.set_reverb_amount(0.5);
        let _ = verb.process(0.5);
        for _ in 0..200_000 {
            let (l, r) = verb.process(0.0);
            assert!(!l.is_subnormal() && !r.is_subnormal());
        }
    }

    #[test]
    fn test_soft_clip_bounds() {
        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 0.0);
        assert_eq!(soft_clip(f32::NEG_INFINITY), 0.0);
        assert_eq!(soft_clip(10.0), 1.0);
        assert_eq!(soft_clip(-10.0), -1.0);
        assert!((soft_clip(0.0) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn test_sample_rate_scaling() {
        for &rate in &[44_100.0, 48_000.0, 96_000.0, f64::NAN] {
            let mut verb = Freeverb::new(rate);
            verb.set_reverb_amount(0.6);
            for _ in 0..1000 {
                let (l, r) = verb.process(0.2);
                assert!(l.is_finite() && r.is_finite());
            }
        }
    }
}
