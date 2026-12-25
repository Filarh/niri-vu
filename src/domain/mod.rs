//! The domain core: audio analysis and the meters' ballistics, with no I/O. Everything here is
//! deterministic given its inputs (samples, time, a seeded random generator), and unit-tested.

pub mod bar;
pub mod border;
pub mod contrast;
pub mod ear;
pub mod rng;
pub mod spectrum;
