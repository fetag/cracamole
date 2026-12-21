//! Startup configuration parsed from the environment (once per process, in
//! the web binary's `main`).
//!
//! The server-side WebRTC switch and its optional TURN relay live here so the
//! web layer can hold them in [`crate::WebConfig`], hand the TURN credentials
//! to the signaling endpoint, and pin the parsing down in unit tests without
//! touching the process environment.

/// The server-side WebRTC switch and its optional TURN relay configuration.
///
/// `CRACAMOLE_WEBRTC` defaults to enabled; only an explicit `0` disables it.
/// When disabled the web layer tells the browser not to attempt the H.264
/// WebRTC media path at all — sessions run on the classic JPEG/PNG display
/// path — and the tunnel and signaling endpoints ignore WebRTC requests
/// (double insurance against a stale client that still sends `?webrtc=1`).
pub struct WebRtcConfig {
    /// Whether the H.264 WebRTC media path is enabled (`CRACAMOLE_WEBRTC`).
    pub enabled: bool,
    /// The TURN relay for ICE (`CRACAMOLE_TURN_URL` plus
    /// `CRACAMOLE_TURN_USER` and `CRACAMOLE_TURN_CRED`); `None` means the
    /// session gathers host candidates only (loopback/LAN).
    pub turn: Option<TurnConfig>,
}

/// TURN relay credentials for ICE.
///
/// The credential is a secret: it is only handed to webrtc-rs' ICE
/// configuration — never logged, never embedded in a URL, never stored on
/// disk. That is also why this type deliberately does not derive `Debug`.
#[derive(Clone)]
pub struct TurnConfig {
    /// The TURN URLs (`turn:`/`turns:` schemes); at least one.
    pub urls: Vec<String>,
    /// The TURN username (required whenever `urls` is set).
    pub username: String,
    /// The TURN credential (required whenever `urls` is set).
    pub credential: String,
}

impl WebRtcConfig {
    /// Reads the four environment variables once at startup.
    ///
    /// # Errors
    ///
    /// Returns `Err` when `CRACAMOLE_TURN_URL` is set but the credential pair
    /// is incomplete, or when a URL lacks the `turn:`/`turns:` scheme. A
    /// half-configured TURN can never work — webrtc-rs rejects empty TURN
    /// credentials during gathering — so failing the startup names the exact
    /// variables to fix instead of letting every session die in ICE.
    pub fn from_env() -> Result<Self, String> {
        Self::parse(
            std::env::var("CRACAMOLE_WEBRTC").ok(),
            std::env::var("CRACAMOLE_TURN_URL").ok(),
            std::env::var("CRACAMOLE_TURN_USER").ok(),
            std::env::var("CRACAMOLE_TURN_CRED").ok(),
        )
    }

    fn parse(
        webrtc: Option<String>,
        turn_url: Option<String>,
        turn_user: Option<String>,
        turn_cred: Option<String>,
    ) -> Result<Self, String> {
        // Enabled by default; only an explicit "0" turns the media path off.
        let enabled = webrtc.is_none_or(|value| value.trim() != "0");
        let urls: Vec<String> = turn_url
            .unwrap_or_default()
            .split(',')
            .map(|url| url.trim().to_owned())
            .filter(|url| !url.is_empty())
            .collect();
        if urls.is_empty() {
            // No TURN configured (empty or unset). Credentials without a
            // TURN URL are a typo, not a failure: warn and continue without
            // TURN — the stray values never reach a session.
            if turn_user.is_some() || turn_cred.is_some() {
                tracing::warn!(
                    "CRACAMOLE_TURN_USER/CRACAMOLE_TURN_CRED set without \
                     CRACAMOLE_TURN_URL; TURN disabled"
                );
            }
            return Ok(Self {
                enabled,
                turn: None,
            });
        }
        let username = turn_user.unwrap_or_default().trim().to_owned();
        let credential = turn_cred.unwrap_or_default().trim().to_owned();
        if username.is_empty() || credential.is_empty() {
            return Err(
                "CRACAMOLE_TURN_URL is set but CRACAMOLE_TURN_USER/CRACAMOLE_TURN_CRED is \
                 missing; a TURN relay requires both (or unset CRACAMOLE_TURN_URL)"
                    .to_string(),
            );
        }
        for url in &urls {
            let lower = url.to_ascii_lowercase();
            if !lower.starts_with("turn:") && !lower.starts_with("turns:") {
                return Err(format!(
                    "CRACAMOLE_TURN_URL entry {url:?} does not start with turn: or turns:"
                ));
            }
        }
        Ok(Self {
            enabled,
            turn: Some(TurnConfig {
                urls,
                username,
                credential,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_enabled_without_turn() {
        let config = WebRtcConfig::parse(None, None, None, None).unwrap();
        assert!(config.enabled, "unset CRACAMOLE_WEBRTC must stay enabled");
        assert!(config.turn.is_none());
    }

    #[test]
    fn only_an_explicit_zero_disables_webrtc() {
        let parse = |webrtc: Option<&str>| {
            WebRtcConfig::parse(webrtc.map(str::to_owned), None, None, None).unwrap()
        };
        assert!(!parse(Some("0")).enabled);
        assert!(!parse(Some(" 0 ")).enabled, "padded zero still disables");
        assert!(parse(Some("1")).enabled);
        assert!(parse(Some("")).enabled, "empty value keeps the default");
        assert!(
            parse(Some("yes")).enabled,
            "unknown value keeps the default"
        );
        assert!(parse(None).enabled);
    }

    #[test]
    fn turn_urls_are_split_and_trimmed() {
        let config = WebRtcConfig::parse(
            None,
            Some(" turn:a:3478?transport=udp , turns:b:5349 , ".to_owned()),
            Some(" relay-user ".to_owned()),
            Some(" relay-cred ".to_owned()),
        )
        .unwrap();
        let turn = config.turn.expect("TURN configured");
        assert_eq!(turn.urls, ["turn:a:3478?transport=udp", "turns:b:5349"]);
        assert_eq!(turn.username, "relay-user");
        assert_eq!(turn.credential, "relay-cred");
        assert!(config.enabled);
    }

    #[test]
    fn turn_url_without_credentials_is_a_startup_error() {
        let url = Some("turn:a:3478".to_owned());
        assert!(WebRtcConfig::parse(None, url.clone(), None, Some("c".into())).is_err());
        assert!(WebRtcConfig::parse(None, url.clone(), Some("u".into()), None).is_err());
        assert!(WebRtcConfig::parse(None, url.clone(), None, None).is_err());
        assert!(
            WebRtcConfig::parse(None, url, Some(" ".into()), Some("\t".into())).is_err(),
            "whitespace-only credentials count as missing"
        );
    }

    #[test]
    fn turn_url_without_turn_scheme_is_a_startup_error() {
        let user = Some("u".to_owned());
        let cred = Some("c".to_owned());
        assert!(
            WebRtcConfig::parse(None, Some("stun:a:3478".into()), user.clone(), cred.clone())
                .is_err(),
            "this variable is for TURN; a bare STUN URL is a misconfiguration"
        );
        assert!(
            WebRtcConfig::parse(None, Some("a:3478".into()), user.clone(), cred.clone()).is_err()
        );
        assert!(
            WebRtcConfig::parse(None, Some("TURN:a:3478".into()), user, cred).is_ok(),
            "the scheme comparison is case-insensitive"
        );
    }

    #[test]
    fn empty_turn_url_list_is_no_turn() {
        for raw in ["", "   ", ",,", " , "] {
            let config = WebRtcConfig::parse(None, Some(raw.to_owned()), None, None).unwrap();
            assert!(config.turn.is_none(), "{raw:?} must mean no TURN");
        }
    }

    #[test]
    fn stray_credentials_without_a_url_are_ignored() {
        let config = WebRtcConfig::parse(None, None, Some("u".into()), Some("c".into())).unwrap();
        assert!(
            config.turn.is_none(),
            "credentials without a TURN URL never reach a session"
        );
    }
}
