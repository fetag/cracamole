//! RDP protocol plugin (IronRDP client engine, Guacamole display output).

#![forbid(unsafe_code)]

mod args;
mod clipboard;
mod connect;
mod image;
pub mod keymap;
mod session;
pub mod settings;

pub use args::ARGS;
pub use connect::{fingerprint, probe_certificate, CertInfo};
pub use settings::{normalize_fingerprint, CertPin, RdpSettings, Security};

/// Test-only seam (feature `test-util`): overrides the video encoder
/// factory the RDP session wires into every H.264 pipeline, so the
/// cancellation regression test can drive the media path with a
/// deliberately delayed encoder. **Not compiled into production builds**
/// (the feature is never enabled there); production always uses
/// `proto_media::preferred_video_encoder` (hardware auto-select with
/// bounded software fallback).
#[cfg(feature = "test-util")]
pub mod video_factory_test {
    use std::sync::OnceLock;

    type Factory = fn(u32, u32) -> Option<Box<dyn proto_media::VideoEncoder>>;

    static OVERRIDE: OnceLock<Factory> = OnceLock::new();

    /// Installs the process-wide override. The first call wins; later
    /// calls are ignored. Intended for dedicated test binaries only (the
    /// override is process-global).
    pub fn set(factory: Factory) {
        let _ = OVERRIDE.set(factory);
    }

    pub(crate) fn get() -> Factory {
        OVERRIDE
            .get()
            .copied()
            .unwrap_or(proto_media::preferred_video_encoder)
    }
}

use guac_session::{
    BoxFuture, IdentityKind, Params, ProtocolInfo, ProtocolPlugin, SessionCtx, SessionError, Status,
};

pub struct RdpPlugin;

impl ProtocolPlugin for RdpPlugin {
    fn name(&self) -> &'static str {
        "rdp"
    }

    fn arg_names(&self) -> &'static [&'static str] {
        ARGS
    }

    fn info(&self) -> ProtocolInfo {
        ProtocolInfo {
            label: "RDP",
            default_port: 3389,
            identity: IdentityKind::Certificate,
        }
    }

    fn run(&self, ctx: SessionCtx, params: Params) -> BoxFuture<Result<(), SessionError>> {
        Box::pin(async move {
            let settings = RdpSettings::from_params(&params).ok_or_else(|| {
                SessionError::plugin(Status::ClientBadRequest, "No hostname provided.")
            })?;
            for w in &settings.warnings {
                tracing::warn!("{w}");
            }
            session::run_rdp(ctx, settings).await
        })
    }
}
