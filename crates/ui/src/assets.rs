/*
 * Embedded Web UI asset bundle definition.
 * Owned by: crates/ui (assets)
 * Key deps: rust-embed
 * Invariants: Embeds compiled SPA files from ui/dist.
 */

use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../ui/dist/"]
pub struct Assets;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_index_html_exists() {
        let asset = Assets::get("index.html");
        assert!(
            asset.is_some(),
            "Embedded ui/dist/index.html must be present in the binary"
        );
    }
}
