//! Workspace attachment storage.
//!
//! Pasting an image used to have the TUI write `<workspace>/.kkagent/attachments/<uuid>.png`
//! itself: a client-side write into the workspace that bypassed the server's
//! path checks and, in `--connect` / SSH mode, landed on the client machine —
//! where the agent could not read it.
//!
//! Reading the clipboard is inherently local to the person pasting, so the
//! client still reads the bytes. Decoding, size/format validation and the
//! destination are the server's decision, under the same guards the file tools
//! use.

use std::path::{Path, PathBuf};

use base64::Engine as _;

/// Cap on one pasted image, matching the client-side limit the TUI enforced.
///
/// It also matches what the media pipeline will accept when the attachment is
/// later read back into a message
/// (`kkagent_core::media_pipeline::MediaLimits::max_image_bytes`). A larger cap
/// here meant an attachment could be stored but never attached: the paste simply
/// vanished from the message.
pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

/// Longest base64 string that can still decode to `MAX_ATTACHMENT_BYTES`.
///
/// Checked *before* decoding: a client can send an arbitrarily long payload, and
/// decoding it first allocated several times the cap before anything rejected
/// it.
const MAX_ATTACHMENT_BASE64_LEN: usize = MAX_ATTACHMENT_BYTES.div_ceil(3) * 4;

/// Largest accepted image edge, in pixels, and the decode allocation ceiling.
///
/// `image::load_from_memory` otherwise uses only the 512 MiB default allocation
/// cap, so a small file that decompresses to a huge bitmap was accepted.
const MAX_ATTACHMENT_WIDTH: u32 = 16_384;
const MAX_ATTACHMENT_HEIGHT: u32 = 16_384;
const MAX_ATTACHMENT_DECODE_ALLOC: u64 = 192 * 1024 * 1024;

/// Workspace-relative directory attachments are stored in.
pub const ATTACHMENTS_DIR: &str = ".kkagent/attachments";

/// Decode a base64 PNG, validate it, and write it under the workspace.
///
/// Returns `{ path, bytes }` where `path` is relative to the workspace (the
/// form the composer's `@` mention and the media pipeline expect).
pub fn save_workspace_attachment(
    workspace: &Path,
    base64_png: &str,
) -> anyhow::Result<serde_json::Value> {
    let workspace = std::fs::canonicalize(workspace).map_err(|error| {
        anyhow::anyhow!("cannot resolve workspace {}: {error}", workspace.display())
    })?;
    let trimmed = base64_png.trim();
    // Reject on the encoded length first: decoding is what allocates, so the cap
    // has to bound the work, not just the output.
    if trimmed.len() > MAX_ATTACHMENT_BASE64_LEN {
        anyhow::bail!(
            "attachment exceeds the {} MiB input limit",
            MAX_ATTACHMENT_BYTES / (1024 * 1024)
        );
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|error| anyhow::anyhow!("attachment is not valid base64: {error}"))?;
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        anyhow::bail!(
            "attachment exceeds the {} MiB input limit",
            MAX_ATTACHMENT_BYTES / (1024 * 1024)
        );
    }
    // Decode before writing: a clipboard payload that is not an image must not
    // leave a stray file in the workspace. Explicit limits keep a tiny file that
    // decompresses to a giant bitmap from being decoded at all.
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|error| anyhow::anyhow!("attachment is not a supported image: {error}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ATTACHMENT_WIDTH);
    limits.max_image_height = Some(MAX_ATTACHMENT_HEIGHT);
    limits.max_alloc = Some(MAX_ATTACHMENT_DECODE_ALLOC);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| anyhow::anyhow!("attachment is not a supported image: {error}"))?;

    let relative = PathBuf::from(ATTACHMENTS_DIR).join(format!("{}.png", uuid::Uuid::new_v4()));
    let destination = workspace.join(&relative);
    // The destination is built from a UUID and a constant directory, but check
    // it anyway: this is the one place a client-supplied write reaches the
    // workspace, so it goes through the same confinement test as a file write.
    if !crate::path_policy::is_within_directory(&workspace, &destination) {
        anyhow::bail!(
            "attachment destination escapes the workspace: {}",
            destination.display()
        );
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    image
        .save_with_format(&destination, image::ImageFormat::Png)
        .map_err(|error| anyhow::anyhow!("failed to write attachment: {error}"))?;
    Ok(serde_json::json!({
        "path": relative.display().to_string(),
        "bytes": bytes.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_base64() -> String {
        // 1x1 red PNG.
        let bytes: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn saves_a_png_under_the_workspace_attachments_dir() {
        let dir = std::env::temp_dir().join(format!("kkagent-attach-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let reply = save_workspace_attachment(&dir, &png_base64()).expect("saved");
        let path = reply["path"].as_str().unwrap();
        assert!(
            path.starts_with(".kkagent/attachments/") && path.ends_with(".png"),
            "{path}"
        );
        assert!(dir.join(path).is_file(), "the file is in the workspace");
        assert!(reply["bytes"].as_u64().unwrap() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_payloads_that_are_not_images_without_leaving_files() {
        let dir = std::env::temp_dir().join(format!("kkagent-attach-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Not base64 at all.
        assert!(save_workspace_attachment(&dir, "not base64 !!").is_err());
        // Valid base64, but not an image.
        let text = base64::engine::general_purpose::STANDARD.encode(b"hello, not a png");
        let error = save_workspace_attachment(&dir, &text).unwrap_err();
        assert!(
            error.to_string().contains("not a supported image"),
            "{error}"
        );
        assert!(
            !dir.join(ATTACHMENTS_DIR).exists(),
            "a rejected payload must not leave a directory or file behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An oversized payload is rejected on its encoded length, before decoding:
    /// decoding is what allocates, so capping only the output bounded nothing.
    #[test]
    fn an_oversized_payload_is_refused_before_decoding() {
        let dir = std::env::temp_dir().join(format!("kkagent-attach-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Longer than any acceptable base64 string, and not even valid base64 —
        // the size check must fire first, not the decoder.
        let huge = "A".repeat(MAX_ATTACHMENT_BASE64_LEN + 4);
        let error = save_workspace_attachment(&dir, &huge).unwrap_err();
        assert!(
            error.to_string().contains("input limit"),
            "the size cap must reject before decoding: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The stored cap must match what the media pipeline accepts on read-back,
    /// or an attachment can be saved and then never attach to a message.
    #[test]
    fn the_attachment_cap_matches_the_media_pipeline() {
        // `kkagent_core::media_pipeline::MediaLimits::default().max_image_bytes`
        // — this crate cannot depend on core, so the number is pinned here.
        assert_eq!(MAX_ATTACHMENT_BYTES, 20 * 1024 * 1024);
    }
}
