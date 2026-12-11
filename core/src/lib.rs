// SPDX-License-Identifier: GPL-2.0-or-later
//! yse-core: the core of the yacer sync engine.
//!
//! Between the ALSA plugin in the player (`../plugin`) and the holder that
//! owns the backend PCMs (`../holder`): routing to backend route classes,
//! whole-burst bitstream handling with pause-burst substitution, the cuts
//! at a flush, and the landing of H once per generation.

// `rd!` and `wr!` (shm) take a raw pointer their callers vouch for, each call the unsafe use
// (as the shared memory's layout is): their unsafe block expands it by design
#![allow(clippy::macro_metavars_in_unsafe)]
pub mod cutlog;
pub mod engine;
pub mod iec;
pub mod landing;
pub mod log;
pub mod logfile;
pub mod notify;
pub mod page;
pub mod picprobe;
pub mod pump;
pub mod render;
pub mod resample;
pub mod route;
pub mod shm;
pub mod timeline;
pub mod trim;
