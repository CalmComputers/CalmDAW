//! Writing sound to a WAV file: 32-bit floats, two channels.

use std::io::{self, Seek, SeekFrom, Write};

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
