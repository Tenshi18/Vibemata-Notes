//! Create a reviewed OCR note and, optionally, a sibling source image.
use super::*;
use crate::ai::OcrImage;
use tempfile::NamedTempFile;

/// Recognize a parsed Markdown link from either generation of the OCR importer.
/// Ordinary links, URLs, other folders and hidden entries are never opened.
pub fn ocr_source_name(link: &str) -> Option<&str> {
    let name = link.strip_prefix('!').unwrap_or(link)
        .strip_prefix("[Source image](<")?.strip_suffix(">)")?;
    is_source_name(name).then_some(name)
}

fn is_source_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once(".source.") else { return false };
    !stem.is_empty()
        && stem.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
        && matches!(ext, "png" | "jpeg" | "webp" | "gif")
}

impl Vault {
    /// Read an explicitly requested sibling image, without a plaintext export.
    pub fn read_ocr_source(&self, note: &NotePath, filename: &str) -> Result<OcrImage, &'static str> {
        if !is_source_name(filename) {
            return Err("Invalid source image name.");
        }
        let path = note.folder().as_path().join(filename);
        const MISSING: &str = "The source image is missing or unreadable in this note’s folder.";
        if let Some(store) = &self.encrypted {
            let bytes = store.read_file(&path).map_err(|_| MISSING)?;
            OcrImage::from_bytes(bytes)
        } else {
            OcrImage::from_file(&self.checked_file(&path).map_err(|_| MISSING)?)
        }
    }

    /// Create only in an existing folder. Neither destination may already exist.
    /// The original is the exact byte snapshot used for recognition.
    pub fn import_image(
        &self,
        folder: &FolderPath,
        name: &str,
        markdown: &str,
        topic: &str,
        original: Option<&OcrImage>,
    ) -> Result<NotePath, VaultError> {
        let note = folder.note(name)?;
        if markdown.trim().is_empty() {
            return Err(VaultError::InvalidName("Enter some Markdown before saving.".into()));
        }
        let mut text = zeroize::Zeroizing::new(markdown.to_owned());
        let topic = topic.trim();
        if !topic.is_empty() {
            let tag = format!("#{}", topic.strip_prefix('#').unwrap_or(topic));
            if crate::markdown::find_tags(&tag, 0..tag.len()).first() != Some(&(0..tag.len())) {
                return Err(VaultError::InvalidName("Enter one topic tag, such as study/history.".into()));
            }
            text.push_str(&format!("\n\n{tag}"));
        }
        let attachment = original.map(|image| {
            // Keep the relative link literal even for names containing %, & or parentheses.
            let stem = note.as_path().file_stem().unwrap_or_default().to_string_lossy();
            let safe = stem.replace(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | ' '), "_");
            let extension = image.format().label().to_ascii_lowercase();
            let filename = format!("{safe}.source.{extension}");
            text.push_str(&format!("\n\n![Source image](<{filename}>)\n"));
            (folder.as_path().join(filename), image.bytes())
        });
        // Truncated OCR can end inside a code fence or HTML block. Avoid writing
        // a source that would have no usable link in the saved note.
        if attachment.is_some() || !topic.is_empty() {
            let meta = crate::meta::note_meta(&text);
            if attachment.is_some() && !meta.links.iter().any(|link| link.range.start >= markdown.len())
                || !topic.is_empty() && !meta.tags.iter().any(|tag| tag == topic.trim_start_matches('#'))
            {
                return Err(VaultError::InvalidName(
                    "Check for unclosed Markdown blocks before adding a topic or source link.".into(),
                ));
            }
        }
        if let Some(store) = &self.encrypted {
            store.import_image(&note, &text, attachment)?;
        } else {
            let path = self.checked_path(&note)?;
            let dir = path.parent().expect("a note has a parent");
            let staged = stage(&path, text.as_bytes())?;
            let source = if let Some((relative, bytes)) = attachment {
                let target = self.checked(&relative)?;
                let staged_source = stage(&target, bytes)?;
                let meta = staged_source.as_file().metadata().map_err(|e| io_error(&target, e))?;
                let file = publish(staged_source, &target)?;
                Some((target, file, meta))
            } else {
                None
            };
            if let Err(err) = publish(staged, &path) {
                // A concurrent creator can still win after staging. Never remove a replacement.
                if let Some((target, file, original)) = source
                    && file.metadata().is_ok_and(|meta| FileStamp::of(&meta) == FileStamp::of(&original))
                    && is_same_file(&original, &target)
                {
                    fs::remove_file(&target).map_err(|e| io_error(&target, e))?;
                }
                return Err(err);
            }
            File::open(dir).and_then(|d| d.sync_all()).map_err(|e| io_error(dir, e))?;
        }
        Ok(note)
    }
}

fn stage(path: &Path, bytes: &[u8]) -> Result<NamedTempFile, VaultError> {
    match fs::symlink_metadata(path) {
        Ok(_) => return Err(VaultError::Conflict(path.to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(path, e)),
    }
    let mut file = NamedTempFile::new_in(path.parent().expect("a file has a parent"))
        .map_err(|e| io_error(path, e))?;
    file.write_all(bytes).and_then(|()| file.as_file().sync_all()).map_err(|e| io_error(path, e))?;
    Ok(file)
}

fn publish(file: NamedTempFile, path: &Path) -> Result<File, VaultError> {
    file.persist_noclobber(path).map_err(|e| {
        if e.error.kind() == io::ErrorKind::AlreadyExists {
            VaultError::Conflict(path.to_owned())
        } else {
            io_error(path, e.error)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn old_source_links_and_new_embeds_open_the_same_jpeg_after_reopening() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let image = OcrImage::from_bytes(vec![0xff, 0xd8, 0xff, 0]).unwrap();
        let note = vault.import_image(&FolderPath::root(), "stock", "Stock", "", Some(&image)).unwrap();
        let vault = Vault::open(dir.path()).unwrap();
        let text = vault.read_note(&note).unwrap().text;
        assert!(text.contains("![Source image](<stock.source.jpeg>)"));
        for markdown in [text.as_str(), "[Source image](<stock.source.jpeg>)"] {
            let spans = crate::markdown::highlight(markdown);
            let name = spans.iter().filter(|s| s.style == crate::markdown::Style::Link)
                .find_map(|s| ocr_source_name(&markdown[s.range.clone()])).unwrap();
            assert_eq!(vault.read_ocr_source(&note, name).unwrap().bytes(), image.bytes());
        }
        assert!(vault.read_ocr_source(&note, "missing.source.jpeg").is_err());
        assert!(ocr_source_name("[Source image](<../stock.source.jpeg>)").is_none());
        assert!(ocr_source_name("![Source image](<https://example.org/stock.source.jpeg>)").is_none());
    }

    #[test]
    fn reviewed_image_is_optional_and_conflicts_preserve_both_files() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let folder = FolderPath::new("Course").unwrap();
        vault.create_folder(&folder).unwrap();
        let image = OcrImage::from_bytes(b"GIF89aoriginal".to_vec()).unwrap();
        let note = vault.import_image(&folder, "Week 1", "Corrected", "#study/история", Some(&image)).unwrap();
        let source = Path::new("Course/Week 1.source.gif");
        let text = vault.read_note(&note).unwrap().text;
        assert_eq!(text, "Corrected\n\n#study/история\n\n![Source image](<Week 1.source.gif>)\n");
        assert!(matches!(vault.import_image(&folder, "Week 1.md", "other", "", None), Err(VaultError::Conflict(_))));
        assert_eq!(vault.read_note(&note).unwrap().text, text);
        assert_eq!(vault.read_file(source).unwrap(), image.bytes());
        let other = vault.import_image(&folder, "Week 2", "Exact", "", None).unwrap();
        assert_eq!(vault.read_note(&other).unwrap().text, "Exact");
        assert_eq!(vault.list_files(folder.as_path()).unwrap().len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_destination_and_a_missing_folder() {
        let dir = TempDir::new();
        let outside = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let folder = FolderPath::new("Course").unwrap();
        assert!(vault.import_image(&folder, "New", "text", "", None).is_err());
        std::os::unix::fs::symlink(outside.path(), dir.path().join("Course")).unwrap();
        assert!(matches!(vault.import_image(&folder, "New", "text", "", None), Err(VaultError::Symlink(_))));
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn failed_import_leaves_no_note_or_staging_files() {
        let dir = TempDir::new();
        let vault = Vault::open(dir.path()).unwrap();
        let folder = FolderPath::root();
        let image = OcrImage::from_bytes(b"GIF89aoriginal".to_vec()).unwrap();
        fs::write(dir.path().join("A.source.gif"), b"existing").unwrap();
        for (name, topic) in [("A", ""), ("../bad", ""), ("B", "two tags"), ("C", "123")] {
            assert!(vault.import_image(&folder, name, "text", topic, Some(&image)).is_err());
        }
        assert!(vault.import_image(&folder, "Open", "```rust\nlet a", "", Some(&image)).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(vault.read_file(Path::new("A.source.gif")).unwrap(), b"existing");
    }
}
