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
    // Encode before writing. What lands on disk is the *re-encoded* PNG, not the
    // bytes the client sent: a JPEG or WebP payload, or a PNG the encoder
    // rewrites (palette expansion, different filter strategy), can come out
    // larger than its input. The cap therefore has to be checked against the
    // stored file, or an attachment is saved and then refused on read-back by
    // `media_pipeline::MediaLimits::max_image_bytes` — the paste vanishes from
    // the message, which is exactly what the cap was added to prevent.
    let encoded = encode_attachment_png(&image, MAX_ATTACHMENT_BYTES)?;
    std::fs::write(&destination, &encoded)
        .map_err(|error| anyhow::anyhow!("failed to write attachment: {error}"))?;
    Ok(serde_json::json!({
        "path": relative.display().to_string(),
        // The stored size, not the input size: this is what the media pipeline
        // and `/usage`-style callers read back.
        "bytes": encoded.len(),
    }))
}

/// Re-encode a decoded image as PNG and enforce `max_bytes` on the *result*.
///
/// Split out so the ceiling can be tested at a small size: a test image cannot
/// be 20 MiB, and the check that matters is that the limit applies to the
/// stored encoding rather than to the client's bytes.
fn encode_attachment_png(image: &image::DynamicImage, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let mut encoded: Vec<u8> = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut encoded),
            image::ImageFormat::Png,
        )
        .map_err(|error| anyhow::anyhow!("failed to encode attachment: {error}"))?;
    if encoded.len() > max_bytes {
        anyhow::bail!(
            "attachment is {} bytes after PNG encoding, over the {} MiB limit",
            encoded.len(),
            max_bytes / (1024 * 1024)
        );
    }
    Ok(encoded)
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

    /// An oversized payload is rejected on its encoded length, **before**
    /// decoding: decoding is what allocates, so capping only the output bounded
    /// nothing.
    ///
    /// The old fixture was `"A".repeat(...)`, which *is* valid base64 (and
    /// decodes to zero bytes) — so removing the pre-decode check still ended at
    /// the post-decode cap with the same message and the test passed either
    /// way. This one is not valid base64, so the two paths give different
    /// errors: the size check must win.
    #[test]
    fn an_oversized_payload_is_refused_before_decoding() {
        let dir = std::env::temp_dir().join(format!("kkagent-attach-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Over-long *and* undecodable: `!` is not a base64 character.
        let huge = "!".repeat(MAX_ATTACHMENT_BASE64_LEN + 4);
        let error =
            save_workspace_attachment(&dir, &huge).expect_err("an oversized payload is refused");
        let text = error.to_string();
        assert!(
            text.contains("input limit"),
            "the size cap must reject before decoding: {text}"
        );
        assert!(
            !text.contains("not valid base64"),
            "the decoder must never be reached: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cap must apply to the PNG that lands on disk, not to the bytes the
    /// client sent. A JPEG/WebP payload, or a PNG the encoder rewrites, can grow
    /// on the way out; checking the input size let such an attachment be stored
    /// and then refused on read-back by `media_pipeline`, so the paste vanished
    /// from the message — the failure this cap exists to prevent.
    #[test]
    fn the_size_cap_applies_to_the_stored_encoding() {
        let dir = std::env::temp_dir().join(format!("kkagent-attach-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // A JPEG input: the stored file is a re-encoded PNG and is larger, so
        // the reported `bytes` must describe the file, not the payload.
        let mut jpeg: Vec<u8> = Vec::new();
        let source = image::RgbImage::from_pixel(64, 64, image::Rgb([255, 0, 0]));
        image::DynamicImage::ImageRgb8(source)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let reply = save_workspace_attachment(
            &dir,
            &base64::engine::general_purpose::STANDARD.encode(&jpeg),
        )
        .expect("saved");
        let path = dir.join(reply["path"].as_str().unwrap());
        let stored = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            reply["bytes"].as_u64().unwrap(),
            stored,
            "the reply must report the stored file's size"
        );
        assert_ne!(
            stored as usize,
            jpeg.len(),
            "precondition: re-encoding grew the payload"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same check, with the ceiling small enough to hit: an image whose
    /// input bytes fit but whose PNG encoding does not must be refused, and no
    /// file may be left behind.
    #[test]
    fn an_encoding_over_the_ceiling_is_refused() {
        let source = image::RgbImage::from_fn(128, 128, |x, y| {
            image::Rgb([(x * 7 % 256) as u8, (y * 13 % 256) as u8, (x + y) as u8])
        });
        let image = image::DynamicImage::ImageRgb8(source);
        let png = encode_attachment_png(&image, MAX_ATTACHMENT_BYTES).expect("fits easily");
        // One byte under: the encoded image no longer fits. (`is_err` avoids
        // printing the whole PNG on failure.)
        let over = encode_attachment_png(&image, png.len() - 1);
        let error = match over {
            Ok(_) => panic!("the ceiling must apply to the encoded size"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("after PNG encoding"), "{error}");
    }

    /// The stored cap must match what the media pipeline accepts on read-back,
    /// or an attachment can be saved and then never attach to a message.
    ///
    /// The old assertion compared the constant with the same literal written
    /// out again — it could not fail when the two drifted. This one reads the
    /// pipeline's own default from its source, so a change on either side is
    /// caught.
    #[test]
    fn the_attachment_cap_matches_the_media_pipeline() {
        // `MediaLimits::default().max_image_bytes` lives in `kkagent-core`,
        // which this crate cannot depend on. Its default value is written in
        // `media_pipeline.rs` as a literal `20 * 1024 * 1024` expression; the
        // file is checked in beside this crate, so the two can be compared.
        const PIPELINE: &str = include_str!("../../kkagent-core/src/media_pipeline.rs");
        assert!(
            PIPELINE.contains("max_image_bytes")
                && PIPELINE.contains(&format!(
                    "{} * 1024 * 1024",
                    MAX_ATTACHMENT_BYTES / (1024 * 1024)
                )),
            "the media pipeline's image cap must agree with MAX_ATTACHMENT_BYTES \
             ({MAX_ATTACHMENT_BYTES} bytes)"
        );
    }
}
