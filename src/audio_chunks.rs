use std::fs::{self, File};
use std::io::{Cursor, ErrorKind};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use hound::{SampleFormat, WavSpec, WavWriter};
use symphonia::core::{audio::SampleBuffer, errors::Error, io::MediaSourceStream, probe::Hint};

use crate::recorder::{detect_audio_format, ensure_audio_has_signal};

const MAX_SECONDS: u64 = 300;
const MAX_WAV_HEADER_BYTES: u64 = 68;
const MAX_BYTES: u64 = 25 * 1024 * 1024;

/// Pass through inputs with a known, short duration. Otherwise emit
/// independently playable WAVs on frame boundaries, retaining at most one chunk.
pub fn for_each_chunk(path: &Path, mut visit: impl FnMut(&str, &[u8]) -> Result<()>) -> Result<()> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    ensure!(len > 0, "音频文件为空: {}", path.display());
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let mut reader = symphonia::default::get_probe()
        .format(&hint, stream, &Default::default(), &Default::default())
        .context("无法读取音频格式")?
        .format;
    let track = reader.default_track().context("未找到音轨")?;
    let id = track.id;
    let params = &track.codec_params;
    let format = detect_audio_format(path);
    // MP3 frame counts may be bitrate-based estimates.
    if format != "mpeg"
        && len <= MAX_BYTES
        && let (Some(frames), Some(base)) = (params.n_frames, params.time_base)
        && frames > 0
        && base.numer > 0
        && base.denom > 0
        && u128::from(frames) * u128::from(base.numer)
            <= u128::from(MAX_SECONDS) * u128::from(base.denom)
    {
        ensure_audio_has_signal(path)?;
        return visit(format, &fs::read(path)?);
    }

    let mut decoder = symphonia::default::get_codecs()
        .make(params, &Default::default())
        .context("无法解码音频以分段转写")?;
    let mut pending = Vec::new();
    let mut spec = None;
    let mut emitted = false;
    loop {
        let packet = match reader.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(err.into()),
        };
        if packet.track_id() != id {
            continue;
        }
        let decoded = decoder.decode(&packet)?;
        let signal = *decoded.spec();
        ensure!(
            spec.get_or_insert(signal) == &signal,
            "音轨中途改变了采样格式"
        );
        let channels = signal.channels.count();
        ensure!(channels > 0 && signal.rate > 0, "无效的音轨采样格式");
        let frame_limit = (MAX_SECONDS * u64::from(signal.rate))
            .min((MAX_BYTES - MAX_WAV_HEADER_BYTES) / (2 * channels as u64));
        let limit = frame_limit as usize * channels;
        let mut buffer = SampleBuffer::<i16>::new(decoded.capacity() as u64, signal);
        buffer.copy_interleaved_ref(decoded);
        let mut samples = buffer.samples();
        while !samples.is_empty() {
            let take = samples.len().min(limit - pending.len());
            pending.extend_from_slice(&samples[..take]);
            samples = &samples[take..];
            if pending.len() == limit {
                emitted |= visit_wav(&pending, signal.rate, channels, &mut visit)?;
                pending.clear();
            }
        }
    }
    if !pending.is_empty() {
        let signal = spec.context("未找到音频采样")?;
        emitted |= visit_wav(&pending, signal.rate, signal.channels.count(), &mut visit)?;
    }
    ensure!(emitted, "录音近乎静音，已跳过转写: {}", path.display());
    Ok(())
}

fn visit_wav(
    samples: &[i16],
    rate: u32,
    channels: usize,
    visit: &mut impl FnMut(&str, &[u8]) -> Result<()>,
) -> Result<bool> {
    if !samples.iter().any(|s| s.unsigned_abs() > 32) {
        return Ok(false);
    }
    let spec = WavSpec {
        channels: channels as u16,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut bytes = Cursor::new(Vec::with_capacity(44 + samples.len() * 2));
    let mut writer = WavWriter::new(&mut bytes, spec)?;
    for &sample in samples {
        writer.write_sample(sample)?;
    }
    writer.finalize()?;
    visit("wav", bytes.get_ref())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_minute_boundary_preserves_every_frame_and_the_partial_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speech.wav");
        let spec = WavSpec {
            channels: 1,
            sample_rate: 100,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        for frames in [30_000usize, 30_001, 30_100, 60_000, 72_000] {
            let mut writer = WavWriter::create(&path, spec).unwrap();
            for i in 0..frames {
                writer.write_sample(1000 + (i % 8192) as i16).unwrap();
            }
            writer.finalize().unwrap();
            let mut lengths = Vec::new();
            let mut offset = 0;
            for_each_chunk(&path, |format, bytes| {
                assert_eq!(format, "wav");
                let mut reader = hound::WavReader::new(bytes)?;
                lengths.push(reader.duration() as usize);
                for sample in reader.samples::<i16>() {
                    assert_eq!(sample?, 1000 + (offset % 8192) as i16);
                    offset += 1;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(offset, frames);
            assert_eq!(
                lengths,
                (0..frames)
                    .step_by(30_000)
                    .map(|i| (frames - i).min(30_000))
                    .collect::<Vec<_>>()
            );
        }
    }
}
