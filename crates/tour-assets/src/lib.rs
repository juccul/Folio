//! Embedded animated WebP clips for the onboarding tour, isolated in a
//! zero-dependency leaf crate so incremental `folio-ui` rebuilds never
//! re-embed or re-archive ~22 MB of binary assets.

pub static WRITE_DARK: &[u8] = include_bytes!("../../ui/assets/tour/write-dark.webp");
pub static WRITE_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/write-light.webp");
pub static ENCIRCLE_DARK: &[u8] = include_bytes!("../../ui/assets/tour/encircle-dark.webp");
pub static ENCIRCLE_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/encircle-light.webp");
pub static SCRATCH_DARK: &[u8] = include_bytes!("../../ui/assets/tour/scratch-dark.webp");
pub static SCRATCH_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/scratch-light.webp");
pub static SNAP_DARK: &[u8] = include_bytes!("../../ui/assets/tour/snap-dark.webp");
pub static SNAP_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/snap-light.webp");
pub static MATH_DARK: &[u8] = include_bytes!("../../ui/assets/tour/math-dark.webp");
pub static MATH_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/math-light.webp");
pub static CONVERT_DARK: &[u8] = include_bytes!("../../ui/assets/tour/convert-dark.webp");
pub static CONVERT_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/convert-light.webp");
pub static SOLVE_DARK: &[u8] = include_bytes!("../../ui/assets/tour/solve-dark.webp");
pub static SOLVE_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/solve-light.webp");
pub static SEARCH_DARK: &[u8] = include_bytes!("../../ui/assets/tour/search-dark.webp");
pub static SEARCH_LIGHT: &[u8] = include_bytes!("../../ui/assets/tour/search-light.webp");
