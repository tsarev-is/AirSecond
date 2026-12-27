//! Turns encoder output into what the receiver's decoder expects: a
//! description of the codec, then pictures as length-prefixed units.

use super::info::Size;
use anyhow::{Context, Result, bail};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        })
    }
}

pub struct Description {
    pub data: Vec<u8>,
    pub size: Size,
}

#[derive(Default)]
pub struct Picture {
    pub payload: Vec<u8>,
    pub key: bool,
    pub complete: bool,
}

/// Splits an Annex B byte stream at its start codes.
fn units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 3 <= stream.len() {
        if stream[at + 2] > 1 {
            at += 3;
        } else if stream[at..at + 3] == [0, 0, 1] {
            starts.push(at);
            at += 3;
        } else {
            at += 1;
        }
    }
    let ends = starts.iter().skip(1).copied().chain([stream.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(start, end)| {
            let mut unit = &stream[start + 3..end];
            // Zeros before the next start code belong to that start code.
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
            unit
        })
        .filter(|unit| unit.len() > 1)
        .collect()
}

/// Removes the bytes that keep start codes out of a unit's payload.
fn unescape(unit: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(unit.len());
    let mut zeros = 0;
    for &byte in unit {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32> {
        let byte = self.data.get(self.at / 8).context("the encoder's parameters are cut short")?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Ok(bit.into())
    }

    fn bits(&mut self, count: u32) -> Result<u32> {
        (0..count).try_fold(0, |value, _| Ok(value << 1 | self.bit()?))
    }

    /// Unsigned Exp-Golomb.
    fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                bail!("the encoder's parameters are damaged");
            }
        }
        Ok((1u64 << zeros) as u32 - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Result<i32> {
        let value = self.ue()? as i32;
        Ok(if value % 2 == 0 { -(value / 2) } else { value / 2 + 1 })
    }
}

fn cropped(size: u32, unit: u32, crops: u32) -> Result<u32> {
    size.checked_sub(unit * crops).filter(|n| *n > 0).context("the encoder's crop is larger than the picture")
}

fn h264_size(sps: &[u8]) -> Result<Size> {
    let data = unescape(sps);
    let mut r = Bits { data: &data, at: 8 };
    let profile = r.bits(8)?;
    r.bits(16)?;
    r.ue()?;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let (mut last, mut next) = (8, 8);
                    for _ in 0..if list < 6 { 16 } else { 64 } {
                        if next != 0 {
                            next = (last + r.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?;
    r.bit()?;
    let width = (r.ue()? + 1) * 16;
    let map_units = r.ue()? + 1;
    let fields = 2 - r.bit()?;
    if fields == 2 {
        r.bit()?;
    }
    r.bit()?;
    let height = map_units * 16 * fields;
    if r.bit()? == 0 {
        return Ok(Size::new(width, height));
    }
    let (left, right, top, bottom) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
    Ok(Size::new(cropped(width, 2, left + right)?, cropped(height, 2 * fields, top + bottom)?))
}

struct HevcParameters {
    size: Size,
    /// Profile, compatibility, constraints and level, as in the stream.
    profile: [u8; 12],
    layers: u8,
    nested: u8,
    chroma: u8,
    luma_depth: u8,
    chroma_depth: u8,
}

fn hevc_parameters(sps: &[u8]) -> Result<HevcParameters> {
    let data = unescape(&sps[2..]);
    let mut r = Bits { data: &data, at: 4 };
    let extra_layers = r.bits(3)?;
    let nested = r.bit()? as u8;
    let profile = data.get(1..13).context("the encoder's parameters are cut short")?.try_into()?;
    r.at += 96;
    let mut present = Vec::new();
    for _ in 0..extra_layers {
        present.push((r.bit()?, r.bit()?));
    }
    if extra_layers > 0 {
        r.at += 2 * (8 - extra_layers as usize);
    }
    for (profile, level) in present {
        r.at += (profile * 88 + level * 8) as usize;
    }
    r.ue()?;
    let chroma = r.ue()?;
    if chroma == 3 {
        r.bit()?;
    }
    let (mut width, mut height) = (r.ue()?, r.ue()?);
    if r.bit()? == 1 {
        let (left, right, top, bottom) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        width = cropped(width, if matches!(chroma, 1 | 2) { 2 } else { 1 }, left + right)?;
        height = cropped(height, if chroma == 1 { 2 } else { 1 }, top + bottom)?;
    }
    let (luma, colour) = (r.ue()?, r.ue()?);
    if chroma > 3 || luma > 7 || colour > 7 {
        bail!("the encoder's parameters are damaged");
    }
    Ok(HevcParameters {
        size: Size::new(width, height),
        profile,
        layers: extra_layers as u8 + 1,
        nested,
        chroma: chroma as u8,
        luma_depth: luma as u8,
        chroma_depth: colour as u8,
    })
}

fn push_sized(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    out.extend(u16::try_from(data.len()).context("the encoder's parameters are too long")?.to_be_bytes());
    out.extend(data);
    Ok(())
}

/// An `avcC` record with the trailer AirPlay adds.
fn h264_description(sps: &[u8], pps: &[u8]) -> Result<Description> {
    let size = h264_size(sps)?;
    let mut data = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    push_sized(&mut data, sps)?;
    data.push(1);
    push_sized(&mut data, pps)?;
    data.extend([2, 0, 0, 0]);
    Ok(Description { data, size })
}

/// An `hvc1` sample entry that contains an `hvcC` record.
fn hevc_description(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Description> {
    let p = hevc_parameters(sps)?;
    let mut record = vec![1];
    record.extend(p.profile);
    record.extend([0xf0, 0, 0xfc, 0xfc | p.chroma, 0xf8 | p.luma_depth, 0xf8 | p.chroma_depth, 0, 0]);
    record.extend([p.layers << 3 | p.nested << 2 | 3, 3]);
    for (kind, unit) in [(32, vps), (33, sps), (34, pps)] {
        record.extend([0x80 | kind, 0, 1]);
        push_sized(&mut record, unit)?;
    }

    let mut entry = [0u8; 86];
    entry[..4].copy_from_slice(&(86 + 8 + record.len() as u32).to_be_bytes());
    entry[4..8].copy_from_slice(b"hvc1");
    entry[15] = 1;
    entry[32..34].copy_from_slice(&(p.size.width as u16).to_be_bytes());
    entry[34..36].copy_from_slice(&(p.size.height as u16).to_be_bytes());
    entry[37] = 0x48;
    entry[41] = 0x48;
    entry[49] = 1;
    entry[83] = 0x18;
    entry[84..].fill(0xff);
    let mut data = entry.to_vec();
    data.extend((8 + record.len() as u32).to_be_bytes());
    data.extend(b"hvcC");
    data.extend(record);
    Ok(Description { data, size: p.size })
}

/// Follows one stream's parameter sets and repackages its pictures.
pub struct Packager {
    codec: Codec,
    /// VPS (HEVC only), SPS and PPS.
    current: [Vec<u8>; 3],
    described: [Vec<u8>; 3],
}

impl Packager {
    pub fn new(codec: Codec) -> Self {
        Self { codec, current: Default::default(), described: Default::default() }
    }

    pub fn picture(&mut self, stream: &[u8]) -> Picture {
        let mut picture = Picture { payload: Vec::with_capacity(stream.len() + 16), ..Default::default() };
        for unit in units(stream) {
            let parameter = match self.codec {
                Codec::Hevc => {
                    let kind = unit[0] >> 1 & 0x3f;
                    picture.complete |= kind < 32;
                    picture.key |= (16..=21).contains(&kind);
                    match kind {
                        32..=34 => Some(kind as usize - 32),
                        35 => continue,
                        _ => None,
                    }
                }
                Codec::H264 => {
                    let kind = unit[0] & 0x1f;
                    picture.complete |= (1..=5).contains(&kind);
                    picture.key |= kind == 5;
                    match kind {
                        7 | 8 => Some(kind as usize - 6),
                        9 => continue,
                        _ => None,
                    }
                }
            };
            if let Some(index) = parameter {
                self.current[index] = unit.to_vec();
                continue;
            }
            picture.payload.extend((unit.len() as u32).to_be_bytes());
            picture.payload.extend(unit);
        }
        picture
    }

    /// The codec description, when the receiver does not have it yet.
    pub fn description(&mut self) -> Result<Option<Description>> {
        if self.current == self.described {
            return Ok(None);
        }
        let [vps, sps, pps] = &self.current;
        if sps.len() < 4 || pps.is_empty() || self.codec == Codec::Hevc && vps.is_empty() {
            bail!("the encoder sent a picture without its parameters");
        }
        let description = match self.codec {
            Codec::H264 => h264_description(sps, pps)?,
            Codec::Hevc => hevc_description(vps, sps, pps)?,
        };
        self.described = self.current.clone();
        Ok(Some(description))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_both_start_code_lengths() {
        let stream = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3, 4];
        assert_eq!(units(&stream), [&[0x67, 1][..], &[0x68, 2], &[0x65, 3, 4]]);
        assert!(units(&[0, 0]).is_empty());
    }

    #[test]
    fn pictures_are_length_prefixed_and_parameters_kept_apart() {
        let mut packager = Packager::new(Codec::H264);
        let picture = packager.picture(&[0, 0, 1, 9, 0x10, 0, 0, 1, 0x67, 7, 0, 0, 1, 0x65, 8, 9]);
        assert!(picture.key && picture.complete);
        assert_eq!(picture.payload, [0, 0, 0, 3, 0x65, 8, 9]);
        assert_eq!(packager.current[1], [0x67, 7]);
    }

    #[test]
    fn damaged_parameters_are_an_error() {
        assert!(h264_size(&[0x67, 0x42, 0, 30]).is_err());
        assert!(hevc_parameters(&[0x42, 1, 1]).is_err());
    }
}
