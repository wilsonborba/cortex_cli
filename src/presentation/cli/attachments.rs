//! Local files explicitly selected for the next terminal prompt.
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_ATTACHMENTS: usize = 10;

const TEXT_EXTENSIONS: &[(&str, &str)] = &[
    (".txt", "text/plain"),
    (".md", "text/markdown"),
    (".csv", "text/csv"),
    (".tsv", "text/tab-separated-values"),
    (".json", "application/json"),
    (".jsonl", "application/json"),
    (".yaml", "application/yaml"),
    (".yml", "application/yaml"),
    (".toml", "application/toml"),
    (".xml", "application/xml"),
    (".html", "text/html"),
    (".htm", "text/html"),
    (".css", "text/css"),
    (".js", "text/javascript"),
    (".ts", "text/typescript"),
    (".py", "text/x-python"),
    (".rs", "text/x-rust"),
    (".dart", "text/x-dart"),
    (".go", "text/x-go"),
    (".java", "text/x-java"),
    (".c", "text/x-c"),
    (".cpp", "text/x-c++"),
    (".h", "text/x-c"),
    (".sh", "text/x-shellscript"),
    (".sql", "application/sql"),
    (".log", "text/plain"),
];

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
    let lower = name.to_ascii_lowercase();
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
    } else if lower.ends_with(".docx") && bytes.starts_with(b"PK\x03\x04") {
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    } else if lower.ends_with(".doc") && bytes.starts_with(b"\xD0\xCF\x11\xE0") {
        "application/msword"
    } else if let Some((_, text_mime)) = TEXT_EXTENSIONS.iter().find(|(ext, _)| lower.ends_with(ext))
        && !bytes.is_empty()
        && !bytes.contains(&0)
        && std::str::from_utf8(&bytes).is_ok()
    {
        *text_mime
    } else {
        return Err(
            "Choose a PNG, JPEG, GIF, WebP, PDF, Word document, CSV, JSON, Markdown, or text file."
                .into(),
        );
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
        assert!(!super::super::slash::remote_safe("/resume"));
        assert!(super::super::slash::remote_safe("/effort high"));
        assert!(super::super::slash::remote_safe("/memory local"));
        assert_eq!(MAX_ATTACHMENTS, 10);
    }
}
