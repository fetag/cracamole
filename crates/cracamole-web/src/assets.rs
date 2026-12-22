//! Static front-end files compiled into the binary.
//!
//! One table instead of one route per file. `every_web_file_is_served` fails when a file is added
//! under `web/` without being listed here.

use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Write, sync::OnceLock};

pub struct Asset {
    /// Path below `/assets/`.
    pub path: &'static str,
    pub mime: &'static str,
    pub body: &'static [u8],
}

impl Asset {
    pub fn etag(&self) -> &str {
        static ETAGS: OnceLock<BTreeMap<&'static str, String>> = OnceLock::new();
        &ETAGS.get_or_init(|| {
            ASSETS
                .iter()
                .map(|asset| {
                    let mut tag = String::with_capacity(66);
                    tag.push('"');
                    for byte in Sha256::digest(asset.body) {
                        write!(tag, "{byte:02x}").expect("writing to String cannot fail");
                    }
                    tag.push('"');
                    (asset.path, tag)
                })
                .collect()
        })[self.path]
    }
}

macro_rules! asset {
    ($path:literal, $mime:expr, $file:literal) => {
        Asset {
            path: $path,
            mime: $mime,
            body: include_bytes!(concat!("../../../web/", $file)),
        }
    };
}

pub const INDEX: &[u8] = include_bytes!("../../../web/index.html");

/// 所有內嵌資產的版本，路徑及內容任一變更都會產生新網址。
pub fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let mut digest = Sha256::new();
        for asset in ASSETS {
            digest.update((asset.path.len() as u64).to_be_bytes());
            digest.update(asset.path.as_bytes());
            digest.update((asset.body.len() as u64).to_be_bytes());
            digest.update(asset.body);
        }
        let mut value = String::with_capacity(64);
        for byte in digest.finalize() {
            write!(value, "{byte:02x}").expect("writing to String cannot fail");
        }
        value
    })
}

pub fn index() -> &'static str {
    static INDEX_WITH_VERSION: OnceLock<String> = OnceLock::new();
    INDEX_WITH_VERSION.get_or_init(|| {
        std::str::from_utf8(INDEX)
            .expect("embedded index must be UTF-8")
            .replace("/assets/", &format!("/assets/{}/", version()))
    })
}

const CSS: &str = "text/css; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const PNG: &str = "image/png";
const TEXT: &str = "text/plain; charset=utf-8";

pub static ASSETS: &[Asset] = &[
    asset!("favicon.png", PNG, "favicon.png"),
    asset!("logo-emblem.png", PNG, "logo-emblem.png"),
    asset!("logo-with-text.png", PNG, "logo-with-text.png"),
    asset!("css/tokens.css", CSS, "css/tokens.css"),
    asset!("css/base.css", CSS, "css/base.css"),
    asset!("css/layout.css", CSS, "css/layout.css"),
    asset!(
        "css/components/button.css",
        CSS,
        "css/components/button.css"
    ),
    asset!("css/components/form.css", CSS, "css/components/form.css"),
    asset!("css/components/badge.css", CSS, "css/components/badge.css"),
    asset!("css/components/card.css", CSS, "css/components/card.css"),
    asset!(
        "css/components/dialog.css",
        CSS,
        "css/components/dialog.css"
    ),
    asset!(
        "css/components/overlay.css",
        CSS,
        "css/components/overlay.css"
    ),
    asset!("css/components/toast.css", CSS, "css/components/toast.css"),
    asset!(
        "css/components/keybar.css",
        CSS,
        "css/components/keybar.css"
    ),
    asset!(
        "css/components/banner.css",
        CSS,
        "css/components/banner.css"
    ),
    asset!("js/main.js", JS, "js/main.js"),
    asset!("js/api.js", JS, "js/api.js"),
    asset!("js/state.js", JS, "js/state.js"),
    asset!("js/util/dom.js", JS, "js/util/dom.js"),
    asset!("js/util/format.js", JS, "js/util/format.js"),
    asset!("js/util/encodings.js", JS, "js/util/encodings.js"),
    asset!("js/util/protocols.js", JS, "js/util/protocols.js"),
    asset!("js/util/theme.js", JS, "js/util/theme.js"),
    asset!("js/ui/toast.js", JS, "js/ui/toast.js"),
    asset!("js/ui/dialog.js", JS, "js/ui/dialog.js"),
    asset!("js/session/guac.js", JS, "js/session/guac.js"),
    asset!("js/session/tunnel.js", JS, "js/session/tunnel.js"),
    asset!("js/session/webrtc.js", JS, "js/session/webrtc.js"),
    asset!("js/session/webrtc-gate.js", JS, "js/session/webrtc-gate.js"),
    asset!("js/session/display-fit.js", JS, "js/session/display-fit.js"),
    asset!(
        "js/session/transport-scale.js",
        JS,
        "js/session/transport-scale.js"
    ),
    asset!(
        "js/session/pointer-mapping.js",
        JS,
        "js/session/pointer-mapping.js"
    ),
    asset!("js/session/video-view.js", JS, "js/session/video-view.js"),
    asset!("js/session/text.js", JS, "js/session/text.js"),
    asset!("js/session/keys.js", JS, "js/session/keys.js"),
    asset!("js/session/reasons.js", JS, "js/session/reasons.js"),
    asset!("js/views/drawer.js", JS, "js/views/drawer.js"),
    asset!("js/views/login.js", JS, "js/views/login.js"),
    asset!("js/views/library.js", JS, "js/views/library.js"),
    asset!("js/views/portable.js", JS, "js/views/portable.js"),
    asset!("js/views/editor.js", JS, "js/views/editor.js"),
    asset!(
        "js/views/editor-identity.js",
        JS,
        "js/views/editor-identity.js"
    ),
    asset!("js/views/options.js", JS, "js/views/options.js"),
    asset!(
        "js/views/option-sections.js",
        JS,
        "js/views/option-sections.js"
    ),
    asset!("js/views/stage.js", JS, "js/views/stage.js"),
    asset!("js/views/trust.js", JS, "js/views/trust.js"),
    asset!("js/views/logs.js", JS, "js/views/logs.js"),
    asset!("vendor/guacamole.js", JS, "vendor/guacamole.js"),
    asset!("NOTICE", TEXT, "vendor/NOTICE"),
    asset!("LICENSE", TEXT, "vendor/LICENSE"),
];

pub fn find(path: &str) -> Option<&'static Asset> {
    ASSETS.iter().find(|asset| asset.path == path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    #[test]
    fn every_web_file_is_served() {
        let web = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
        let mut found = vec![];
        files(&web, &mut found);
        let ignored = ["index.html", "GUIDELINES.md", "vendor/README.md"];
        let mut missing = vec![];
        for file in found {
            let relative = file
                .strip_prefix(&web)
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            if ignored.contains(&relative.as_str()) {
                continue;
            }
            // NOTICE and LICENSE are served from the vendor directory at the top level.
            let served = relative
                .strip_prefix("vendor/")
                .filter(|name| matches!(*name, "NOTICE" | "LICENSE"))
                .unwrap_or(&relative);
            if find(served).is_none() {
                missing.push(relative);
            }
        }
        assert!(
            missing.is_empty(),
            "web files not in the asset table: {missing:?}"
        );
    }

    #[test]
    fn mime_types_match_extensions() {
        for asset in ASSETS {
            let expected = match asset.path.rsplit('.').next() {
                Some("css") => "text/css",
                Some("js") => "text/javascript",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                _ => "text/plain",
            };
            assert!(asset.mime.starts_with(expected), "{}", asset.path);
        }
    }

    #[test]
    fn rdp_editor_defaults_security_to_nla() {
        let html = std::str::from_utf8(INDEX).expect("index.html must be UTF-8");
        let select_start = html
            .find("id=\"f-security\"")
            .expect("RDP security <select> must exist in index.html");
        let select_end = html[select_start..]
            .find("</select>")
            .expect("RDP security <select> must be closed");
        let select = &html[select_start..select_start + select_end];
        let first_option = select
            .split("<option ")
            .nth(1)
            .expect("RDP security <select> must have options");
        assert!(
            first_option.starts_with("value=\"nla\""),
            "first RDP security option must be nla, got: {first_option}"
        );
        assert!(
            !select.contains("selected"),
            "no non-default RDP security option should override nla: {select}"
        );

        let editor = std::str::from_utf8(find("js/views/editor.js").unwrap().body)
            .expect("editor.js must be UTF-8");
        assert!(
            editor.contains("f.elements.security.value = params.security || 'nla';"),
            "editor.js must default unset RDP security mode to 'nla'"
        );
        assert!(
            !editor.contains("params.security || 'any'"),
            "editor.js must not fall back to 'any' for RDP security mode"
        );
    }
}
