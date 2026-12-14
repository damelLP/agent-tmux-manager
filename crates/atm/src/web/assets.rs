//! Public, embedded files. Do not put any machine or account configuration in these files.

pub(super) const KATEX: &str = "/katex-0.19.1/";

pub(super) fn get(path: &str) -> Option<(&'static str, &'static [u8])> {
    if let Some(path) = path.strip_prefix(KATEX) {
        return katex(path);
    }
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
        "/update.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/update.js"),
        ),
        "/push.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/push.js"),
        ),
        "/sw.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/sw.js"),
        ),
        "/math.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("assets/math.js"),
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

fn katex(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "katex.min.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("assets/katex/katex.min.js"),
        )),
        "katex.min.css" => Some((
            "text/css; charset=utf-8",
            include_bytes!("assets/katex/katex.min.css"),
        )),
        _ => font(path.strip_prefix("fonts/")?).map(|body| ("font/woff2", body)),
    }
}

fn font(name: &str) -> Option<&'static [u8]> {
    // Only files embedded here can be served. No request path is read from disk.
    macro_rules! fonts {
        ($($name:literal),+ $(,)?) => {
            match name {
                $(concat!($name, ".woff2") => Some(include_bytes!(concat!("assets/katex/fonts/", $name, ".woff2"))),)+
                _ => None,
            }
        };
    }
    fonts!(
        "KaTeX_AMS-Regular",
        "KaTeX_Caligraphic-Bold",
        "KaTeX_Caligraphic-Regular",
        "KaTeX_Fraktur-Bold",
        "KaTeX_Fraktur-Regular",
        "KaTeX_Main-BoldItalic",
        "KaTeX_Main-Bold",
        "KaTeX_Main-Italic",
        "KaTeX_Main-Regular",
        "KaTeX_Math-BoldItalic",
        "KaTeX_Math-Italic",
        "KaTeX_SansSerif-Bold",
        "KaTeX_SansSerif-Italic",
        "KaTeX_SansSerif-Regular",
        "KaTeX_Script-Regular",
        "KaTeX_Size1-Regular",
        "KaTeX_Size2-Regular",
        "KaTeX_Size3-Regular",
        "KaTeX_Size4-Regular",
        "KaTeX_Typewriter-Regular",
    )
}
