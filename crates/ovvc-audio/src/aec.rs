//! A small linear acoustic echo canceller for the microphone path.
//!
//! The far-end signal written to the speaker is the reference. The canceller
//! keeps a short history of that reference and subtracts an adaptively
//! estimated echo from each microphone sample. The filter is sparse: one tap
//! every [`TAP_SPACING`] samples, which covers a room-sized delay range at a
//! fraction of the multiply count of a dense filter at 48 kHz.
//!
//! This is a linear canceller. It handles the direct path and early
//! reflections; it does not model a long, rapidly changing reverb tail, and it
//! freezes adaptation while the local talker is much louder than the estimated
//! echo (double talk), so the local voice is never learned as echo.

/// Filter taps. At 48 kHz and a spacing of four samples this covers 43 ms.
const TAPS: usize = 512;
/// Samples between taps. Four keeps the delay resolution at about 0.08 ms.
const TAP_SPACING: usize = 4;
/// Reference history length in samples.
const HISTORY: usize = TAPS * TAP_SPACING;
/// Adaptation step for the normalised least-mean-squares update.
const STEP: f32 = 0.35;
/// A reference frame quieter than this (mean square, `i16` scale) does not
/// update the filter; adapting to near-silence only adds noise.
const REFERENCE_FLOOR: f32 = 64.0;
/// A small constant that keeps the normalisation finite.
const EPSILON: f32 = 1.0e-3;

/// A sparse normalised-LMS echo canceller.
#[derive(Debug, Clone)]
pub struct EchoCanceller {
    reference: Vec<f32>,
    position: usize,
    weights: Vec<f32>,
    /// Mean square of the last reference frame, used to normalise the update.
    reference_power: f32,
    /// How much of the last frame the filter removed, for diagnostics.
    last_erle_db: f32,
}

impl Default for EchoCanceller {
    fn default() -> Self {
        Self::new()
    }
}

impl EchoCanceller {
    pub fn new() -> Self {
        Self {
            reference: vec![0.0; HISTORY],
            position: 0,
            weights: vec![0.0; TAPS],
            reference_power: 0.0,
            last_erle_db: 0.0,
        }
    }

    /// Add one played frame to the reference history.
    ///
    /// The caller passes exactly what the speaker is about to render, so the
    /// canceller follows the delayed playback path rather than the mixer.
    pub fn push_reference(&mut self, samples: &[i16]) {
        let mut sum_squares = 0.0f64;
        for &sample in samples {
            self.reference[self.position] = f32::from(sample);
            self.position = (self.position + 1) % HISTORY;
            let value = f32::from(sample);
            sum_squares += f64::from(value * value);
        }
        self.reference_power = if samples.is_empty() {
            0.0
        } else {
            (sum_squares / samples.len() as f64) as f32
        };
    }

    /// Subtract the estimated echo from `capture` in place.
    ///
    /// Returns the echo return loss enhancement in dB for the frame: a
    /// positive value means the filter removed energy. The caller can ignore
    /// it; it exists for tests and a future diagnostics row.
    pub fn process(&mut self, capture: &mut [i16]) -> f32 {
        // The delay history covers `HISTORY` samples. A longer caller buffer
        // cannot be indexed as one frame, so process it in aligned chunks.
        if capture.len() > HISTORY {
            let mut erle = 0.0;
            for chunk in capture.chunks_mut(HISTORY) {
                erle = self.process(chunk);
            }
            return erle;
        }
        // A local talker louder than the far end is double talk. The echo path
        // always loses energy, so a microphone frame well above the reference
        // means the local voice dominates and adaptation must pause. This is a
        // frame-level test; a per-sample test freezes as soon as the filter has
        // any estimate at all and never converges from cold.
        let raw_energy: f64 = capture.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
        let capture_rms = if capture.is_empty() {
            0.0
        } else {
            (raw_energy / capture.len() as f64).sqrt() as f32
        };
        let reference_rms = self.reference_power.sqrt();
        let near_end = capture_rms > reference_rms * 1.5 + 100.0;

        let mut capture_energy = 0.0f64;
        let mut residual_energy = 0.0f64;
        // A reference frame that is effectively silent cannot identify an
        // echo path, so only subtract what the weights already hold.
        let adapt = self.reference_power > REFERENCE_FLOOR && !near_end;
        let normaliser = self.reference_power.max(REFERENCE_FLOOR) + EPSILON;
        // The newest reference sample is just behind the write cursor. The
        // whole capture frame compares against that same history; playback and
        // capture frames are block-aligned by the service.
        let anchor = self.position;
        let len = capture.len();

        for (offset, sample) in capture.iter_mut().enumerate() {
            let input = f32::from(*sample);
            capture_energy += f64::from(input * input);
            // The block spans the last `len` reference samples: the final
            // sample of the block is the newest reference sample.
            let now = anchor + HISTORY - (len - offset);

            let mut estimate = 0.0f32;
            let mut tap_energy = 0.0f32;
            for (tap, weight) in self.weights.iter().enumerate() {
                let index = (now + HISTORY - tap * TAP_SPACING) % HISTORY;
                let delayed = self.reference[index];
                estimate += weight * delayed;
                tap_energy += delayed * delayed;
            }

            let residual = input - estimate;
            residual_energy += f64::from(residual * residual);

            if adapt {
                let step = STEP / (tap_energy.max(normaliser) + EPSILON);
                for (tap, weight) in self.weights.iter_mut().enumerate() {
                    let index = (now + HISTORY - tap * TAP_SPACING) % HISTORY;
                    *weight += step * residual * self.reference[index];
                }
            }

            *sample = residual.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        }

        self.last_erle_db = if residual_energy <= 0.0 || capture_energy <= 0.0 {
            0.0
        } else {
            (10.0 * (capture_energy / residual_energy).log10()) as f32
        };
        self.last_erle_db
    }

    /// The echo return loss enhancement of the last processed frame, in dB.
    pub const fn last_erle_db(&self) -> f32 {
        self.last_erle_db
    }

    /// Forget every learned coefficient. Used when the playback device
    /// changes, because the room and the path are no longer the same.
    pub fn reset(&mut self) {
        self.reference.fill(0.0);
        self.weights.fill(0.0);
        self.position = 0;
        self.reference_power = 0.0;
        self.last_erle_db = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn energy(samples: &[i16]) -> f64 {
        samples
            .iter()
            .map(|sample| f64::from(*sample) * f64::from(*sample))
            .sum()
    }

    /// A synthetic echo path: the capture is a delayed, attenuated copy of the
    /// reference. The delay is a multiple of the tap spacing so one tap can
    /// model it exactly.
    #[test]
    fn the_filter_cancels_a_delayed_echo() {
        const FRAME: usize = 960;
        const DELAY: usize = 64;
        let mut canceller = EchoCanceller::new();
        let mut seed = 0x1234_5678u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            // A deterministic wide-band signal between about -9000 and 9000.
            ((seed >> 16) as i16) / 3
        };

        let frames = 40;
        let mut reference = vec![0i16; (frames + 1) * FRAME + DELAY];
        for sample in reference.iter_mut() {
            *sample = noise();
        }

        let mut last_raw = 0.0;
        let mut last_residual = 0.0;
        for frame in 0..frames {
            let start = frame * FRAME;
            let played = &reference[start..start + FRAME];
            canceller.push_reference(played);
            if frame == 0 {
                // No earlier reference exists to echo on the first frame.
                continue;
            }

            // The microphone hears the frame that was played `DELAY` samples
            // earlier, attenuated.
            let echo = &reference[start - DELAY..start + FRAME - DELAY];
            let mut capture: Vec<i16> = echo
                .iter()
                .map(|sample| (*sample as f32 * 0.5) as i16)
                .collect();
            let raw = energy(&capture);
            let erle = canceller.process(&mut capture);
            if frame + 1 == frames {
                last_raw = raw;
                last_residual = energy(&capture);
                assert!(erle > 13.0, "the last frame only removed {erle:.1} dB");
            }
        }

        assert!(
            last_residual < last_raw * 0.05,
            "echo residual {last_residual:.0} is not 13 dB below {last_raw:.0}"
        );
    }

    #[test]
    fn silence_and_an_empty_frame_are_safe() {
        let mut canceller = EchoCanceller::new();
        assert_eq!(canceller.process(&mut []), 0.0);
        let mut silence = vec![0i16; 32];
        assert_eq!(canceller.process(&mut silence), 0.0);
        canceller.push_reference(&[]);
        canceller.reset();
    }

    #[test]
    fn a_reset_forgets_the_learned_path() {
        let mut canceller = EchoCanceller::new();
        canceller.push_reference(&[1000i16; 960]);
        let mut capture = vec![500i16; 960];
        canceller.process(&mut capture);
        canceller.reset();
        assert_eq!(canceller.last_erle_db(), 0.0);
    }

    #[test]
    fn a_frame_longer_than_the_history_is_chunked() {
        let mut canceller = EchoCanceller::new();
        canceller.push_reference(&[1000i16; 960]);
        let mut capture = vec![500i16; HISTORY + 512];
        canceller.process(&mut capture);
    }
}
