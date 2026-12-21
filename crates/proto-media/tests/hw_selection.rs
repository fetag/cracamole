//! Public-API selection-contract tests for the hardware encoder factory.
//!
//! These run against the production entry point (`preferred_video_encoder`)
//! on any host. The forced-software contract is host-independent; the
//! auto-selection outcome itself depends on whether the host has a working
//! VA-API stack, so it is asserted only through the contract (a `Some`
//! result must be a usable encoder at the requested geometry).
//!
//! NOTE: one test below mutates process environment; keep environment
//! mutations in that single test — `std::env::set_var` must not race
//! against other env-reading tests in the same binary.

use proto_media::{preferred_video_encoder, VideoEncoder};

#[test]
fn forced_software_env_pins_the_software_encoder() {
    // The documented truthy values force software even on a host that
    // could serve hardware; unset means auto-select.
    for value in ["1", "true", "yes", "on"] {
        std::env::set_var("CRACAMOLE_FORCE_SOFTWARE_VIDEO", value);
        assert!(
            preferred_video_encoder(320, 240).is_none(),
            "CRACAMOLE_FORCE_SOFTWARE_VIDEO={value} must pin the software encoder"
        );
    }
    std::env::remove_var("CRACAMOLE_FORCE_SOFTWARE_VIDEO");

    // Unset: the auto contract — either software (None) or a hardware
    // encoder whose geometry matches the request.
    if let Some(encoder) = preferred_video_encoder(320, 240) {
        assert_eq!(encoder.dimensions(), (320, 240));
    }
}

#[test]
fn encoder_trait_object_is_send_for_the_pipeline_factory() {
    fn assert_send<T: Send>() {}
    assert_send::<Box<dyn VideoEncoder>>();
}
