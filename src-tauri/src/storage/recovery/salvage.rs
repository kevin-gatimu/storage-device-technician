//! Fault-tolerant reads for recovering data from failing media.

use crate::storage::verify::{AlignedBuf, BlockDevice};

/// Smallest span given up on when a read fails. Matches the usual physical sector size.
const GRAIN_BYTES: usize = 4096;

/// Reads past bad sectors by zero-filling only the spans that cannot be read.
#[derive(Debug, Default)]
pub(crate) struct SalvageReader {
    pub unreadable_bytes: u64,
    last_good: Option<u64>,
}

impl SalvageReader {
    /// Fills `buf` from `offset`, replacing unreadable spans with zeros.
    ///
    /// Fails only when the device itself has stopped answering, such as after being unplugged.
    pub fn read<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<(), String> {
        let Err(err) = dev.read_at(offset, buf) else {
            self.last_good = Some(offset);
            return Ok(());
        };

        // A sector that worked before separates a bad spot from a missing device.
        let grain = GRAIN_BYTES.max(dev.sector_size() as usize);
        if let Some(good) = self.last_good {
            let mut probe = AlignedBuf::new(dev.sector_size() as usize, grain)?;
            dev.read_at(good, probe.as_mut_slice())
                .map_err(|_| err.clone())?;
        }

        let lost = self.read_split(dev, offset, buf, grain);
        if self.last_good.is_none() {
            return Err(err);
        }
        self.unreadable_bytes += lost;
        Ok(())
    }

    /// Halves a failing span until the bad grains are isolated. Returns the bytes lost.
    fn read_split<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        offset: u64,
        buf: &mut [u8],
        grain: usize,
    ) -> u64 {
        if buf.len() <= grain {
            if dev.read_at(offset, buf).is_ok() {
                self.last_good = Some(offset);
                return 0;
            }
            buf.fill(0);
            return buf.len() as u64;
        }
        let half = (buf.len() / 2).div_ceil(grain) * grain;
        let mut lost = 0;
        for (start, end) in [(0, half), (half, buf.len())] {
            let part = &mut buf[start..end];
            let at = offset + start as u64;
            if dev.read_at(at, part).is_ok() {
                self.last_good = Some(at);
            } else {
                lost += self.read_split(dev, at, part, grain);
            }
        }
        lost
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// In-memory disk with unreadable byte ranges.
    pub(crate) struct FaultyDisk {
        pub data: Vec<u8>,
        pub bad: Vec<std::ops::Range<u64>>,
        pub unplugged: bool,
    }

    impl BlockDevice for FaultyDisk {
        fn size_bytes(&self) -> u64 {
            self.data.len() as u64
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
            let end = offset + buf.len() as u64;
            assert!(offset.is_multiple_of(512) && buf.len().is_multiple_of(512));
            if self.unplugged || self.bad.iter().any(|b| b.start < end && offset < b.end) {
                return Err("I/O error".into());
            }
            let Some(src) = self.data.get(offset as usize..end as usize) else {
                return Err("read past end".into());
            };
            buf.copy_from_slice(src);
            Ok(())
        }
        fn write_at(&mut self, _: u64, _: &[u8]) -> Result<(), String> {
            Err("read-only".into())
        }
        fn sync_all(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn loses_only_the_bad_grain() {
        let mut disk = FaultyDisk {
            data: vec![7; 65_536],
            bad: std::iter::once(20_480..20_992).collect(),
            unplugged: false,
        };
        let mut buf = AlignedBuf::new(65_536, 512).unwrap();
        let mut reader = SalvageReader::default();
        reader.read(&mut disk, 0, buf.as_mut_slice()).unwrap();
        assert_eq!(reader.unreadable_bytes, 4096);
        let zeros = buf.as_slice().iter().filter(|b| **b == 0).count();
        assert_eq!(zeros, 4096);
        assert!(buf.as_slice()[20_480..24_576].iter().all(|b| *b == 0));
    }

    #[test]
    fn unplugged_or_unreadable_device_is_an_error() {
        let mut disk = FaultyDisk {
            data: vec![7; 16_384],
            bad: Vec::new(),
            unplugged: false,
        };
        let mut buf = AlignedBuf::new(8192, 512).unwrap();
        let mut reader = SalvageReader::default();
        reader.read(&mut disk, 0, buf.as_mut_slice()).unwrap();
        disk.unplugged = true;
        assert!(reader.read(&mut disk, 8192, buf.as_mut_slice()).is_err());
        assert!(
            SalvageReader::default()
                .read(&mut disk, 0, buf.as_mut_slice())
                .is_err()
        );
    }
}
