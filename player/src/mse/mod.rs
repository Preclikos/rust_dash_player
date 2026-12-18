//! Media Source Extensions output: the engine downloads, resolves links,
//! fetches licences, decrypts and picks representations as everywhere else,
//! and hands clear fMP4 to a `<video>` element that decodes, presents and
//! keeps audio and video in sync itself.
//!
//! For browsers without WebCodecs / WebGPU / AudioWorklet — Samsung Tizen TVs
//! (Chromium 56-76) are the target. Keys never leave the engine: samples are
//! decrypted here and the protection boxes renamed away ([`fmp4`]) before the
//! browser sees a byte.

pub mod fmp4;

#[cfg(target_arch = "wasm32")]
mod engine;
#[cfg(target_arch = "wasm32")]
mod subs;
#[cfg(target_arch = "wasm32")]
pub use engine::{census_json, MseEvent, MseOptions, MsePlayer};
