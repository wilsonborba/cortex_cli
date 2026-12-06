//! Local files explicitly selected for the next terminal prompt.
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_BYTES: usize = 25 * 1024 * 1024;

pub fn selected_path(input: &str) -> PathBuf {
    let input = input.trim();
    let unquoted = ['"', '\'']
        .into_iter()
        .find_map(|q| input.strip_prefix(q)?.strip_suffix(q));
    let value = unquoted
        .map(str::to_owned)
        .unwrap_or_else(|| input.replace("\\ ", " "));
    if let Some(relative) = value.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(relative);
    }
    PathBuf::from(value)
}

pub fn upload(
    api: &dyn crate::domain::services::chat::ChatApi,
    path: &Path,
) -> Result<(String, String), String> {
    let (name, mime, bytes) = read(path)?;
    let id = api
        .upload_attachment(&name, mime, bytes)
        .map_err(|error| format!("Attachment upload failed: {error}"))?;
    Ok((name, id))
}

fn read(path: &Path) -> Result<(String, &'static str, Vec<u8>), String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && name.len() <= 255 && !name.chars().any(char::is_control))
        .ok_or("Choose a file with a valid name.")?;
    let metadata = path
        .metadata()
        .map_err(|e| format!("Cannot open attachment: {e}"))?;
    if !metadata.is_file() {
        return Err("Choose a regular file.".into());
    }
    if metadata.len() > MAX_BYTES as u64 {
        return Err("Attachments must be 25 MiB or smaller.".into());
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("Cannot read attachment: {e}"))?;
    if bytes.len() > MAX_BYTES {
        return Err("Attachments must be 25 MiB or smaller.".into());
    }
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[255, 216, 255]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else if bytes.starts_with(b"%PDF-") {
        "application/pdf"
    } else if (name.to_ascii_lowercase().ends_with(".txt")
        || name.to_ascii_lowercase().ends_with(".md"))
        && !bytes.is_empty()
        && !bytes.contains(&0)
        && std::str::from_utf8(&bytes).is_ok()
    {
        "text/plain"
    } else {
        return Err("Choose a PNG, JPEG, GIF, WebP, PDF, Markdown, or text file.".into());
    };
    Ok((name.to_owned(), mime, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_and_dropped_paths_with_spaces_resolve_literally() {
        assert_eq!(selected_path("'a b.png'"), Path::new("a b.png"));
        assert_eq!(selected_path(r"a\ b.png"), Path::new("a b.png"));
    }

    #[test]
    fn recognizes_file_content_and_preserves_the_bytes() {
        let path = std::env::temp_dir().join(format!("cortex-attach-{}.png", std::process::id()));
        let bytes = b"\x89PNG\r\n\x1a\n\x00\xff";
        std::fs::write(&path, bytes).unwrap();
        let (_, mime, data) = read(&path).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(data, bytes);
        std::fs::write(&path, b"wrong type").unwrap();
        assert!(read(&path).is_err());
        std::fs::remove_file(path).unwrap();
        assert!(!super::super::slash::remote_safe("/attach /tmp/local.png"));
    }
}
