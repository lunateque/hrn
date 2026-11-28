//! Secondary port traits wired by the binary so `hrn-harness` and modules stay strictly
//! dependency-free (zero disk I/O, zero image crates, zero cross-module links).

use crate::error::Result;
use crate::ir::ImageAttachment;

/// Renders transcript pages into deterministic PNG images for `snapcompact` (11i) without pulling
/// image-encoding crates into `hrn-harness`.
pub trait SnapRenderer: Send + Sync {
    /// Render each formatted transcript page into a PNG [`ImageAttachment`].
    fn render_pages(&self, pages: &[String]) -> Result<Vec<ImageAttachment>>;
}
