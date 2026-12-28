//! Rust media player — DASH playback with hardware decode.
//!
//! The crate root is declarations and the public surface only; the player
//! itself and its pipeline live in [`player`].

// The futures around the wgpu renderer nest deeper than the default 128 when
// rustc proves them `Send`; newer compilers make that an error.
#![recursion_limit = "256"]

mod abr;
mod player;
#[cfg(test)]
mod test_support;
mod av_sync;
mod capabilities;
mod crypto;
#[cfg(target_arch = "wasm32")]
mod crypto_web;
mod decoders;
mod events;
mod debug;
mod ffmpeg_log;
mod hdr_tonemap;
mod lipsync_probe;
mod manifest;
// Media Source Extensions output (browsers without WebCodecs: Tizen and webOS TVs).
pub mod mse;
mod net;
#[cfg(not(target_arch = "wasm32"))]
mod net_balance;
mod parsers;
mod present_lead;
pub mod prof;
mod renderers;
pub mod rt;
#[doc(hidden)]
pub mod shader_src;
// Wrapped ClearKey licences (docs/CLEARKEY_WRAPPED_LICENCE.md).
pub mod wrapped_licence;
mod subtitle_style;
mod time_stretch;
mod tracks;
mod utils;

// Public re-exports so downstream consumers (desktop hosts etc.) can
// implement RequestInterceptor / LicenseResolver against the player's
// canonical types — see PLAYER_INTEGRATION.md.
pub use abr::{AbrStrategy, AbrVideoProfile};
pub use capabilities::{capabilities, probe_capabilities, PlayerCapabilities};
#[cfg(target_os = "macos")]
mod macos_host;
#[cfg(target_os = "macos")]
pub use macos_host::{macos_display_hdr_types, macos_install_direct_video_layer};
/// The track tree returned by [`Player::get_tracks`]. Adaptation/representation
/// types stay reachable through its public `video`/`audio`/`text` fields — a
/// consumer reads them via inference (no need to name the inner types).
pub use manifest::ManifestPrefetch;
pub use tracks::Tracks;
pub use time_stretch::{MAX_RATE as MAX_PLAYBACK_RATE, MIN_RATE as MIN_PLAYBACK_RATE};
pub use debug::{
    DebugAbr, DebugAudio, DebugLogEntry, DebugNetwork, DebugPipeline, DebugSession, DebugSnapshot, DebugSync, DebugVideo,
};
pub use events::{
    BufferingReason, ClockPosition, Fps, PlayerErrorKind, PlayerEvent, TrackInfo, TrackKind,
};
pub use ffmpeg_log::{set_log_level, LogLevel};
pub use hdr_tonemap::HdrTonemapParams;
pub use subtitle_style::{SubtitleAnchor, SubtitleStyle};
/// Host-supplied sidecar subtitles — see
/// [`Player::add_external_subtitle_track`].
pub use parsers::sidecar::{SidecarError, SubtitleFormat};
pub use net::{
    request_error_kind, tls_client, with_context, BoxError, HttpClient, LicenseResolver,
    LinkUnavailable, NoopInterceptor, PreparedRequest, RequestError, RequestInterceptor,
    RequestKind, RetryPolicy,
};
/// Physical (device-pixel) size of the render target. A tiny owned type so the

// Re-exported so hosts can name the handle types they pass to
// `Player::new_from_raw_handle` without pinning their own raw-window-handle.
pub use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
// Additive: re-export the offscreen ring handle + a convenience alias. Offscreen
// (in-app) video reuses `VideoRenderer` with an offscreen target, so the in-app
// player is the same concrete type as the windowed desktop player.
pub use renderers::video_offscreen::OffscreenTarget;
/// The stock sinks + the sink traits, so a host can wrap them (see
/// [`Player::with_sinks`]): a decorator that forwards to the real renderer
/// while observing every frame / sample is how the conformance harness
/// measures lip-sync independently of the engine clock.
pub use renderers::{audio::AudioRenderer, video::VideoRenderer, AudioPassthrough, AudioSink, VideoSink};
pub use decoders::DecodedVideoFrame;
pub use parsers::vtt::VttCue;
/// ASS/SSA scripts: what [`VttCue::ass`] links to, and what
/// [`Player::add_external_subtitle_track`] parses `.ass` files into.
pub use parsers::ass;
/// The ASS renderer itself, for a shell that runs it somewhere else (the
/// browser's render worker): the same code the overlay runs, and the frames
/// it hands back.
pub mod ass_render {
    pub use crate::renderers::subtitle::ass::{composite, frame_for, layers, AssRenderer, Composite, Frame, Layers, LAYER_VERTEX_FLOATS};
    pub use crate::renderers::subtitle::{AssOffload, AssRendered, AssRequest};
}
/// A font a manifest text track asks for (DVB font download descriptor).
pub use manifest::FontDownload;

/// Types defined by the player module itself, re-exported so the public
/// surface is unchanged by where they live.
pub use player::{
    BufferConfig, ConformanceSummary, ExternalSubtitleOptions, OffscreenPlayer, PhysicalSize, Player,
};
