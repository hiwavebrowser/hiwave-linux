//! What an H.264 stream leaves unsaid in its configuration, said for a decoder that would guess it otherwise.
//!
//! - **Colours.** Without a colour description Chrome 148 takes BT.709
//!   (`docs/diagnostics/2026-12-07/media_mse_cft148.json`), and GStreamer takes BT.601 for a small picture.
//! - **Reordering.** Without `max_num_reorder_frames` FFmpeg gives pictures out as if none were reordered, and drops each
//!   that then turns out to be from before the last one.
//!
//! Both are in the SPS's VUI (ITU-T H.264 7.3.2.1.1 and E.1.1), so the SPS is written again with them.

/// How far pictures may be out of order in a stream that does not say: enough for a pyramid of sixteen, and fewer than
/// [`crate::pictures`] waits for.
const REORDERED: u32 = 4;

/// Copies an SPS's bits from one place to the other.
struct Copier<'a> {
    from: &'a [u8],
    at: usize,
    to: Vec<u8>,
    length: usize,
}

impl Copier<'_> {
    fn read(&mut self, bits: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..bits {
            let byte = self.from.get(self.at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }

    fn write(&mut self, value: u32, bits: u32) {
        for bit in (0..bits).rev() {
            if self.length % 8 == 0 {
                self.to.push(0);
            }
            if let Some(last) = self.to.last_mut() {
                *last |= ((value >> bit & 1) as u8) << (7 - self.length % 8);
            }
            self.length += 1;
        }
    }

    /// An Exp-Golomb number, read only.
    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.read(zeros)?)
    }

    fn write_ue(&mut self, value: u32) {
        let value = value.saturating_add(1);
        let bits = 32 - value.leading_zeros();
        self.write(0, bits - 1);
        self.write(value, bits);
    }

    fn u(&mut self, bits: u32) -> Option<u32> {
        let value = self.read(bits)?;
        self.write(value, bits);
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        self.u(1).map(|bit| bit == 1)
    }

    /// An Exp-Golomb number. (A signed one has the same bits.)
    fn ue(&mut self) -> Option<u32> {
        let value = self.read_ue()?;
        self.write_ue(value);
        Some(value)
    }

    /// The signed number `ue` stands for.
    fn se(&mut self) -> Option<i64> {
        let code = i64::from(self.ue()?);
        Some(if code % 2 == 1 { (code + 1) / 2 } else { -(code / 2) })
    }

    fn scaling_list(&mut self, size: usize) -> Option<()> {
        let (mut last, mut next) = (8i64, 8i64);
        for _ in 0..size {
            if next != 0 {
                next = (last + self.se()? + 256).rem_euclid(256);
            }
            last = if next == 0 { last } else { next };
        }
        Some(())
    }

    fn hrd(&mut self) -> Option<()> {
        let count = self.ue()?;
        self.u(8)?;
        for _ in 0..=count.min(31) {
            self.ue()?;
            self.ue()?;
            self.flag()?;
        }
        self.u(20).map(|_| ())
    }

    /// The colour description, which says BT.709 where the stream says nothing.
    fn colours(&mut self, said: bool) -> Option<()> {
        let described = said && self.read(1)? == 1;
        let told = if described { Some((self.read(8)?, self.read(8)?, self.read(8)?)) } else { None };
        // 2: unspecified.
        let (primaries, transfer, matrix) = told.filter(|told| told.2 != 2).unwrap_or((1, 1, 1));
        self.write(1, 1);
        for value in [primaries, transfer, matrix] {
            self.write(value, 8);
        }
        Some(())
    }

    fn sps(&mut self) -> Option<()> {
        // The NAL unit's header, then the profile, its constraints and the level.
        self.u(8)?;
        let profile = self.u(8)?;
        self.u(16)?;
        self.ue()?;
        if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
            let chroma = self.ue()?;
            if chroma == 3 {
                self.flag()?;
            }
            self.ue()?;
            self.ue()?;
            self.flag()?;
            if self.flag()? {
                for list in 0..if chroma == 3 { 12 } else { 8 } {
                    if self.flag()? {
                        self.scaling_list(if list < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        self.ue()?;
        let order = self.ue()?;
        match order {
            0 => {
                self.ue()?;
            }
            1 => {
                self.flag()?;
                self.ue()?;
                self.ue()?;
                for _ in 0..self.ue()?.min(255) {
                    self.ue()?;
                }
            }
            _ => {}
        }
        let references = self.ue()?;
        self.flag()?;
        self.ue()?;
        self.ue()?;
        if !self.flag()? {
            self.flag()?;
        }
        self.flag()?;
        if self.flag()? {
            for _ in 0..4 {
                self.ue()?;
            }
        }
        // The VUI, there from now on.
        let vui = self.read(1)? == 1;
        self.write(1, 1);
        if vui && self.flag()? {
            if self.u(8)? == 255 {
                self.u(32)?;
            }
        } else if !vui {
            self.write(0, 1);
        }
        if vui && self.flag()? {
            self.flag()?;
        } else if !vui {
            self.write(0, 1);
        }
        let signal = vui && self.read(1)? == 1;
        self.write(1, 1);
        if signal {
            self.u(4)?;
        } else {
            // No format said, and not the full range.
            self.write(5 << 1, 4);
        }
        self.colours(signal)?;
        if !vui {
            // No chroma location, timing, NAL or VCL buffering, nor picture structure.
            self.write(0, 5);
        } else {
            if self.flag()? {
                self.ue()?;
                self.ue()?;
            }
            if self.flag()? {
                self.u(32)?;
                self.u(32)?;
                self.flag()?;
            }
            let nal = self.flag()?;
            if nal {
                self.hrd()?;
            }
            let vcl = self.flag()?;
            if vcl {
                self.hrd()?;
            }
            if nal || vcl {
                self.flag()?;
            }
            self.flag()?;
        }
        if vui && self.read(1)? == 1 {
            self.write(1, 1);
            self.flag()?;
            for _ in 0..6 {
                self.ue()?;
            }
        } else {
            // In the baseline profile, and with this picture order, nothing is reordered.
            let reordered = if profile == 66 || order == 2 { 0 } else { REORDERED };
            self.write(0b11, 2);
            for value in [0, 0, 16, 16, reordered, references.max(reordered)] {
                self.write_ue(value);
            }
        }
        // The end.
        self.write(1, 1);
        while self.length % 8 != 0 {
            self.write(0, 1);
        }
        Some(())
    }
}

/// `sps` (a NAL unit) with what it leaves unsaid. `None`: it is not understood.
fn whole_sps(sps: &[u8]) -> Option<Vec<u8>> {
    // Without the bytes that keep a start code out of it, and with them again.
    let mut plain = Vec::with_capacity(sps.len());
    let mut zeros = 0;
    for byte in sps {
        if zeros >= 2 && *byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        plain.push(*byte);
    }
    let mut copier = Copier { from: &plain, at: 0, to: Vec::new(), length: 0 };
    copier.sps()?;
    let mut out = Vec::with_capacity(copier.to.len() + 4);
    let mut zeros = 0;
    for byte in copier.to {
        if zeros == 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    Some(out)
}

/// The `avcC` record `avcc` with what its stream leaves unsaid, or as it is where it is not understood.
pub(crate) fn whole(avcc: &[u8]) -> Vec<u8> {
    let rewritten = || {
        let count = avcc.get(5)? & 0x1f;
        let mut out = avcc.get(..6)?.to_vec();
        let mut at = 6;
        for _ in 0..count {
            let length = usize::from(u16::from_be_bytes([*avcc.get(at)?, *avcc.get(at + 1)?]));
            let sps = whole_sps(avcc.get(at + 2..at + 2 + length)?)?;
            out.extend(u16::try_from(sps.len()).ok()?.to_be_bytes());
            out.extend(sps);
            at += 2 + length;
        }
        out.extend(avcc.get(at..)?);
        Some(out)
    };
    rewritten().unwrap_or_else(|| avcc.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Baseline, 64x48, no VUI.
    const PLAIN: [u8; 9] = [0x67, 0x42, 0x00, 0x1e, 0xf4, 0x10, 0x66, 0x40, 0x00];

    #[test]
    fn what_is_said_stays_and_the_rest_is_added_once() {
        for sps in [&PLAIN[..8], &[0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x96, 0x58]] {
            let Some(once) = whole_sps(sps) else { continue };
            assert_eq!(once[..4], sps[..4], "the profile and the level");
            assert!(!once.windows(3).any(|w| w == [0, 0, 1] || w == [0, 0, 0]), "a start code in it");
            assert_eq!(whole_sps(&once), Some(once.clone()), "nothing is left to add");
        }
    }

    #[test]
    fn a_stream_of_the_fixtures_is_understood() {
        for dir in ["b1080", "m128"] {
            let path = format!("{}/../../fixtures/media/mse/{dir}/init.mp4", env!("CARGO_MANIFEST_DIR"));
            let init = std::fs::read(path).expect("fixture");
            let at = init.windows(4).position(|w| w == b"avcC").expect("avcC") + 4;
            let size = u32::from_be_bytes(init[at - 8..at - 4].try_into().unwrap()) as usize - 8;
            let avcc = &init[at..at + size];
            let length = usize::from(u16::from_be_bytes([avcc[6], avcc[7]]));
            let sps = whole_sps(&avcc[8..8 + length]).expect("understood");
            assert_eq!(whole_sps(&sps).as_deref(), Some(&sps[..]), "{dir}");
            let whole = whole(avcc);
            assert_eq!(whole.len() - avcc.len(), sps.len() - length);
            assert_eq!(whole[whole.len() - (avcc.len() - 8 - length)..], avcc[8 + length..], "the rest is as it was");
        }
    }

    #[test]
    fn what_is_not_understood_is_left_as_it_is() {
        for avcc in [&[][..], &[1, 2, 3], &[1, 0x64, 0, 10, 0xff, 0xe1, 0, 2, 0x67, 0x64, 1, 0]] {
            assert_eq!(whole(avcc), avcc);
        }
    }
}
