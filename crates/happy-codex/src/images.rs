//! `utils/imageInput.ts` + `utils/attachmentEvents.ts`: app image attachments -> Codex
//! `localImage` input items (cached as private files under `$HAPPY_HOME_DIR/codex-image-cache`).

use std::path::{Path, PathBuf};

use agent_runtime::queue::Attachment;
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupportedImageType {
    pub mime_type: &'static str,
    pub extension: &'static str,
}

/// `detectSupportedImageType`: PNG / JPEG / GIF / WebP by magic bytes.
pub fn detect_supported_image_type(d: &[u8]) -> Option<SupportedImageType> {
    if d.len() >= 8 && d[..8] == [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a] {
        return Some(SupportedImageType { mime_type: "image/png", extension: "png" });
    }
    if d.len() >= 3 && d[..3] == [0xff, 0xd8, 0xff] {
        return Some(SupportedImageType { mime_type: "image/jpeg", extension: "jpg" });
    }
    if d.len() >= 6 && (&d[..6] == b"GIF87a" || &d[..6] == b"GIF89a") {
        return Some(SupportedImageType { mime_type: "image/gif", extension: "gif" });
    }
    if d.len() >= 12 && &d[..4] == b"RIFF" && &d[8..12] == b"WEBP" {
        return Some(SupportedImageType { mime_type: "image/webp", extension: "webp" });
    }
    None
}

fn sanitize_cache_path_segment(v: &str) -> String {
    let t = session_mappers::js::trim(v);
    let mut s = String::new();
    let mut prev: Option<char> = None;
    for c in t.chars() {
        let class = match c {
            '/' | '\\' => Some('/'),
            '.' => Some('.'),
            _ => None,
        };
        if let Some(cl) = class {
            if prev != Some(cl) {
                s.push('_');
            }
            prev = Some(cl);
            continue;
        }
        prev = None;
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            s.push(c);
        } else {
            for _ in 0..c.len_utf16() {
                s.push('_');
            }
        }
    }
    let s = s.trim_matches('_');
    if s.is_empty() { "unknown-session".into() } else { s.to_owned() }
}

/// `resolveCodexImageCacheDir({sessionId, cacheRootDir})`.
pub fn resolve_codex_image_cache_dir(happy_home: &Path, session_id: &str, cache_root: Option<&Path>) -> PathBuf {
    let root = cache_root.map(Path::to_path_buf).unwrap_or_else(|| happy_home.join("codex-image-cache"));
    root.join(sanitize_cache_path_segment(session_id))
}

/// `PreparedCodexImageInputs`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PreparedImages {
    pub input_items: Vec<Value>,
    pub skipped: usize,
}

/// `prepareCodexImageInputItems(attachments, {sessionId, cacheRootDir})`.
pub async fn prepare_codex_image_input_items(attachments: &[Attachment], cache_dir: &Path) -> PreparedImages {
    let mut out = PreparedImages::default();
    for a in attachments {
        let Some(t) = detect_supported_image_type(&a.data) else {
            out.skipped += 1;
            continue;
        };
        match write_private(cache_dir, &format!("{}.{}", uuid::Uuid::new_v4(), t.extension), &a.data).await {
            Ok(p) => out.input_items.push(json!({ "type": "localImage", "path": p.display().to_string() })),
            Err(_) => out.skipped += 1,
        }
    }
    out
}

async fn write_private(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    tokio::fs::create_dir_all(dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await?;
    }
    let p = dir.join(name);
    let mut o = tokio::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    o.mode(0o600);
    use tokio::io::AsyncWriteExt;
    let mut f = o.open(&p).await?;
    f.write_all(data).await?;
    f.flush().await?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect() {
        assert_eq!(detect_supported_image_type(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).unwrap().extension, "png");
        assert_eq!(detect_supported_image_type(&[0xff, 0xd8, 0xff, 0]).unwrap().mime_type, "image/jpeg");
        assert_eq!(detect_supported_image_type(b"GIF89a..").unwrap().extension, "gif");
        assert_eq!(detect_supported_image_type(b"RIFF\0\0\0\0WEBPVP8 ").unwrap().extension, "webp");
        assert!(detect_supported_image_type(b"hello world!").is_none());
    }

    #[test]
    fn cache_dir() {
        let h = Path::new("/h");
        assert_eq!(resolve_codex_image_cache_dir(h, "abc", None), PathBuf::from("/h/codex-image-cache/abc"));
        assert_eq!(resolve_codex_image_cache_dir(h, "../../etc", None), PathBuf::from("/h/codex-image-cache/etc"));
        assert_eq!(resolve_codex_image_cache_dir(h, " a/b\\\\c..d é ", Some(Path::new("/r"))), PathBuf::from("/r/a_b_c_d"));
        assert_eq!(resolve_codex_image_cache_dir(h, "...", None), PathBuf::from("/h/codex-image-cache/unknown-session"));
    }

    #[tokio::test]
    async fn prepare_writes_private_files() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("c");
        let png = Attachment { data: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1], mime_type: "image/png".into(), name: "a.png".into() };
        let bad = Attachment { data: b"nope".to_vec(), mime_type: "image/png".into(), name: "b".into() };
        let r = prepare_codex_image_input_items(&[png, bad], &dir).await;
        assert_eq!((r.input_items.len(), r.skipped), (1, 1));
        let p = PathBuf::from(r.input_items[0]["path"].as_str().unwrap());
        assert!(p.extension().unwrap() == "png");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
    }
}
