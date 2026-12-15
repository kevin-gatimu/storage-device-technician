//! Fake-capacity and surface verification subsystem.

pub mod device;
pub mod engine;
pub mod pattern;

pub use device::{AlignedBuf, BlockDevice, OsBlockDevice};
pub use engine::{
    HEATMAP_BUCKETS, SectorHealth, VerifyMode, VerifyPhase, VerifyProgressEvent, VerifyReport,
    run_verify,
};
