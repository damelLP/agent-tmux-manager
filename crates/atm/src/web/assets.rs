//! Public, embedded files. Do not put any machine or account configuration in these files.

pub(super) fn get(path: &str) -> Option<(&'static str, &'static [u8])> {
    Some(match path {
        "/" => (
            "text/html; charset=utf-8",
            include_bytes!("assets/index.html"),
        ),
        "/app.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/app.js"),
        ),
        "/viewer.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/viewer.js"),
        ),
        "/trace.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/trace.js"),
        ),
        "/usage.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/usage.js"),
        ),
        "/app.css" => ("text/css; charset=utf-8", include_bytes!("assets/app.css")),
        "/manifest.json" => (
            "application/manifest+json",
            include_bytes!("assets/manifest.json"),
        ),
        "/icon-192.png" => ("image/png", include_bytes!("assets/icon-192.png")),
        "/icon-512.png" => ("image/png", include_bytes!("assets/icon-512.png")),
        _ => return None,
    })
}
