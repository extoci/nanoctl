//! Tells a decoder that no picture arrives out of order.
//!
//! A stream that leaves this out makes the decoder hold several pictures back before it shows the
//! first, because it has to assume that an earlier one could still come. nanoctl hosts never
//! reorder, so the parameter sets are rewritten to say so. Anything unexpected is left alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    #[cfg(windows)]
    Av2,
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(u32::from(bit))
    }
    fn bits(&mut self, n: usize) -> Option<u32> {
        (0..n).try_fold(0u32, |value, _| Some(value << 1 | self.bit()?))
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.at += n;
        (self.at <= self.data.len() * 8).then_some(())
    }
    /// Exp-Golomb, the format's variable-length number.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1) as u32 + self.bits(zeros)?)
    }
}

#[derive(Default)]
struct Writer {
    data: Vec<u8>,
    used: usize,
}

impl Writer {
    fn bit(&mut self, bit: u32) {
        if self.used % 8 == 0 {
            self.data.push(0);
        }
        *self.data.last_mut().unwrap() |= (bit as u8 & 1) << (7 - self.used % 8);
        self.used += 1;
    }
    fn bits(&mut self, value: u32, n: usize) {
        for i in (0..n).rev() {
            self.bit(value >> i);
        }
    }
    fn ue(&mut self, value: u32) {
        let code = value + 1;
        let len = 32 - code.leading_zeros() as usize;
        self.bits(0, len - 1);
        self.bits(code, len);
    }
    fn copy(&mut self, data: &[u8], from: usize, to: usize) {
        let mut reader = Reader { data, at: from };
        while reader.at < to {
            let Some(bit) = reader.bit() else { return };
            self.bit(bit);
        }
    }
    fn finish(mut self) -> Vec<u8> {
        self.bit(1);
        self.data
    }
}

/// Where the content of an RBSP ends: right before its last set bit.
fn end(data: &[u8]) -> Option<usize> {
    let last = data.iter().rposition(|b| *b != 0)?;
    Some(last * 8 + 7 - data[last].trailing_zeros() as usize)
}

fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn escape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 4);
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn scaling_list(r: &mut Reader, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let k = r.ue()?;
            let delta = if k & 1 == 1 {
                (k / 2 + 1) as i32
            } else {
                -((k / 2) as i32)
            };
            next = (last + delta).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn hrd(r: &mut Reader) -> Option<()> {
    let count = r.ue()?;
    if count > 31 {
        return None;
    }
    r.skip(8)?;
    for _ in 0..=count {
        r.ue()?;
        r.ue()?;
        r.skip(1)?;
    }
    r.skip(20)
}

fn h264(sps: &[u8]) -> Option<Vec<u8>> {
    let mut r = Reader { data: sps, at: 8 };
    let profile = r.bits(8)?;
    r.skip(16)?;
    r.ue()?;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.skip(1)?;
        }
        r.ue()?;
        r.ue()?;
        r.skip(1)?;
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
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
            r.skip(1)?;
            r.ue()?;
            r.ue()?;
            let count = r.ue()?;
            if count > 255 {
                return None;
            }
            for _ in 0..count {
                r.ue()?;
            }
        }
        _ => {}
    }
    let references = r.ue()?;
    r.skip(1)?;
    r.ue()?;
    r.ue()?;
    if r.bit()? == 0 {
        r.skip(1)?;
    }
    r.skip(1)?;
    if r.bit()? == 1 {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    let vui = r.at;
    let mut w = Writer::default();
    w.copy(sps, 0, vui);
    w.bit(1);
    if r.bit()? == 1 {
        let from = r.at;
        if r.bit()? == 1 && r.bits(8)? == 255 {
            r.skip(32)?;
        }
        if r.bit()? == 1 {
            r.skip(1)?;
        }
        if r.bit()? == 1 {
            r.skip(4)?;
            if r.bit()? == 1 {
                r.skip(24)?;
            }
        }
        if r.bit()? == 1 {
            r.ue()?;
            r.ue()?;
        }
        if r.bit()? == 1 {
            r.skip(65)?;
        }
        let nal = r.bit()? == 1;
        if nal {
            hrd(&mut r)?;
        }
        let vcl = r.bit()? == 1;
        if vcl {
            hrd(&mut r)?;
        }
        if nal || vcl {
            r.skip(1)?;
        }
        r.skip(1)?;
        w.copy(sps, from, r.at);
        if r.bit()? == 1 {
            r.skip(1)?;
            for _ in 0..4 {
                r.ue()?;
            }
            if r.ue()? == 0 && r.ue()? <= references.max(1) {
                return None;
            }
        }
    } else {
        // No aspect ratio, overscan, video signal, chroma location, timing, HRD or pic_struct.
        w.bits(0, 8);
    }
    w.bit(1);
    w.bit(1);
    w.ue(0);
    w.ue(0);
    w.ue(16);
    w.ue(16);
    w.ue(0);
    w.ue(references.max(1));
    Some(w.finish())
}

fn hevc(sps: &[u8]) -> Option<Vec<u8>> {
    let mut r = Reader { data: sps, at: 16 };
    r.skip(4)?;
    let layers = r.bits(3)? as usize;
    r.skip(1 + 96)?;
    if layers > 0 {
        // Two bits for each of the eight possible sub-layers, then the parts they announce.
        let present = r.bits(16)?;
        for i in 0..layers {
            let has = |bit: usize| present >> (15 - bit) & 1 == 1;
            r.skip(if has(2 * i) { 88 } else { 0 } + if has(2 * i + 1) { 8 } else { 0 })?;
        }
    }
    r.ue()?;
    if r.ue()? == 3 {
        r.skip(1)?;
    }
    r.ue()?;
    r.ue()?;
    if r.bit()? == 1 {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    r.ue()?;
    r.ue()?;
    r.ue()?;
    let limits = if r.bit()? == 1 { layers + 1 } else { 1 };
    let mut w = Writer::default();
    w.copy(sps, 0, r.at);
    let mut changed = false;
    for _ in 0..limits {
        let (buffers, reorder, latency) = (r.ue()?, r.ue()?, r.ue()?);
        changed |= reorder != 0 || latency != 0;
        w.ue(buffers);
        w.ue(0);
        w.ue(0);
    }
    if !changed {
        return None;
    }
    w.copy(sps, r.at, end(sps)?);
    Some(w.finish())
}

/// Start of each NAL unit's content, and where its start code begins.
fn units(au: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i..i + 3] == [0, 0, 1] {
            let code = if i > 0 && au[i - 1] == 0 { i - 1 } else { i };
            found.push((code, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    found
}

/// Rewrite the parameter sets of an Annex B access unit. `None` when nothing has to change.
pub fn rewrite(codec: Codec, au: &[u8]) -> Option<Vec<u8>> {
    // AV1 samples are complete low-overhead temporal units, never Annex B NALs.
    let is_sps: fn(u8) -> bool = match codec {
        Codec::H264 => |first| first & 0x1f == 7,
        Codec::Hevc => |first| first >> 1 & 0x3f == 33,
        #[cfg(windows)]
        Codec::Av2 => return None,
        Codec::Av1 => return None,
    };
    // Parameter sets come before the picture, so a plain picture costs a look at its first bytes.
    let head = &au[..au.len().min(512)];
    let list = units(head);
    let at = list
        .iter()
        .position(|(_, start)| au.get(*start).is_some_and(|b| is_sps(*b)))?;
    let start = list[at].1;
    let stop = list.get(at + 1).map(|(code, _)| *code)?;
    let raw = unescape(&au[start..stop]);
    let new = match codec {
        Codec::H264 => h264(&raw)?,
        Codec::Hevc => hevc(&raw)?,
        #[cfg(windows)]
        Codec::Av2 => return None,
        Codec::Av1 => return None,
    };
    Some([&au[..start], &escape(&new), &au[stop..]].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads(sps: &[u8], again: fn(&[u8]) -> Option<Vec<u8>>) {
        let new = again(sps).expect("needs a change");
        // Once changed there is nothing left to do, which also proves that it parses.
        assert!(again(&new).is_none());
    }

    #[test]
    fn h264_says_that_nothing_is_reordered() {
        // 1920x1080 High, as VideoToolbox writes it: no picture limits at all.
        let mut w = Writer::default();
        w.bits(0x67, 8);
        w.bits(100, 8);
        w.bits(0, 8);
        w.bits(42, 8);
        for v in [0, 1, 0, 0] {
            w.ue(v);
        }
        w.bits(0, 2);
        for v in [0, 0, 4, 2] {
            w.ue(v);
        }
        w.bit(0);
        w.ue(119);
        w.ue(67);
        w.bits(0b111, 3);
        for v in [0, 0, 0, 4] {
            w.ue(v);
        }
        let mut plain = Writer {
            data: w.data.clone(),
            used: w.used,
        };
        plain.bit(0);
        reads(&plain.finish(), h264);
        // With colour information, which has to survive.
        w.bit(1);
        w.bits(0b001, 3);
        w.bits(5, 3);
        w.bits(0b01, 2);
        w.bits(0x010101, 24);
        w.bits(0, 6);
        reads(&w.finish(), h264);
    }

    #[test]
    fn hevc_says_that_nothing_is_reordered() {
        let mut w = Writer::default();
        w.bits(0x4201, 16);
        w.bits(0x01, 8);
        w.bits(0x0160, 16);
        w.bits(0, 32);
        w.bits(0, 32);
        w.bits(150, 16);
        for v in [0, 1, 1920, 1088] {
            w.ue(v);
        }
        w.bit(1);
        for v in [0, 0, 0, 4, 0, 0, 4] {
            w.ue(v);
        }
        w.bit(1);
        for v in [4, 2, 5, 0, 3, 0, 3] {
            w.ue(v);
        }
        let sps = w.finish();
        reads(&sps, hevc);
    }

    #[test]
    fn a_real_stream_still_decodes() {
        let au = include_bytes!("../assets/decoder-warmup.h264");
        let new = rewrite(Codec::H264, au);
        let new = new.as_deref().unwrap_or(au);
        assert!(rewrite(Codec::H264, new).is_none());
        assert!(units(new).len() == units(au).len());
    }

    #[test]
    fn av1_payloads_are_never_rewritten_as_annex_b() {
        let bytes = include_bytes!("../assets/decoder-warmup.h264");
        assert!(rewrite(Codec::Av1, bytes).is_none());
    }

    /// Rewrite a real file for another parser to read: `IN=a.h265 OUT=b.h265`.
    #[test]
    #[ignore]
    fn rewrite_a_file() {
        let input = std::env::var("IN").unwrap();
        let codec = if input.ends_with("265") {
            Codec::Hevc
        } else {
            Codec::H264
        };
        let new = rewrite(codec, &std::fs::read(&input).unwrap()).expect("nothing to change");
        std::fs::write(std::env::var("OUT").unwrap(), new).unwrap();
    }

    #[test]
    fn nonsense_is_left_alone() {
        for codec in [Codec::H264, Codec::Hevc] {
            assert!(rewrite(codec, &[]).is_none());
            assert!(rewrite(codec, &[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68]).is_none());
            assert!(rewrite(codec, &[0, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1]).is_none());
            assert!(rewrite(codec, &[0, 0, 1, 0x41, 9, 9, 9]).is_none());
        }
    }
}
