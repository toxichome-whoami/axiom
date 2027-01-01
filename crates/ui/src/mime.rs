/*
 * MIME type resolution for embedded Web UI assets.
 * Owned by: crates/ui (mime)
 * Key deps: none
 * Invariants: Returns static MIME strings for supported asset extensions.
 */

pub fn get_mime(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if path.ends_with(".json") {
        "application/json"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".woff2") {
        "font/woff2"
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ui_mime_resolution() {
        assert_eq!(get_mime("index.html"), "text/html; charset=utf-8");
        assert_eq!(get_mime("assets/main.css"), "text/css; charset=utf-8");
        assert_eq!(
            get_mime("assets/main.js"),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(get_mime("favicon.ico"), "image/x-icon");
        assert_eq!(get_mime("logo.svg"), "image/svg+xml");
    }
}
