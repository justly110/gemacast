use std::collections::VecDeque;

use crate::audio::{
    MAX_OPUS_PACKET_SIZE, OPUS_FRAME_SAMPLES, OPUS_FRAME_SIZE, OPUS_SAMPLE_RATE,
};
use crate::domain::types::AudioBitrate;
use crate::stream::streamer::encode::encode_frame;

pub const MIC_OPUS_BITRATE: i32 = 64_000;

const MAX_INPUT_BUFFER_SAMPLES: usize = 48_000 * 2;
const MAX_READY_MONO_SAMPLES: usize = 48_000 * 2;
const MAX_INPUT_SAMPLE_RATE: u32 = 384_000;

pub struct MicFrameEncoder {
    encoder: opus::Encoder,
    input_sample_rate: u32,
    input_buf: VecDeque<f32>,
    /// Read position (in input samples) relative to `input_buf` front.
    read_pos: f64,
    ready_mono: VecDeque<f32>,
    seq_num: u64,
    dropped_input_samples: u64,
}

impl MicFrameEncoder {
    pub fn new(input_sample_rate: u32) -> Result<Self, String> {
        if input_sample_rate == 0 || input_sample_rate > MAX_INPUT_SAMPLE_RATE {
            return Err(format!("unsupported microphone input sample rate: {input_sample_rate}"));
        }
        let mut encoder = opus::Encoder::new(
            OPUS_SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::Voip,
        )
        .map_err(|e| format!("failed to create Opus encoder: {e}"))?;
        encoder
            .set_bitrate(opus::Bitrate::Bits(MIC_OPUS_BITRATE))
            .map_err(|e| format!("failed to set Opus bitrate: {e}"))?;

        Ok(Self {
            encoder,
            input_sample_rate,
            input_buf: VecDeque::new(),
            read_pos: 0.0,
            ready_mono: VecDeque::new(),
            seq_num: 0,
            dropped_input_samples: 0,
        })
    }

    pub fn push_mono_samples(&mut self, samples: &[f32]) {
        for &sample in samples {
            if self.input_buf.len() >= MAX_INPUT_BUFFER_SAMPLES {
                self.input_buf.pop_front();
                self.read_pos = (self.read_pos - 1.0).max(0.0);
                self.dropped_input_samples = self.dropped_input_samples.saturating_add(1);
            }
            self.input_buf.push_back(sample);
        }

        let step = f64::from(self.input_sample_rate) / f64::from(OPUS_SAMPLE_RATE);
        // Linear interpolation at `read_pos` needs samples floor(pos) and floor(pos)+1,
        // so hold the last input sample as lookahead until the next call provides more.
        while (self.read_pos.floor() as usize) + 1 < self.input_buf.len() {
            let idx = self.read_pos.floor() as usize;
            let frac = (self.read_pos - idx as f64) as f32;
            let a = self.input_buf[idx];
            let b = self.input_buf[idx + 1];
            let interpolated = a + (b - a) * frac;
            self.ready_mono.push_back(interpolated);
            self.read_pos += step;
        }

        // Discard whole input samples already behind the read position while keeping
        // the interpolation anchor at the front of the queue.
        let drop_n = (self.read_pos.floor() as usize).min(self.input_buf.len().saturating_sub(1));
        if drop_n > 0 {
            self.input_buf.drain(..drop_n);
            self.read_pos -= drop_n as f64;
        }

        if self.ready_mono.len() > MAX_READY_MONO_SAMPLES {
            let excess = self.ready_mono.len() - MAX_READY_MONO_SAMPLES;
            self.ready_mono.drain(..excess);
            self.dropped_input_samples = self.dropped_input_samples.saturating_add(excess as u64);
        }
    }

    pub fn pop_encoded_frame(&mut self, muted: bool) -> Result<Option<Vec<u8>>, String> {
        if !muted && self.ready_mono.len() < OPUS_FRAME_SIZE {
            return Ok(None);
        }
        let mut stereo = [0.0f32; OPUS_FRAME_SAMPLES];
        for i in 0..OPUS_FRAME_SIZE {
            let popped = self.ready_mono.pop_front().unwrap_or(0.0);
            let sample = if muted { 0.0 } else { popped };
            stereo[2 * i] = sample;
            stereo[2 * i + 1] = sample;
        }

        let mut opus_buf = [0u8; MAX_OPUS_PACKET_SIZE];
        let mut packet_buf = Vec::with_capacity(512);
        encode_frame(
            &stereo,
            Some(&mut self.encoder),
            AudioBitrate::Opus(MIC_OPUS_BITRATE),
            self.seq_num,
            &mut opus_buf,
            &mut packet_buf,
        )
        .map_err(|e| format!("failed to encode microphone Opus frame: {e}"))?;
        self.seq_num = self.seq_num.wrapping_add(1);
        Ok(Some(packet_buf))
    }

    pub fn dropped_input_samples(&self) -> u64 {
        self.dropped_input_samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{FORMAT_OPUS, FORMAT_SILENCE, SEQ_NUM_SIZE};
    use crate::audio::create_opus_decoder;
    use crate::stream::mic::packet::parse_mic_audio_packet;

    #[test]
    fn rejects_invalid_sample_rates() {
        assert!(MicFrameEncoder::new(0).is_err());
        assert!(MicFrameEncoder::new(384_001).is_err());
        assert!(MicFrameEncoder::new(384_000).is_ok());
        assert!(MicFrameEncoder::new(16_000).is_ok());
    }

    #[test]
    fn sine_48k_produces_decodable_opus() {
        let mut enc = MicFrameEncoder::new(48_000).unwrap();
        let input: Vec<f32> = (0..9600)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin())
            .collect();
        enc.push_mono_samples(&input);

        let packet = enc.pop_encoded_frame(false).unwrap().expect("one frame ready");
        assert_eq!(packet[SEQ_NUM_SIZE], FORMAT_OPUS);
        let raw = parse_mic_audio_packet(&packet).unwrap();
        assert_eq!(raw.payload_len, packet.len() - 9);

        let mut decoder = create_opus_decoder().unwrap();
        let mut out = [0.0f32; OPUS_FRAME_SAMPLES];
        let frames = decoder
            .decode_float(&packet[SEQ_NUM_SIZE + 1..], &mut out, false)
            .unwrap();
        assert_eq!(frames, 480);
    }

    #[test]
    fn resamples_44100_and_16000_one_second_to_about_100_frames() {
        for rate in [44_100u32, 16_000u32] {
            let mut enc = MicFrameEncoder::new(rate).unwrap();
            let chunk = rate as usize / 100; // 10 ms
            let total_frames = 100;
            let mut produced = 0usize;
            for tick in 0..total_frames {
                let samples: Vec<f32> = (0..chunk)
                    .map(|j| {
                        let n = (tick * chunk + j) as f32;
                        0.3 * (2.0 * std::f32::consts::PI * 440.0 * n / rate as f32).sin()
                    })
                    .collect();
                enc.push_mono_samples(&samples);
                while enc.pop_encoded_frame(false).unwrap().is_some() {
                    produced += 1;
                }
            }
            assert!(
                produced.abs_diff(100) <= 2,
                "rate {rate}: expected ~100 frames, got {produced}"
            );
        }
    }

    #[test]
    fn silence_and_muted_produce_empty_silence_packets() {
        let mut enc = MicFrameEncoder::new(48_000).unwrap();
        enc.push_mono_samples(&[0.0f32; 960]);
        let silence = enc.pop_encoded_frame(false).unwrap().unwrap();
        assert_eq!(silence.len(), 9);
        assert_eq!(silence[SEQ_NUM_SIZE], FORMAT_SILENCE);
        assert!(parse_mic_audio_packet(&silence).unwrap().is_silence);

        let mut enc2 = MicFrameEncoder::new(48_000).unwrap();
        enc2.push_mono_samples(&[0.8f32; 1440]);
        let muted = enc2.pop_encoded_frame(true).unwrap().unwrap();
        assert_eq!(muted.len(), 9);
        assert_eq!(muted[SEQ_NUM_SIZE], FORMAT_SILENCE);

        assert!(enc2.pop_encoded_frame(false).unwrap().is_some());
    }

    #[test]
    fn oversized_input_is_bounded_and_counted() {
        let mut enc = MicFrameEncoder::new(48_000).unwrap();
        let huge = vec![0.25f32; MAX_INPUT_BUFFER_SAMPLES + 10_000];
        enc.push_mono_samples(&huge);
        assert!(enc.dropped_input_samples() > 0);
    }
}
