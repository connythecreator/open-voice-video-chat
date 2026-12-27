//! Log-spaced FFT bands for the local microphone.
//!
//! The speaking indicator used to be a decorative animation driven by a
//! scalar level. This module turns the captured frame into a small set of
//! log-spaced bands, computed with a radix-2 FFT and smoothed with a fast
//! attack and a slow release, so a frontend can draw the user's own voice
//! without inventing motion of its own.
//!
//! Everything the transform needs is allocated once in [`SpectrumAnalyzer`].
//! A capture step fills reused buffers and never allocates, which matters
//! because it runs for every audio frame on the call thread.

use std::f32::consts::PI;

use ovvc_media::VOICE_SPECTRUM_BANDS;

/// The bands in one analysed frame. The DTO uses the same count.
pub const BANDS: usize = VOICE_SPECTRUM_BANDS;

/// A band below this level is drawn as silence. A quiet room sits well under
/// it, while speech and a normal microphone level are far above.
const FLOOR_DB: f32 = -60.0;

/// How much of the gap to close in one frame when the level rises.
const ATTACK: f32 = 0.55;

/// How much of the gap to close in one frame when the level falls. At 20 ms
/// per frame this is a roughly 200 ms release, which stops a syllable gap from
/// making the meter flicker.
const RELEASE: f32 = 0.10;

/// The lowest and highest band edges in hertz. Speech energy below 80 Hz is
/// mostly rumble and above 8 kHz mostly hiss, so neither earns a band.
const MIN_HZ: f32 = 80.0;
const MAX_HZ: f32 = 8_000.0;

/// The coherent gain of a Hann window, used to put a bin-centred sine back at
/// its input amplitude.
const HANN_GAIN: f32 = 0.5;

/// A reusable FFT that produces [`BANDS`] smoothed magnitude bands.
pub struct SpectrumAnalyzer {
    channels: usize,
    fft_size: usize,
    window: Vec<f32>,
    re: Vec<f32>,
    im: Vec<f32>,
    /// FFT bin at each band boundary, `BANDS + 1` entries.
    edges: [usize; BANDS + 1],
    bands: [f32; BANDS],
}

impl SpectrumAnalyzer {
    /// Build an analyzer for a device with `sample_rate`, `channels` and
    /// `frame_samples` samples per channel per frame.
    pub fn new(sample_rate: u32, channels: usize, frame_samples: usize) -> Self {
        let channels = channels.max(1);
        let frame_samples = frame_samples.max(1);
        // Twice the frame length gives room for the window and a slightly
        // finer grid than the frame itself, with no extra input latency. The
        // clamp keeps an unusual 8 kHz device and a 96 kHz device both sane.
        let fft_size = (frame_samples * 2).next_power_of_two().clamp(512, 4_096);
        let window = (0..fft_size)
            .map(|index| {
                let x = index as f32 / (fft_size - 1) as f32;
                0.5 - 0.5 * (2.0 * PI * x).cos()
            })
            .collect();
        let mut analyzer = Self {
            channels,
            fft_size,
            window,
            re: vec![0.0; fft_size],
            im: vec![0.0; fft_size],
            edges: [0; BANDS + 1],
            bands: [0.0; BANDS],
        };
        analyzer.build_edges(sample_rate);
        analyzer
    }

    /// Map `MIN_HZ..=MAX_HZ` onto log-spaced FFT bins.
    fn build_edges(&mut self, sample_rate: u32) {
        let nyquist = sample_rate as f32 / 2.0;
        let top = MAX_HZ.min(nyquist);
        // `BANDS` intervals need `BANDS` steps, so the last edge is exactly
        // `top` rather than one step short of it.
        let ratios = BANDS as f32;
        for (index, edge) in self.edges.iter_mut().enumerate() {
            let fraction = index as f32 / ratios;
            let hz = MIN_HZ * (top / MIN_HZ).powf(fraction);
            let bin = (hz * self.fft_size as f32 / sample_rate as f32).round() as usize;
            *edge = bin.clamp(1, self.fft_size / 2 - 1);
        }
        // A very low sample rate can round two edges onto one bin. Keep every
        // band non-empty so a max over the range is always defined.
        for index in 1..self.edges.len() {
            if self.edges[index] <= self.edges[index - 1] {
                self.edges[index] = (self.edges[index - 1] + 1).min(self.fft_size / 2);
            }
        }
    }

    /// Analyse one interleaved capture frame.
    pub fn push_frame(&mut self, frame: &[i16]) {
        let scale = 1.0 / f32::from(i16::MAX);
        for index in 0..self.fft_size {
            self.im[index] = 0.0;
            self.re[index] = match frame.get(index * self.channels) {
                Some(sample) => f32::from(*sample) * scale * self.window[index],
                None => 0.0,
            };
        }
        fft(&mut self.re, &mut self.im);

        let norm = 2.0 / (self.fft_size as f32 * HANN_GAIN);
        for band in 0..BANDS {
            let start = self.edges[band];
            let end = self.edges[band + 1];
            let mut peak = 0.0f32;
            for bin in start..end.max(start + 1) {
                let re = self.re[bin];
                let im = self.im[bin];
                peak = peak.max((re * re + im * im).sqrt());
            }
            let db = 20.0 * (peak * norm + 1e-9).log10();
            let target = ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0);
            self.smooth(band, target);
        }
    }

    /// Release every band toward silence, for a muted or stopped microphone.
    pub fn decay(&mut self) {
        for band in 0..BANDS {
            self.smooth(band, 0.0);
        }
    }

    fn smooth(&mut self, band: usize, target: f32) {
        let rate = if target > self.bands[band] {
            ATTACK
        } else {
            RELEASE
        };
        let next = self.bands[band] + (target - self.bands[band]) * rate;
        // Do not leave a denormal tail that the GUI still has to draw.
        self.bands[band] = if next < 1e-4 { 0.0 } else { next };
    }

    /// The current bands, lowest frequency first.
    pub fn bands(&self) -> [f32; BANDS] {
        self.bands
    }

    /// The band index that contains `hz`, for tests and diagnostics.
    #[cfg(test)]
    fn band_for_hz(&self, sample_rate: u32, hz: f32) -> usize {
        let bin = (hz * self.fft_size as f32 / sample_rate as f32).round() as usize;
        self.edges
            .windows(2)
            .position(|pair| bin >= pair[0] && bin < pair[1])
            .unwrap_or(BANDS - 1)
    }
}

/// In-place radix-2 FFT. `re` and `im` must be the same power-of-two length.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two());
    debug_assert_eq!(n, im.len());

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut len = 2;
    while len <= n {
        let angle = -2.0 * PI / len as f32;
        let (step_re, step_im) = (angle.cos(), angle.sin());
        for start in (0..n).step_by(len) {
            let (mut twiddle_re, mut twiddle_im) = (1.0f32, 0.0f32);
            for offset in 0..len / 2 {
                let even = start + offset;
                let odd = even + len / 2;
                let odd_re = re[odd] * twiddle_re - im[odd] * twiddle_im;
                let odd_im = re[odd] * twiddle_im + im[odd] * twiddle_re;
                re[odd] = re[even] - odd_re;
                im[odd] = im[even] - odd_im;
                re[even] += odd_re;
                im[even] += odd_im;
                let next_re = twiddle_re * step_re - twiddle_im * step_im;
                twiddle_im = twiddle_re * step_im + twiddle_im * step_re;
                twiddle_re = next_re;
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: u32 = 48_000;
    const FRAME_SAMPLES: usize = 960;

    fn analyzer() -> SpectrumAnalyzer {
        SpectrumAnalyzer::new(SAMPLE_RATE, 1, FRAME_SAMPLES)
    }

    fn sine(hz: f32, amplitude: f32) -> Vec<i16> {
        (0..FRAME_SAMPLES)
            .map(|index| {
                let phase = 2.0 * PI * hz * index as f32 / SAMPLE_RATE as f32;
                (phase.sin() * amplitude * f32::from(i16::MAX)) as i16
            })
            .collect()
    }

    #[test]
    fn the_band_edges_span_the_speech_range() {
        let analyzer = analyzer();
        let hz = |bin: usize| bin as f32 * SAMPLE_RATE as f32 / analyzer.fft_size as f32;
        assert!(
            hz(analyzer.edges[0]) <= 100.0,
            "the first edge must reach the low end: {}",
            hz(analyzer.edges[0])
        );
        let top = hz(analyzer.edges[BANDS]);
        assert!(
            (top - MAX_HZ).abs() < 100.0,
            "the last edge must reach {MAX_HZ} Hz, got {top}"
        );
    }

    #[test]
    fn a_440_hz_frame_puts_most_energy_in_its_band() {
        let mut analyzer = analyzer();
        let frame = sine(440.0, 0.8);
        // A few frames let the attack smoothing reach the steady level.
        for _ in 0..8 {
            analyzer.push_frame(&frame);
        }
        let bands = analyzer.bands();
        let expected = analyzer.band_for_hz(SAMPLE_RATE, 440.0);
        let loudest = bands
            .iter()
            .enumerate()
            .max_by(|left, right| left.1.total_cmp(right.1))
            .map(|(index, _)| index)
            .expect("bands");
        assert_eq!(
            loudest, expected,
            "440 Hz must land in band {expected}, got {bands:?}"
        );
        assert!(
            bands[expected] > 0.25,
            "the tone must be visible: {bands:?}"
        );
        for (index, level) in bands.iter().enumerate() {
            if index != expected {
                assert!(
                    *level < bands[expected],
                    "band {index} ({level}) must stay under the tone"
                );
            }
        }
    }

    #[test]
    fn silence_is_flat() {
        let mut analyzer = analyzer();
        let silence = vec![0i16; FRAME_SAMPLES];
        for _ in 0..8 {
            analyzer.push_frame(&silence);
        }
        assert_eq!(analyzer.bands(), [0.0; BANDS]);
    }

    #[test]
    fn silence_releases_a_previous_tone_to_flat() {
        let mut analyzer = analyzer();
        let frame = sine(440.0, 0.8);
        for _ in 0..8 {
            analyzer.push_frame(&frame);
        }
        let silence = vec![0i16; FRAME_SAMPLES];
        for _ in 0..120 {
            analyzer.push_frame(&silence);
        }
        let bands = analyzer.bands();
        assert!(
            bands.iter().all(|level| *level < 0.005),
            "the meter must fall to silence: {bands:?}"
        );
        let loudest = bands.iter().cloned().fold(0.0f32, f32::max);
        let quietest = bands.iter().cloned().fold(1.0f32, f32::min);
        assert!(
            loudest - quietest < 0.005,
            "silence must be flat, not a shape: {bands:?}"
        );
    }

    #[test]
    fn a_muted_microphone_releases_without_a_frame() {
        let mut analyzer = analyzer();
        let frame = sine(1_000.0, 0.8);
        for _ in 0..8 {
            analyzer.push_frame(&frame);
        }
        assert!(analyzer.bands().iter().any(|level| *level > 0.1));
        for _ in 0..120 {
            analyzer.decay();
        }
        assert_eq!(analyzer.bands(), [0.0; BANDS]);
    }
}
