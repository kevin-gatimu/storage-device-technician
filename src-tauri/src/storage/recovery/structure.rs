//! Works out where a file ends by following its own format, instead of guessing.
//!
//! Every parser is read-only, bounded, and returns `None` on anything unexpected.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::storage::verify::{AlignedBuf, BlockDevice};

use super::{CarveKind, KNOWN_MP4_BOXES, find_subslice, salvage::SalvageReader};

const PROBE_BYTES: usize = 256 * 1024;
const MAX_JPEG_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PDF_BYTES: u64 = 512 * 1024 * 1024;
const MAX_STEPS: usize = 4_000_000;

/// Exact extent of a file whose structure was followed to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Measured {
    pub kind: CarveKind,
    pub size: u64,
    /// True when an end marker was reached, so nothing else can start inside the file.
    pub end_seen: bool,
}

/// Reusable read cache for random access while measuring.
pub(super) struct ProbeCache {
    buf: AlignedBuf,
    offset: u64,
    len: usize,
    salvage: SalvageReader,
    /// Set when the disk itself stopped answering.
    pub device_error: Option<String>,
}

impl ProbeCache {
    pub fn unreadable_bytes(&self) -> u64 {
        self.salvage.unreadable_bytes
    }

    pub fn new(sector: usize) -> Result<Self, String> {
        Ok(Self {
            buf: AlignedBuf::new(PROBE_BYTES.max(sector), sector.max(512))?,
            offset: 0,
            len: 0,
            salvage: SalvageReader::default(),
            device_error: None,
        })
    }
}

pub(super) struct Probe<'a, D: BlockDevice> {
    dev: &'a mut D,
    cache: &'a mut ProbeCache,
    total: u64,
    cancel: &'a AtomicBool,
}

impl<'a, D: BlockDevice> Probe<'a, D> {
    pub fn new(
        dev: &'a mut D,
        cache: &'a mut ProbeCache,
        total: u64,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            dev,
            cache,
            total,
            cancel,
        }
    }

    /// Cached bytes from `at` to the end of the cache window. Never empty.
    fn chunk(&mut self, at: u64) -> Option<&[u8]> {
        if at >= self.total {
            return None;
        }
        let cache = &mut *self.cache;
        if cache.len == 0 || at < cache.offset || at >= cache.offset + cache.len as u64 {
            if self.cancel.load(Ordering::SeqCst) {
                return None;
            }
            let sector = u64::from(self.dev.sector_size());
            let start = at / sector * sector;
            let len = (cache.buf.len() as u64).min(self.total - start) as usize;
            cache.len = 0;
            let slice = &mut cache.buf.as_mut_slice()[..len];
            if let Err(err) = cache.salvage.read(self.dev, start, slice) {
                cache.device_error = Some(err);
                return None;
            }
            cache.offset = start;
            cache.len = len;
        }
        Some(&cache.buf.as_slice()[(at - cache.offset) as usize..cache.len])
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    pub fn bytes<const N: usize>(&mut self, at: u64) -> Option<[u8; N]> {
        let mut out = [0u8; N];
        self.fill(at, &mut out)?;
        Some(out)
    }

    pub fn fill(&mut self, at: u64, out: &mut [u8]) -> Option<()> {
        let mut done = 0;
        while done < out.len() {
            let chunk = self.chunk(at.checked_add(done as u64)?)?;
            let n = chunk.len().min(out.len() - done);
            out[done..done + n].copy_from_slice(&chunk[..n]);
            done += n;
        }
        Some(())
    }

    fn be32(&mut self, at: u64) -> Option<u32> {
        self.bytes(at).map(u32::from_be_bytes)
    }

    fn le32(&mut self, at: u64) -> Option<u32> {
        self.bytes(at).map(u32::from_le_bytes)
    }

    /// Finds `needle` starting in `[from, to)`.
    pub fn find(&mut self, from: u64, to: u64, needle: &[u8]) -> Option<u64> {
        let to = to.min(self.total);
        let overlap = needle.len().checked_sub(1)?;
        let mut at = from;
        let mut tail: Vec<u8> = Vec::new();
        while at < to {
            let chunk = self.chunk(at)?;
            let read = chunk.len() as u64;
            // Join the previous tail so a match across two chunks is not missed.
            if !tail.is_empty() {
                let base = at - tail.len() as u64;
                tail.extend_from_slice(&chunk[..chunk.len().min(overlap)]);
                if let Some(pos) = find_subslice(&tail, needle) {
                    return Some(base + pos as u64).filter(|p| *p < to);
                }
            }
            if let Some(pos) = find_subslice(chunk, needle) {
                return Some(at + pos as u64).filter(|p| *p < to);
            }
            tail = chunk[chunk.len().saturating_sub(overlap)..].to_vec();
            at += read;
        }
        None
    }

    /// Measures the file of type `kind` that starts at `start`.
    pub fn measure(&mut self, kind: CarveKind, start: u64) -> Option<Measured> {
        let (kind, end, end_seen) = match kind {
            CarveKind::Jpeg => (kind, self.jpeg(start)?, true),
            CarveKind::Png => (kind, self.png(start)?, true),
            CarveKind::Gif => (kind, self.gif(start)?, true),
            CarveKind::Pdf => (kind, self.pdf(start)?, true),
            CarveKind::Zip | CarveKind::Docx | CarveKind::Xlsx | CarveKind::Pptx => {
                let (kind, end) = self.zip(start)?;
                (kind, end, true)
            }
            CarveKind::Rar => (kind, self.rar(start)?, true),
            CarveKind::Mp4 | CarveKind::Mov | CarveKind::Heic | CarveKind::M4a => {
                let (end, end_seen) = self.iso_media(start)?;
                (kind, end, end_seen)
            }
            CarveKind::Webp | CarveKind::Avi | CarveKind::Wav => (kind, self.riff(start)?, false),
            CarveKind::Bmp => (kind, self.bmp(start)?, false),
            CarveKind::Tiff => (kind, self.tiff(start)?, false),
            CarveKind::Mkv => (kind, self.matroska(start)?, false),
            CarveKind::Mp3 => (kind, self.mp3(start)?, true),
            CarveKind::SevenZ => (kind, self.seven_z(start)?, false),
            CarveKind::Sqlite => (kind, self.sqlite(start)?, false),
            CarveKind::Flac => return None,
        };
        (end > start && end <= self.total).then_some(Measured {
            kind,
            size: end - start,
            end_seen,
        })
    }

    /// Follows segments so an embedded thumbnail's end marker is not taken for the photo's.
    fn jpeg(&mut self, start: u64) -> Option<u64> {
        let limit = start.saturating_add(MAX_JPEG_BYTES).min(self.total);
        let mut at = start + 2;
        let mut saw_scan = false;
        while at < limit {
            let [ff, marker] = self.bytes(at)?;
            if ff != 0xFF {
                return None;
            }
            match marker {
                0xFF => at += 1,
                0xD9 => return saw_scan.then_some(at + 2),
                0x01 | 0xD0..=0xD7 => at += 2,
                0xC0..=0xFE => {
                    let len = u16::from_be_bytes(self.bytes(at + 2)?);
                    if len < 2 {
                        return None;
                    }
                    at += 2 + u64::from(len);
                    if marker == 0xDA {
                        saw_scan = true;
                        at = self.next_jpeg_marker(at, limit)?;
                    }
                }
                _ => return None,
            }
        }
        None
    }

    /// Skips compressed image data, where 0xFF is always followed by 0x00 or a restart marker.
    fn next_jpeg_marker(&mut self, mut at: u64, limit: u64) -> Option<u64> {
        while at < limit {
            let chunk = self.chunk(at)?;
            match chunk.iter().position(|b| *b == 0xFF) {
                None => at += chunk.len() as u64,
                Some(pos) => {
                    at += pos as u64;
                    let [_, next] = self.bytes(at)?;
                    match next {
                        0x00 | 0xD0..=0xD7 => at += 2,
                        0xFF => at += 1,
                        _ => return Some(at),
                    }
                }
            }
        }
        None
    }

    fn png(&mut self, start: u64) -> Option<u64> {
        let mut at = start + 8;
        for step in 0..MAX_STEPS {
            let len = self.be32(at)?;
            let name: [u8; 4] = self.bytes(at + 4)?;
            if len > i32::MAX as u32
                || !name.iter().all(u8::is_ascii_alphabetic)
                || (step == 0 && &name != b"IHDR")
            {
                return None;
            }
            at += 12 + u64::from(len);
            if &name == b"IEND" {
                return Some(at);
            }
        }
        None
    }

    fn gif(&mut self, start: u64) -> Option<u64> {
        let color_table = |flags: u8| {
            if flags & 0x80 != 0 {
                3u64 << ((flags & 7) + 1)
            } else {
                0
            }
        };
        let [flags] = self.bytes(start + 10)?;
        let mut at = start + 13 + color_table(flags);
        let mut saw_image = false;
        for _ in 0..MAX_STEPS {
            let [block] = self.bytes(at)?;
            at = match block {
                0x3B => return saw_image.then_some(at + 1),
                0x21 => self.gif_sub_blocks(at + 2)?,
                0x2C => {
                    saw_image = true;
                    let [flags] = self.bytes(at + 9)?;
                    self.gif_sub_blocks(at + 11 + color_table(flags))?
                }
                _ => return None,
            };
        }
        None
    }

    fn gif_sub_blocks(&mut self, mut at: u64) -> Option<u64> {
        for _ in 0..MAX_STEPS {
            let [len] = self.bytes(at)?;
            at += 1 + u64::from(len);
            if len == 0 {
                return Some(at);
            }
        }
        None
    }

    fn pdf(&mut self, start: u64) -> Option<u64> {
        let limit = start.saturating_add(MAX_PDF_BYTES).min(self.total);
        let mut head = vec![0u8; (limit - start).min(1024) as usize];
        self.fill(start, &mut head)?;
        // A web-optimized PDF has an early end marker but states its full length up front.
        if find_subslice(&head, b"/Linearized").is_some()
            && let Some(pos) = find_subslice(&head, b"/L ")
        {
            let digits: String = head[pos + 3..]
                .iter()
                .skip_while(|b| **b == b' ')
                .take_while(|b| b.is_ascii_digit())
                .map(|b| *b as char)
                .collect();
            if let Ok(len) = digits.parse::<u64>()
                && let Some(end) = start.checked_add(len).filter(|end| *end <= limit)
                && let Some(marker) = self.find(end.saturating_sub(1024).max(start), end, b"%%EOF")
                && marker < end
            {
                return Some(end);
            }
        }

        let mut at = start;
        for _ in 0..MAX_STEPS {
            let end = self.find(at, limit, b"%%EOF")? + 5;
            // Saving changes appends more objects and another marker after this one.
            let mut next = end;
            while next < end + 4 && matches!(self.bytes(next), Some([b'\r' | b'\n' | b' '])) {
                next += 1;
            }
            match self.bytes(next) {
                Some([b'0'..=b'9' | b'x']) if next > end => at = end,
                _ => return Some(end),
            }
        }
        None
    }

    /// Follows entries to the end record and identifies Office files by their contents.
    fn zip(&mut self, start: u64) -> Option<(CarveKind, u64)> {
        let mut kind = CarveKind::Zip;
        let mut at = start;
        for _ in 0..MAX_STEPS {
            match &self.bytes::<4>(at)? {
                b"PK\x03\x04" => {
                    let head: [u8; 30] = self.bytes(at)?;
                    let u16_at = |i: usize| u16::from_le_bytes([head[i], head[i + 1]]);
                    let packed = u32::from_le_bytes([head[18], head[19], head[20], head[21]]);
                    let (name_len, extra_len) = (u16_at(26), u16_at(28));
                    let mut name = [0u8; 5];
                    let shown = usize::from(name_len).min(5);
                    self.fill(at + 30, &mut name[..shown])?;
                    if name.starts_with(b"word/") {
                        kind = CarveKind::Docx;
                    } else if name.starts_with(b"xl/") {
                        kind = CarveKind::Xlsx;
                    } else if name.starts_with(b"ppt/") {
                        kind = CarveKind::Pptx;
                    }
                    let extra_at = at + 30 + u64::from(name_len);
                    let data = extra_at + u64::from(extra_len);
                    at = if u16_at(6) & 8 != 0 && packed == 0 {
                        self.zip_descriptor(data)?
                    } else if packed == u32::MAX {
                        data.checked_add(self.zip64_packed(extra_at, data)?)?
                    } else {
                        data + u64::from(packed)
                    };
                }
                b"PK\x01\x02" => {
                    let head: [u8; 46] = self.bytes(at)?;
                    let u16_at = |i: usize| u64::from(u16::from_le_bytes([head[i], head[i + 1]]));
                    at += 46 + u16_at(28) + u16_at(30) + u16_at(32);
                }
                b"PK\x06\x06" => {
                    at = at
                        .checked_add(12)?
                        .checked_add(u64::from_le_bytes(self.bytes(at + 4)?))?;
                }
                b"PK\x06\x07" => at += 20,
                b"PK\x05\x06" => {
                    let comment = u16::from_le_bytes(self.bytes(at + 20)?);
                    return Some((kind, at + 22 + u64::from(comment)));
                }
                _ => return None,
            }
        }
        None
    }

    /// Finds the trailer of an entry whose size was not known when it was written.
    fn zip_descriptor(&mut self, data: u64) -> Option<u64> {
        let limit = data.saturating_add(MAX_PDF_BYTES);
        let mut at = data;
        loop {
            at = self.find(at, limit, b"PK\x07\x08")?;
            let packed = at - data;
            if u64::from(self.le32(at + 8)?) == packed {
                // The zip64 form stores both sizes in eight bytes.
                let wide = u64::from_le_bytes(self.bytes(at + 8)?) == packed
                    && self.bytes::<2>(at + 24) == Some(*b"PK");
                return Some(at + if wide { 24 } else { 16 });
            }
            at += 4;
        }
    }

    fn zip64_packed(&mut self, mut at: u64, end: u64) -> Option<u64> {
        while at + 4 <= end {
            let [a, b, c, d] = self.bytes(at)?;
            let len = u16::from_le_bytes([c, d]);
            if [a, b] == [1, 0] && len >= 16 {
                return Some(u64::from_le_bytes(self.bytes(at + 12)?));
            }
            at += 4 + u64::from(len);
        }
        None
    }

    fn rar(&mut self, start: u64) -> Option<u64> {
        let [version] = self.bytes(start + 6)?;
        if version == 1 {
            return self.rar5(start + 8);
        }
        let mut at = start + 7;
        for _ in 0..MAX_STEPS {
            let head: [u8; 7] = self.bytes(at)?;
            let flags = u16::from_le_bytes([head[3], head[4]]);
            let size = u16::from_le_bytes([head[5], head[6]]);
            if !(0x72..=0x7B).contains(&head[2]) || size < 7 {
                return None;
            }
            let mut packed = 0u64;
            if flags & 0x8000 != 0 {
                packed = u64::from(self.le32(at + 7)?);
                // Files over 4 GiB keep the upper half in the file header.
                if head[2] == 0x74 && flags & 0x100 != 0 {
                    packed |= u64::from(self.le32(at + 32)?) << 32;
                }
            }
            at = at.checked_add(u64::from(size))?.checked_add(packed)?;
            if head[2] == 0x7B {
                return Some(at);
            }
        }
        None
    }

    fn rar5(&mut self, mut at: u64) -> Option<u64> {
        for _ in 0..MAX_STEPS {
            let (size, header) = self.vint(at + 4)?;
            let (kind, pos) = self.vint(header)?;
            let (flags, mut pos) = self.vint(pos)?;
            if !(1..=5).contains(&kind) || size == 0 {
                return None;
            }
            if flags & 1 != 0 {
                pos = self.vint(pos)?.1;
            }
            let packed = if flags & 2 != 0 { self.vint(pos)?.0 } else { 0 };
            at = header.checked_add(size)?.checked_add(packed)?;
            if kind == 5 {
                return Some(at);
            }
        }
        None
    }

    fn vint(&mut self, at: u64) -> Option<(u64, u64)> {
        let mut value = 0u64;
        for i in 0..9u64 {
            let [b] = self.bytes(at + i)?;
            value |= u64::from(b & 0x7F) << (7 * i);
            if b & 0x80 == 0 {
                return Some((value, at + i + 1));
            }
        }
        None
    }

    fn iso_media(&mut self, start: u64) -> Option<(u64, bool)> {
        let mut at = start;
        let mut last = [0u8; 4];
        let mut has_content = false;
        for _ in 0..MAX_STEPS {
            let Some(head) = self.bytes::<8>(at) else {
                break;
            };
            let name = [head[4], head[5], head[6], head[7]];
            // A second file type box is the next file, not part of this one.
            if !KNOWN_MP4_BOXES.contains(&name) || (at > start && &name == b"ftyp") {
                break;
            }
            let size = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
                0 => return None,
                1 => u64::from_be_bytes(self.bytes(at + 8)?),
                n => u64::from(n),
            };
            if size < 8 {
                break;
            }
            let end = at.checked_add(size).filter(|end| *end <= self.total)?;
            has_content |= matches!(&name, b"moov" | b"mdat" | b"moof");
            last = name;
            at = end;
        }
        // An index written after the media proves the media itself was followed correctly.
        has_content.then_some((at, matches!(&last, b"moov" | b"mfra")))
    }

    fn riff(&mut self, start: u64) -> Option<u64> {
        let mut at = start;
        loop {
            let size = u64::from(self.le32(at + 4)?);
            if size < 4 {
                return None;
            }
            at += 8 + size + size % 2;
            // AVI files over 1 GB continue in extra RIFF parts.
            match self.bytes::<12>(at) {
                Some(next) if &next[..4] == b"RIFF" && &next[8..] == b"AVIX" => {}
                _ => break,
            }
        }
        // The pad byte is optional at the very end of a file.
        Some(at.min(self.total))
    }

    fn bmp(&mut self, start: u64) -> Option<u64> {
        let size = self.le32(start + 2)?;
        let reserved = self.le32(start + 6)?;
        let pixels = self.le32(start + 10)?;
        let header = self.le32(start + 14)?;
        (reserved == 0
            && matches!(header, 12 | 40 | 52 | 56 | 64 | 108 | 124)
            && pixels >= 14 + header
            && pixels < size)
            .then(|| start + u64::from(size))
    }

    fn seven_z(&mut self, start: u64) -> Option<u64> {
        let offset = u64::from_le_bytes(self.bytes(start + 12)?);
        let size = u64::from_le_bytes(self.bytes(start + 20)?);
        if size == 0 {
            return None;
        }
        (start + 32).checked_add(offset)?.checked_add(size)
    }

    fn sqlite(&mut self, start: u64) -> Option<u64> {
        let page = match u16::from_be_bytes(self.bytes(start + 16)?) {
            1 => 65_536u64,
            n => u64::from(n),
        };
        let count = u64::from(self.be32(start + 28)?);
        (page >= 512 && page.is_power_of_two() && count > 0).then(|| start + page * count)
    }

    fn matroska(&mut self, start: u64) -> Option<u64> {
        let (len, at) = self.ebml_size(start + 4)?;
        let segment = at.checked_add(len)?;
        if self.bytes(segment)? != [0x18, 0x53, 0x80, 0x67] {
            return None;
        }
        let (len, at) = self.ebml_size(segment + 4)?;
        at.checked_add(len)
    }

    fn ebml_size(&mut self, at: u64) -> Option<(u64, u64)> {
        let [first] = self.bytes(at)?;
        let width = u64::from(first.leading_zeros()) + 1;
        if width > 8 {
            return None;
        }
        let mut value = u64::from(first) & ((1 << (8 - width)) - 1);
        for i in 1..width {
            let [b] = self.bytes(at + i)?;
            value = value << 8 | u64::from(b);
        }
        // All ones means the length was never written, as in an interrupted recording.
        (value != (1 << (7 * width)) - 1).then_some((value, at + width))
    }

    fn mp3(&mut self, start: u64) -> Option<u64> {
        let size: [u8; 4] = self.bytes(start + 6)?;
        if size.iter().any(|b| b & 0x80 != 0) {
            return None;
        }
        let tag = size.iter().fold(0u64, |n, b| n << 7 | u64::from(*b));
        let mut at = start + 10 + tag;
        let mut frames = 0;
        while let Some(len) = self.bytes(at).and_then(mp3_frame_len) {
            at += len;
            frames += 1;
            if frames > MAX_STEPS {
                return None;
            }
        }
        if frames < 3 {
            return None;
        }
        if self.bytes(at) == Some(*b"TAG") {
            at += 128;
        }
        Some(at.min(self.total))
    }

    /// Covers camera raw files too, which are TIFF inside (DNG, NEF, CR2, ARW).
    fn tiff(&mut self, start: u64) -> Option<u64> {
        let little = self.bytes(start)? == *b"II";
        let mut pending = vec![u64::from(self.tiff_u32(start + 4, little)?)];
        let mut seen: Vec<u64> = Vec::new();
        let mut end = 0u64;
        let mut has_image = false;

        while let Some(ifd) = pending.pop() {
            if ifd < 8 || seen.contains(&ifd) || seen.len() >= 64 {
                continue;
            }
            seen.push(ifd);
            let count = u64::from(self.tiff_u16(start + ifd, little)?);
            if count == 0 || count > 1024 {
                return None;
            }
            end = end.max(ifd + 2 + count * 12 + 4);
            let (mut offsets, mut lengths) = (Vec::new(), Vec::new());
            for i in 0..count {
                let entry = start + ifd + 2 + i * 12;
                let tag = self.tiff_u16(entry, little)?;
                let kind = self.tiff_u16(entry + 2, little)?;
                let n = u64::from(self.tiff_u32(entry + 4, little)?);
                let width = match kind {
                    1 | 2 | 6 | 7 => 1,
                    3 | 8 => 2,
                    4 | 9 | 11 | 13 => 4,
                    5 | 10 | 12 => 8,
                    _ => return None,
                };
                let mut values = entry + 8;
                if n * width > 4 {
                    let at = u64::from(self.tiff_u32(entry + 8, little)?);
                    end = end.max(at + n * width);
                    values = start + at;
                }
                let list = match tag {
                    273 | 324 | 513 => &mut offsets,
                    279 | 325 | 514 => &mut lengths,
                    330 | 34665 => &mut pending,
                    _ => continue,
                };
                if n > 1_000_000 {
                    return None;
                }
                for k in 0..n {
                    list.push(match width {
                        2 => u64::from(self.tiff_u16(values + k * 2, little)?),
                        4 => u64::from(self.tiff_u32(values + k * 4, little)?),
                        _ => return None,
                    });
                }
            }
            for (at, len) in offsets.iter().zip(&lengths) {
                has_image = true;
                end = end.max(at + len);
            }
            pending.push(u64::from(
                self.tiff_u32(start + ifd + 2 + count * 12, little)?,
            ));
        }
        has_image.then(|| start + end)
    }

    fn tiff_u16(&mut self, at: u64, little: bool) -> Option<u16> {
        let raw = self.bytes(at)?;
        Some(if little {
            u16::from_le_bytes(raw)
        } else {
            u16::from_be_bytes(raw)
        })
    }

    fn tiff_u32(&mut self, at: u64, little: bool) -> Option<u32> {
        if little { self.le32(at) } else { self.be32(at) }
    }

    /// Largest size a FLAC can have, from its sample count. Its frames state no lengths, and
    /// players ignore anything after the last sample.
    pub fn flac_upper_bound(&mut self, start: u64) -> Option<u64> {
        let info: [u8; 8] = self.bytes(start + 18)?;
        let bits = u64::from_be_bytes(info);
        let channels = (bits >> 41 & 7) + 1;
        let depth = (bits >> 36 & 31) + 1;
        let samples = bits & 0xF_FFFF_FFFF;
        let mut at = start + 4;
        loop {
            let [flags, a, b, c] = self.bytes(at)?;
            at += 4 + u64::from(u32::from_be_bytes([0, a, b, c]));
            if flags & 0x80 != 0 {
                break;
            }
        }
        (samples > 0).then(|| at - start + samples * channels * depth.div_ceil(8))
    }
}

/// Length of the MPEG audio frame with this header, or `None` when it is not one.
fn mp3_frame_len(head: [u8; 4]) -> Option<u64> {
    const V1_L1: [u32; 15] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ];
    const V1_L2: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ];
    const V1_L3: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const V2_L1: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ];
    const V2_L23: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    if head[0] != 0xFF || head[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = head[1] >> 3 & 3;
    let layer = head[1] >> 1 & 3;
    let rate_index = usize::from(head[2] >> 4);
    let table = match (version, layer) {
        (1, _) | (_, 0) => return None,
        (3, 3) => V1_L1,
        (3, 2) => V1_L2,
        (3, _) => V1_L3,
        (_, 3) => V2_L1,
        _ => V2_L23,
    };
    let bitrate = *table.get(rate_index).filter(|rate| **rate > 0)? * 1000;
    let base = *[44_100u32, 48_000, 32_000].get(usize::from(head[2] >> 2 & 3))?;
    let sample_rate = match version {
        3 => base,
        2 => base / 2,
        _ => base / 4,
    };
    let padding = u32::from(head[2] >> 1 & 1);
    Some(u64::from(match (layer, version) {
        (3, _) => (12 * bitrate / sample_rate + padding) * 4,
        (1, 0 | 2) => 72 * bitrate / sample_rate + padding,
        _ => 144 * bitrate / sample_rate + padding,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::salvage::tests::FaultyDisk;
    use super::*;

    fn measure(kind: CarveKind, file: &[u8]) -> Option<(CarveKind, u64)> {
        // Junk after the file must not be counted, and a chunk boundary must not matter.
        let lead = PROBE_BYTES - 512;
        let mut data = vec![0xA5; lead];
        data.extend_from_slice(file);
        data.resize((data.len() + 4096).div_ceil(512) * 512, 0);
        let total = data.len() as u64;
        let mut disk = FaultyDisk {
            data,
            bad: Vec::new(),
            unplugged: false,
        };
        let mut cache = ProbeCache::new(512).unwrap();
        let cancel = AtomicBool::new(false);
        let mut probe = Probe::new(&mut disk, &mut cache, total, &cancel);
        probe.measure(kind, 0);
        probe
            .measure(kind, lead as u64)
            .map(|found| (found.kind, found.size))
    }

    fn assert_exact(kind: CarveKind, file: &[u8]) {
        assert_eq!(measure(kind, file), Some((kind, file.len() as u64)));
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, marker];
        out.extend_from_slice(&(body.len() as u16 + 2).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn small_jpeg(scan: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        out.extend(segment(0xDB, &[1; 64]));
        out.extend(segment(0xDA, &[0; 6]));
        out.extend_from_slice(scan);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    #[test]
    fn jpeg_ignores_the_thumbnail_end_marker() {
        let mut exif = b"Exif\0\0".to_vec();
        exif.extend(small_jpeg(&[0x12; 50]));
        let mut photo = vec![0xFF, 0xD8];
        photo.extend(segment(0xE1, &exif));
        // Stuffed bytes, a restart marker, and a second scan as in progressive photos.
        photo.extend(segment(0xDA, &[0; 6]));
        photo.extend_from_slice(&[0x33, 0xFF, 0x00, 0x44, 0xFF, 0xD3, 0x55]);
        photo.extend(segment(0xC4, &[2; 20]));
        photo.extend(segment(0xDA, &[0; 6]));
        photo.extend_from_slice(&[0x66; 1500]);
        photo.extend_from_slice(&[0xFF, 0xD9]);
        assert_exact(CarveKind::Jpeg, &photo);
        assert_eq!(measure(CarveKind::Jpeg, &photo[..900]), None);
    }

    #[test]
    fn gif_ignores_trailer_bytes_inside_the_image() {
        let mut gif = b"GIF89a\x10\x00\x10\x00\x80\x00\x00".to_vec();
        gif.extend_from_slice(&[0x3B; 6]);
        gif.extend_from_slice(&[0x21, 0xF9, 4, 0x3B, 0x3B, 0x3B, 0x3B, 0]);
        gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 16, 0, 16, 0, 0, 2]);
        gif.extend_from_slice(&[3, 0x3B, 0x3B, 0x3B, 0]);
        gif.push(0x3B);
        assert_exact(CarveKind::Gif, &gif);
    }

    #[test]
    fn pdf_follows_updates_and_the_stated_length() {
        assert_exact(
            CarveKind::Pdf,
            b"%PDF-1.4\n1 0 obj\nendobj\n%%EOF\n7 0 obj\nendobj\nxref\n%%EOF",
        );
        let mut web = b"%PDF-1.5\n1 0 obj\n<</Linearized 1/L 000/O 3>>\nendobj\n".to_vec();
        web.extend_from_slice(b"xref\n%%EOF\n\0binary");
        web.extend_from_slice(&[b'z'; 200]);
        web.extend_from_slice(b"%%EOF\n");
        let len = web.len().to_string();
        let pos = find_subslice(&web, b"/L 000").unwrap() + 3;
        web[pos..pos + 3].copy_from_slice(len.as_bytes());
        assert_exact(CarveKind::Pdf, &web);
    }

    fn zip_entry(name: &str, data: &[u8], streamed: bool) -> Vec<u8> {
        let mut out = b"PK\x03\x04\x14\0".to_vec();
        out.extend_from_slice(&(if streamed { 8u16 } else { 0 }).to_le_bytes());
        out.extend_from_slice(&[0; 10]);
        let size = if streamed { 0 } else { data.len() as u32 };
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        if streamed {
            out.extend_from_slice(b"PK\x07\x08\0\0\0\0");
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        }
        out
    }

    #[test]
    fn zip_skips_nested_archives_and_recognises_office_files() {
        let mut end = b"PK\x05\x06".to_vec();
        end.extend_from_slice(&[0; 16]);
        end.extend_from_slice(&[2, 0, b'o', b'k']);

        let mut zip = zip_entry("inner.zip", &end, false);
        zip.extend(zip_entry("b", &[9; 700], true));
        zip.extend_from_slice(&end);
        assert_exact(CarveKind::Zip, &zip);

        // Office files start with other entries, so the first name does not reveal the type.
        let mut docx = zip_entry("[Content_Types].xml", &[1; 600], false);
        docx.extend(zip_entry("word/document.xml", &[1; 30], false));
        docx.extend_from_slice(&end);
        assert_eq!(
            measure(CarveKind::Zip, &docx),
            Some((CarveKind::Docx, docx.len() as u64))
        );
    }

    #[test]
    fn long_media_is_not_cut_short() {
        let mb = 1024 * 1024;
        let mut mp4 = 16u32.to_be_bytes().to_vec();
        mp4.extend_from_slice(b"ftypisom\0\0\0\0");
        mp4.extend_from_slice(&(20 * mb as u32).to_be_bytes());
        mp4.extend_from_slice(b"mdat");
        mp4.resize(16 + 20 * mb, 0x77);
        mp4.extend_from_slice(&64u32.to_be_bytes());
        mp4.extend_from_slice(b"moov");
        mp4.resize(mp4.len() + 56, 1);
        assert_exact(CarveKind::Mp4, &mp4);

        let mut mp3 = b"ID3\x04\0\0\0\0\x02\0".to_vec();
        mp3.resize(10 + 256, 0);
        for _ in 0..8000 {
            // MPEG-1 layer 3, 128 kbit/s, 44.1 kHz: 417 bytes a frame.
            mp3.extend_from_slice(&[0xFF, 0xFB, 0x90, 0]);
            mp3.resize(mp3.len() + 413, 0x11);
        }
        assert!(mp3.len() > 3 * mb);
        assert_exact(CarveKind::Mp3, &mp3);

        let mut mkv = vec![0x1A, 0x45, 0xDF, 0xA3, 0x84, 1, 2, 3, 4];
        mkv.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x43, 0xE8]);
        mkv.resize(mkv.len() + 1000, 5);
        assert_exact(CarveKind::Mkv, &mkv);
    }

    #[test]
    fn tiff_size_comes_from_its_strips() {
        let mut tiff = b"II\x2A\0\x08\0\0\0\x02\0".to_vec();
        for (tag, value) in [(273u16, 200u32), (279, 1000)] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&[4, 0, 1, 0, 0, 0]);
            tiff.extend_from_slice(&value.to_le_bytes());
        }
        tiff.extend_from_slice(&[0; 4]);
        tiff.resize(1200, 3);
        assert_exact(CarveKind::Tiff, &tiff);
    }

    #[test]
    fn random_garbage_never_panics() {
        let kinds = [
            CarveKind::Jpeg,
            CarveKind::Png,
            CarveKind::Gif,
            CarveKind::Webp,
            CarveKind::Bmp,
            CarveKind::Tiff,
            CarveKind::Heic,
            CarveKind::Mp4,
            CarveKind::Mkv,
            CarveKind::Mp3,
            CarveKind::Pdf,
            CarveKind::Zip,
            CarveKind::SevenZ,
            CarveKind::Rar,
            CarveKind::Sqlite,
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for round in 0..200 {
            let mut data: Vec<u8> = (0..8192)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    // Extreme values reach overflow paths that random bytes rarely do.
                    if round % 2 == 0 { 0xFF } else { state as u8 }
                })
                .collect();
            data[..16].copy_from_slice(&state.to_le_bytes().repeat(2));
            let mut disk = FaultyDisk {
                data,
                bad: Vec::new(),
                unplugged: false,
            };
            let mut cache = ProbeCache::new(512).unwrap();
            let cancel = AtomicBool::new(false);
            let mut probe = Probe::new(&mut disk, &mut cache, 8192, &cancel);
            for kind in kinds {
                for start in [0, 512, 7680] {
                    probe.measure(kind, start);
                }
            }
            probe.flac_upper_bound(0);
        }
    }
}
