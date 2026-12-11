//! Pure-Rust multi-codec audio decode, stream enumeration, subtitle selection,
//! audio-only seeking, and audio-disable tests for `nova-media`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use nova_media::{
    extract_subtitle_track, extract_text_subtitles, AudioCodec, AudioDecoder, MediaError,
    MediaFile, MediaOutput, TrackKind,
};
use symphonia::core::codecs::audio::{well_known as audio_ids, AudioCodecParameters};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_file(ext: &str, bytes: &[u8]) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "nova-media-multicodec-{}-{seq}.{ext}",
        std::process::id()
    ));
    std::fs::write(&path, bytes).expect("write temp fixture");
    path
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// Build a standard RIFF WAVE file carrying signed 16-bit PCM sine audio.
fn build_wav_s16le(sample_rate: u32, channels: u16, frames: usize, freq_hz: f64) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = (frames * usize::from(block_align)) as u32;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..frames {
        let t = i as f64 / f64::from(sample_rate);
        let sample = ((t * freq_hz * std::f64::consts::TAU).sin() * 0.5 * 32767.0).round() as i16;
        for ch in 0..channels {
            let v = if ch == 0 { sample } else { -sample };
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

/// Build a standard RIFF WAVE file carrying 32-bit IEEE float PCM.
fn build_wav_f32le(sample_rate: u32, channels: u16, samples: &[f32]) -> Vec<u8> {
    let bits_per_sample: u16 = 32;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = (samples.len() * 4) as u32;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Build a RIFF WAVE file carrying 24-bit signed little-endian PCM.
fn build_wav_s24le(sample_rate: u32, channels: u16, frames: usize) -> Vec<u8> {
    let bits_per_sample: u16 = 24;
    let block_align = channels * 3;
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = (frames * usize::from(block_align)) as u32;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let t = i as f64 / f64::from(sample_rate);
        let val = ((t * 330.0 * std::f64::consts::TAU).sin() * 0.5 * 8_388_607.0).round() as i32;
        let bytes = val.to_le_bytes();
        for _ in 0..channels {
            out.extend_from_slice(&bytes[0..3]);
        }
    }
    out
}

/// CRC-8 (polynomial 0x07) used by FLAC frame headers.
fn flac_crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if (crc & 0x80) != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-16 (polynomial 0x8005) used by FLAC frame footers.
fn flac_crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if (crc & 0x8000) != 0 {
                (crc << 1) ^ 0x8005
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Build a valid native FLAC file (44.1 kHz, mono, 16-bit, fixed 1152-sample
/// verbatim blocks) in pure Rust with valid CRC-8 and CRC-16 checksums.
fn build_flac_mono_16bit(blocks: usize, freq_hz: f64) -> (Vec<u8>, Vec<i16>) {
    const SAMPLE_RATE: u32 = 44_100;
    const BLOCK_SIZE: usize = 1152;
    let total_samples = (blocks * BLOCK_SIZE) as u64;
    let mut pcm = Vec::with_capacity(blocks * BLOCK_SIZE);

    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");

    // STREAMINFO metadata block: last-metadata-block flag (0x80) | type 0, length 34.
    out.push(0x80);
    out.extend_from_slice(&[0x00, 0x00, 34]);
    let mut si = [0u8; 34];
    // min/max block size = 1152
    si[0..2].copy_from_slice(&(BLOCK_SIZE as u16).to_be_bytes());
    si[2..4].copy_from_slice(&(BLOCK_SIZE as u16).to_be_bytes());
    // min/max frame size = 0 (unknown)
    // sample_rate (20 bits) | (channels-1 = 0) (3 bits) | (bps-1 = 15) (5 bits) | total_samples (36 bits)
    let packed: u64 =
        (u64::from(SAMPLE_RATE) << 44) | (15u64 << 36) | (total_samples & 0x0F_FFFF_FFFF);
    si[10..18].copy_from_slice(&packed.to_be_bytes());
    // MD5 left as 0 (allowed by FLAC spec as "unset").
    out.extend_from_slice(&si);

    for block_idx in 0..blocks {
        let frame_start = out.len();
        // Sync code (14 bits: 0x3FFE), reserved (0), blocking strategy (0 = fixed)
        out.push(0xFF);
        out.push(0xF8);
        // Block size code 0x03 = 1152 samples; sample rate code 0x09 = 44.1 kHz
        out.push(0x39);
        // Channel assignment 0x0 = 1ch mono; sample size 0x4 = 16-bit; reserved 0
        out.push(0x08);
        // Frame number (UTF-8 coded; fits in 1 byte for blocks < 128)
        assert!(block_idx < 128);
        out.push(block_idx as u8);
        let crc8 = flac_crc8(&out[frame_start..]);
        out.push(crc8);

        // Subframe header: 0 (pad) | 000001 (VERBATIM) | 0 (no wasted bits) = 0x02
        out.push(0x02);
        for i in 0..BLOCK_SIZE {
            let sample_idx = block_idx * BLOCK_SIZE + i;
            let t = sample_idx as f64 / f64::from(SAMPLE_RATE);
            let s = ((t * freq_hz * std::f64::consts::TAU).sin() * 0.4 * 32767.0).round() as i16;
            pcm.push(s);
            out.extend_from_slice(&s.to_be_bytes());
        }
        let crc16 = flac_crc16(&out[frame_start..]);
        out.extend_from_slice(&crc16.to_be_bytes());
    }
    (out, pcm)
}

#[test]
fn audio_decoder_dispatcher_selects_rusty_aac_and_symphonia_codecs() {
    // AAC uses rusty_aac as primary decoder.
    let mut aac_params = AudioCodecParameters::new();
    aac_params
        .for_codec(audio_ids::CODEC_ID_AAC)
        .with_extra_data(vec![0x11, 0x90].into_boxed_slice());
    let aac_dec = AudioDecoder::from_codec_params(&aac_params).expect("aac decoder");
    assert_eq!(aac_dec.codec(), AudioCodec::Aac);
    assert_eq!(aac_dec.backend_name(), "rusty_aac");

    // Verify all Symphonia pure-Rust codecs registered in symphonia 0.6.1 `all`.
    for (codec_id, expected) in [
        (audio_ids::CODEC_ID_FLAC, AudioCodec::Flac),
        (audio_ids::CODEC_ID_MP1, AudioCodec::Mp1),
        (audio_ids::CODEC_ID_MP2, AudioCodec::Mp2),
        (audio_ids::CODEC_ID_MP3, AudioCodec::Mp3),
        (audio_ids::CODEC_ID_VORBIS, AudioCodec::Vorbis),
        (audio_ids::CODEC_ID_ALAC, AudioCodec::Alac),
        (audio_ids::CODEC_ID_PCM_S16LE, AudioCodec::Pcm),
        (audio_ids::CODEC_ID_PCM_F32LE, AudioCodec::Pcm),
        (audio_ids::CODEC_ID_ADPCM_MS, AudioCodec::Adpcm),
        (audio_ids::CODEC_ID_ADPCM_IMA_WAV, AudioCodec::Adpcm),
    ] {
        let mut params = AudioCodecParameters::new();
        params.for_codec(codec_id);
        assert!(
            AudioDecoder::supports_codec_params(&params),
            "expected pure-Rust decoder support for {codec_id}"
        );
        assert_eq!(AudioCodec::from_codec_id(codec_id), expected);
    }

    // Unsupported codecs (e.g. AC-3) return MediaError::Unsupported cleanly.
    let mut ac3 = AudioCodecParameters::new();
    ac3.for_codec(audio_ids::CODEC_ID_AC3);
    assert!(!AudioDecoder::supports_codec_params(&ac3));
    assert!(matches!(
        AudioDecoder::from_codec_params(&ac3),
        Err(MediaError::Unsupported(_))
    ));
}

#[test]
fn wav_pcm_s16le_f32le_and_s24le_decode_and_seek_accurately() {
    // 1. S16LE stereo 44.1 kHz
    let wav_s16 = build_wav_s16le(44_100, 2, 44_100, 440.0);
    let path_s16 = temp_file("wav", &wav_s16);
    let mut media = MediaFile::open(path_s16.to_str().unwrap()).expect("open s16 wav");
    assert!(media.is_audio_only());
    assert!(!media.is_video_only());
    assert!(media.has_audio());
    assert!(!media.has_video());
    assert_eq!(media.audio_tracks().len(), 1);
    assert_eq!(media.decodable_audio_tracks().len(), 1);
    let track = &media.audio_tracks()[0];
    assert_eq!(track.codec, "pcm_s16le");
    assert_eq!(track.channels, Some(2));
    assert_eq!(track.sample_rate, Some(44_100));
    assert_eq!(track.bits_per_sample, Some(16));

    let mut total_frames = 0usize;
    let mut peak = 0.0f32;
    while let Some(output) = media.next_output().unwrap() {
        let MediaOutput::Audio(block) = output else {
            panic!("unexpected video frame in WAV");
        };
        assert_eq!(block.channels, 2);
        assert_eq!(block.sample_rate, 44_100);
        assert_eq!(block.samples.len(), block.frames * 2);
        // Right channel is inverted relative to left channel in our fixture.
        for pair in block.samples.as_chunks::<2>().0 {
            assert!((pair[0] + pair[1]).abs() < 1e-4);
            peak = peak.max(pair[0].abs());
        }
        total_frames += block.frames;
    }
    assert_eq!(total_frames, 44_100);
    assert!(
        (peak - 0.5).abs() < 0.02,
        "unexpected normalized peak {peak}"
    );

    // Audio-only seek to 0.5s.
    let seek = media.seek(0.5).expect("seek wav");
    assert!((seek.actual_seconds - 0.5).abs() < 0.05);
    assert!(seek.first_audio_pts.is_some());
    assert!(seek.first_video_pts.is_none());
    let mut after_seek_frames = 0usize;
    while let Some(MediaOutput::Audio(block)) = media.next_output().unwrap() {
        after_seek_frames += block.frames;
    }
    assert!(
        (after_seek_frames as isize - 22_050).abs() < 2048,
        "expected ~22050 frames after 0.5s seek, got {after_seek_frames}"
    );
    let _ = std::fs::remove_file(&path_s16);

    // 2. F32LE mono 48 kHz
    let expected = [0.0f32, 0.25, -0.5, 0.75, -0.125, 0.5, -0.25, 0.125];
    let wav_f32 = build_wav_f32le(48_000, 1, &expected);
    let path_f32 = temp_file("wav", &wav_f32);
    let mut media_f32 = MediaFile::open(path_f32.to_str().unwrap()).expect("open f32 wav");
    assert_eq!(media_f32.audio_tracks()[0].codec, "pcm_f32le");
    let mut decoded_f32 = Vec::new();
    while let Some(MediaOutput::Audio(block)) = media_f32.next_output().unwrap() {
        assert_eq!(block.channels, 1);
        assert_eq!(block.sample_rate, 48_000);
        decoded_f32.extend_from_slice(&block.samples);
    }
    assert_eq!(decoded_f32, expected);
    let _ = std::fs::remove_file(&path_f32);

    // 3. S24LE stereo 48 kHz
    let wav_s24 = build_wav_s24le(48_000, 2, 4800);
    let path_s24 = temp_file("wav", &wav_s24);
    let mut media_s24 = MediaFile::open(path_s24.to_str().unwrap()).expect("open s24 wav");
    assert_eq!(media_s24.audio_tracks()[0].codec, "pcm_s24le");
    let mut frames_s24 = 0usize;
    while let Some(MediaOutput::Audio(block)) = media_s24.next_output().unwrap() {
        assert_eq!(block.channels, 2);
        assert_eq!(block.sample_rate, 48_000);
        assert!(block
            .samples
            .iter()
            .all(|s| s.is_finite() && s.abs() <= 1.0));
        frames_s24 += block.frames;
    }
    assert_eq!(frames_s24, 4800);
    let _ = std::fs::remove_file(&path_s24);
}

#[test]
fn flac_stream_decodes_losslessly_and_seeks() {
    let (flac_bytes, expected_pcm) = build_flac_mono_16bit(40, 440.0);
    let path = temp_file("flac", &flac_bytes);
    let mut media = MediaFile::open(path.to_str().unwrap()).expect("open flac");
    assert!(media.is_audio_only());
    assert_eq!(media.audio_tracks().len(), 1);
    let track = &media.audio_tracks()[0];
    assert_eq!(track.codec, "flac");
    assert_eq!(track.sample_rate, Some(44_100));
    assert_eq!(track.channels, Some(1));
    assert_eq!(track.bits_per_sample, Some(16));

    let mut decoded = Vec::new();
    while let Some(output) = media.next_output().unwrap() {
        let MediaOutput::Audio(block) = output else {
            panic!("unexpected video frame in FLAC");
        };
        assert_eq!(block.channels, 1);
        assert_eq!(block.sample_rate, 44_100);
        decoded.extend_from_slice(&block.samples);
    }
    assert_eq!(decoded.len(), expected_pcm.len());
    for (idx, (&got, &want)) in decoded.iter().zip(expected_pcm.iter()).enumerate() {
        let want_f32 = f32::from(want) / 32768.0;
        assert!(
            (got - want_f32).abs() < 1e-4,
            "FLAC sample mismatch at {idx}: got={got} want={want_f32}"
        );
    }

    // Seek to 0.5s inside the 1.04s FLAC stream.
    let seek = media.seek(0.5).expect("seek flac");
    assert!((seek.actual_seconds - 0.5).abs() < 0.05);
    assert!(seek.first_audio_pts.is_some());
    let mut remaining = 0usize;
    while let Some(MediaOutput::Audio(block)) = media.next_output().unwrap() {
        remaining += block.frames;
    }
    assert!(remaining > 15_000 && remaining < 30_000);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn rich_stream_enumeration_and_subtitle_selection_work_across_containers() {
    let mp4_path = fixture("multi_audio_720p.mp4");
    let mut mp4 = MediaFile::open(mp4_path.to_str().unwrap()).unwrap();
    assert!(mp4.has_video());
    assert!(mp4.has_audio());
    assert!(!mp4.is_video_only());
    assert!(!mp4.is_audio_only());
    assert_eq!(mp4.video_tracks().len(), 1);
    assert_eq!(mp4.video_tracks()[0].codec, "h264");
    assert_eq!(mp4.audio_tracks().len(), 2);
    assert_eq!(mp4.decodable_audio_tracks().len(), 2);
    assert_eq!(mp4.subtitle_tracks().len(), 2);

    // Subtitle selection & single-track extraction.
    let sub_ids: Vec<u32> = mp4.subtitle_tracks().iter().map(|t| t.id).collect();
    mp4.select_subtitle_track(Some(sub_ids[1])).unwrap();
    assert_eq!(mp4.selected_subtitle_track(), Some(sub_ids[1]));
    let extracted = mp4.extract_subtitle_track(sub_ids[1]).unwrap();
    assert_eq!(extracted.id, sub_ids[1]);
    assert_eq!(extracted.cues[0].text, "Primer subtítulo");

    mp4.select_subtitle_track(None).unwrap();
    assert_eq!(mp4.selected_subtitle_track(), None);
    assert!(mp4.select_subtitle_track(Some(9999)).is_err());

    let text_subs = extract_text_subtitles(mp4_path.to_str().unwrap()).unwrap();
    assert_eq!(text_subs.len(), 2);
    let single = extract_subtitle_track(mp4_path.to_str().unwrap(), sub_ids[0]).unwrap();
    assert_eq!(single.cues[0].text, "First English cue");

    // Video-only container check.
    let video_only_path = fixture("small_b.mp4");
    let video_only = MediaFile::open(video_only_path.to_str().unwrap()).unwrap();
    assert!(video_only.is_video_only());
    assert!(!video_only.is_audio_only());
    assert!(video_only.has_video());
    assert!(!video_only.has_audio());
    assert_eq!(video_only.tracks()[0].kind, TrackKind::Video);
}

#[test]
fn disabling_audio_stops_audio_decode_and_survives_seek() {
    let path = fixture("multi_audio_720p.mp4");
    let mut media = MediaFile::open(path.to_str().unwrap()).unwrap();
    assert!(media.selected_audio_track().is_some());
    assert!(!media.is_audio_disabled());

    media.disable_audio();
    assert!(media.is_audio_disabled());
    assert_eq!(media.selected_audio_track(), None);

    let mut video_count = 0usize;
    for _ in 0..32 {
        match media.next_output().unwrap() {
            Some(MediaOutput::Video(_)) => video_count += 1,
            Some(MediaOutput::Audio(_)) => panic!("audio emitted while disabled"),
            None => break,
        }
    }
    assert!(video_count > 0);

    // Seeking must keep audio disabled after internal reopen.
    let outcome = media.seek(0.5).unwrap();
    assert!(media.is_audio_disabled());
    assert_eq!(media.selected_audio_track(), None);
    assert!(outcome.first_audio_pts.is_none());
    assert!(outcome.first_video_pts.is_some());

    for _ in 0..16 {
        if let Some(output) = media.next_output().unwrap() {
            assert!(
                matches!(output, MediaOutput::Video(_)),
                "audio re-enabled unexpectedly after seek"
            );
        }
    }
}
