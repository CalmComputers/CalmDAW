//! Writing sound to a WAV file: 32-bit floats, two channels. And reading one.

use std::io::{self, Seek, SeekFrom, Write};

use crate::audio::Sound;

/// The sound in a WAV file's bytes: whole numbers of 8, 16, 24 or 32 bits, or floats of 32 or
/// 64. One channel is heard on both sides; of more than two, the first two are kept.
pub fn read_wav(bytes: &[u8]) -> Result<Sound, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("it is not a WAV file".into());
    }
    let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let long = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    // The format, the channels, the rate, and the bits of a sample.
    let mut format: Option<(u16, usize, f64, usize)> = None;
    let mut data: Option<&[u8]> = None;
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let size = long(at + 4) as usize;
        let body = at + 8;
        // A file cut short, or one whose length was never filled in, has what is there.
        let end = body.saturating_add(size).min(bytes.len());
        match &bytes[at..at + 4] {
            b"fmt " if end - body >= 16 => {
                let mut tag = word(body);
                // The extensible form says what it really is further in.
                if tag == 0xFFFE && end - body >= 26 {
                    tag = word(body + 24);
                }
                format =
                    Some((tag, usize::from(word(body + 2)), f64::from(long(body + 4)), usize::from(word(body + 14))));
            }
            b"data" => data = Some(&bytes[body..end]),
            _ => {}
        }
        at = body.saturating_add(size).saturating_add(size & 1);
    }
    let (Some((tag, channels, rate, bits)), Some(data)) = (format, data) else {
        return Err("it has no sound in it".into());
    };
    let width = bits / 8;
    let known = matches!((tag, bits), (1, 8 | 16 | 24 | 32) | (3, 32 | 64));
    if !known || channels == 0 || rate < 1.0 {
        return Err(format!("its sound is of a kind not read yet, format {tag} at {bits} bits"));
    }
    let sample = |raw: &[u8]| -> f32 {
        match (tag, bits) {
            (1, 8) => (f32::from(raw[0]) - 128.0) / 128.0,
            (1, 16) => f32::from(i16::from_le_bytes([raw[0], raw[1]])) / 32_768.0,
            (1, 24) => (i32::from_le_bytes([0, raw[0], raw[1], raw[2]]) >> 8) as f32 / 8_388_608.0,
            (1, _) => i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f32 / 2_147_483_648.0,
            (_, 32) => f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            _ => f64::from_le_bytes([raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7]]) as f32,
        }
    };
    let frames = data.len() / (width * channels);
    let mut sound = Sound { rate, left: Vec::with_capacity(frames), right: Vec::with_capacity(frames) };
    for frame in data.chunks_exact(width * channels) {
        let left = sample(&frame[..width]);
        let right = if channels > 1 { sample(&frame[width..2 * width]) } else { left };
        sound.left.push(if left.is_finite() { left } else { 0.0 });
        sound.right.push(if right.is_finite() { right } else { 0.0 });
    }
    Ok(sound)
}

/// Writes a sound to a WAV file's bytes.
pub fn write_wav(sound: &Sound) -> io::Result<Vec<u8>> {
    let mut bytes = io::Cursor::new(Vec::new());
    let mut writer = WavWriter::new(&mut bytes, sound.rate.round() as u32)?;
    writer.write(&sound.left, &sound.right)?;
    writer.finish()?;
    Ok(bytes.into_inner())
}

pub struct WavWriter<W: Write + Seek> {
    to: W,
    frames: u64,
}

impl<W: Write + Seek> WavWriter<W> {
    pub fn new(mut to: W, sample_rate: u32) -> io::Result<Self> {
        to.write_all(b"RIFF\0\0\0\0WAVEfmt ")?;
        to.write_all(&16u32.to_le_bytes())?;
        to.write_all(&3u16.to_le_bytes())?; // IEEE float
        to.write_all(&2u16.to_le_bytes())?;
        to.write_all(&sample_rate.to_le_bytes())?;
        to.write_all(&(sample_rate * 8).to_le_bytes())?;
        to.write_all(&8u16.to_le_bytes())?;
        to.write_all(&32u16.to_le_bytes())?;
        to.write_all(b"data\0\0\0\0")?;
        Ok(Self { to, frames: 0 })
    }

    pub fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        for (l, r) in left.iter().zip(right) {
            self.to.write_all(&l.to_le_bytes())?;
            self.to.write_all(&r.to_le_bytes())?;
        }
        self.frames += left.len().min(right.len()) as u64;
        Ok(())
    }

    /// Fills in the lengths. A file past 4 GB keeps the most a WAV header can say.
    pub fn finish(mut self) -> io::Result<()> {
        let data = (self.frames * 8).min(u64::from(u32::MAX - 36)) as u32;
        self.to.seek(SeekFrom::Start(4))?;
        self.to.write_all(&(data + 36).to_le_bytes())?;
        self.to.seek(SeekFrom::Start(40))?;
        self.to.write_all(&data.to_le_bytes())?;
        self.to.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sound_written_reads_back_as_it_was() {
        let sound = Sound { rate: 44_100.0, left: vec![0.0, 0.5, -1.0], right: vec![0.25, -0.5, 1.0] };
        assert_eq!(read_wav(&write_wav(&sound).unwrap()).unwrap(), sound);
    }

    #[test]
    fn one_channel_of_sixteen_bits_is_heard_on_both_sides() {
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        bytes.extend(16u32.to_le_bytes());
        for field in [1u16, 1] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend(8000u32.to_le_bytes());
        bytes.extend(16_000u32.to_le_bytes());
        for field in [2u16, 16] {
            bytes.extend(field.to_le_bytes());
        }
        bytes.extend(b"data");
        bytes.extend(4u32.to_le_bytes());
        bytes.extend(16_384i16.to_le_bytes());
        bytes.extend((-32_768i16).to_le_bytes());
        let sound = read_wav(&bytes).unwrap();
        assert_eq!((sound.rate, sound.left.clone(), sound.right), (8000.0, vec![0.5, -1.0], sound.left));
    }

    #[test]
    fn what_is_no_wav_file_says_so() {
        assert!(read_wav(b"ID3 and so on").is_err());
    }
}
