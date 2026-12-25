//! Single-image input for the OCR window. Read encoded bytes directly so the
//! core can enforce its size limit before GTK decodes a thumbnail.
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use vibemata_core::ai::{MAX_OCR_IMAGE_BYTES, OcrImage};
use zeroize::Zeroizing;

use super::OcrWindow;

pub(super) const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
pub(super) type Loaded = Result<(String, OcrImage), &'static str>;

pub(super) enum Source {
    File(gio::File),
    Clipboard(gdk::Clipboard),
    Drop(gdk::Drop),
}

impl OcrWindow {
    fn accepts_image(&self) -> bool {
        !self.busy.get() && !self.reviewing.get()
    }

    pub(super) fn connect_input(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.paste_button.connect_clicked(move |_| {
            if let Some(ocr) = weak.upgrade() {
                ocr.load_image(Source::Clipboard(ocr.window.clipboard()));
            }
        });

        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            let paste = (mods == gdk::ModifierType::CONTROL_MASK && key == gdk::Key::v)
                || (mods == gdk::ModifierType::SHIFT_MASK && key == gdk::Key::Insert);
            if paste && let Some(ocr) = weak.upgrade().filter(|ocr| ocr.accepts_image()) {
                ocr.paste_button.emit_clicked();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(keys);

        let formats = gdk::ContentFormats::new(&IMAGE_TYPES).union(&file_formats());
        let target = gtk::DropTargetAsync::new(Some(formats), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        target.connect_accept(move |target, drop| {
            weak.upgrade().is_some_and(|ocr| ocr.accepts_image())
                && target.formats().is_some_and(|formats| formats.match_(&drop.formats()))
        });
        let weak = Rc::downgrade(self);
        target.connect_drop(move |_, drop, _, _| {
            let Some(ocr) = weak.upgrade().filter(|ocr| ocr.accepts_image()) else { return false };
            ocr.load_image(Source::Drop(drop.clone()));
            true
        });
        self.window.add_controller(target);
    }

    pub(super) fn cancel_image_load(&self) {
        let previous = self.image_task.take();
        if let Some(task) = previous {
            task.abort();
        }
    }

    pub(super) fn load_image(self: &Rc<Self>, source: Source) {
        if !self.accepts_image() {
            return;
        }
        let id = self.image_generation.get().wrapping_add(1);
        self.image_generation.set(id);
        self.cancel_image_load();
        // Don't let Recognize send the previous selection during a slow transfer.
        self.selected.replace(None);
        self.thumbnail.set_paintable(None::<&gdk::Paintable>);
        self.empty_page.set_title("Loading Image…");
        self.empty_page.set_description(None);
        self.stack.set_visible_child_name("empty");
        self.update_controls();

        let weak = Rc::downgrade(self);
        let mut transfer = Transfer { source, accepted: false };
        let task = glib::spawn_future_local(async move {
            let result = transfer.source.read().await;
            let Some(ocr) = weak.upgrade() else { return };
            if id != ocr.image_generation.get() || !ocr.accepts_image() {
                return;
            }
            let _ = ocr.image_task.take();
            transfer.accepted = result.is_ok();
            ocr.show_image(result);
            drop(transfer); // Report the result to GTK as soon as the preview updates.
        });
        self.image_task.replace(Some(task));
    }
}

// GTK needs a completion action even if another selection or vault lock
// cancels the future before it finishes reading.
struct Transfer {
    source: Source,
    accepted: bool,
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if let Source::Drop(drop) = &self.source {
            drop.finish(if self.accepted { gdk::DragAction::COPY } else { gdk::DragAction::empty() });
        }
    }
}

fn file_formats() -> gdk::ContentFormats {
    gdk::ContentFormats::for_type(gdk::FileList::static_type()).union_deserialize_mime_types()
}

impl Source {
    async fn read(&self) -> Loaded {
        let (formats, name) = match self {
            Self::File(file) => return read_file(file).await,
            Self::Clipboard(clipboard) => (clipboard.formats(), "Pasted image"),
            Self::Drop(drop) => (drop.formats(), "Dropped image"),
        };
        let priority = glib::Priority::DEFAULT;
        if IMAGE_TYPES.iter().any(|mime| formats.contain_mime_type(mime)) {
            let (stream, _) = match self {
                Self::Clipboard(clipboard) => clipboard.read_future(&IMAGE_TYPES, priority),
                Self::Drop(drop) => drop.read_future(&IMAGE_TYPES, priority),
                Self::File(_) => unreachable!(),
            }
            .await
            .map_err(|_| "Could not receive the image.")?;
            return Ok((name.into(), read_image(&stream).await?));
        }
        if !formats.match_(&file_formats()) {
            return Err("Copy a PNG, JPEG, WebP or GIF image or a single local image file.");
        }
        let ty = gdk::FileList::static_type();
        let value = match self {
            Self::Clipboard(clipboard) => clipboard.read_value_future(ty, priority),
            Self::Drop(drop) => drop.read_value_future(ty, priority),
            Self::File(_) => unreachable!(),
        }
        .await
        .map_err(|_| "Could not receive the image file.")?;
        let files = value.get::<gdk::FileList>().map_err(|_| "Expected an image file.")?.files();
        let [file] = files.as_slice() else { return Err("Select one image at a time.") };
        read_file(file).await
    }
}

async fn read_file(file: &gio::File) -> Loaded {
    let path = file.path().filter(|_| file.is_native()).ok_or("Choose a local image file.")?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Selected image".into());
    let image = gio::spawn_blocking(move || OcrImage::from_file(&path))
        .await
        .map_err(|_| "Could not read the selected image.")??;
    Ok((name, image))
}

async fn read_image(stream: &gio::InputStream) -> Result<OcrImage, &'static str> {
    let mut bytes = Zeroizing::new(Vec::new());
    let limit = MAX_OCR_IMAGE_BYTES as usize;
    while bytes.len() <= limit {
        let count = (limit + 1 - bytes.len()).min(64 * 1024);
        let chunk = stream
            .read_bytes_future(count, glib::Priority::DEFAULT)
            .await
            .map_err(|_| "Could not read the image data.")?;
        if chunk.is_empty() {
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    OcrImage::from_bytes(std::mem::take(&mut *bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_encoded_bytes_across_chunks() {
        let mut bytes = b"GIF89a".to_vec();
        bytes.resize(70_000, 42);
        let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from(bytes.as_slice()));
        let image = glib::MainContext::new().block_on(read_image(stream.upcast_ref())).unwrap();
        assert_eq!(image.bytes(), bytes.as_slice());
    }

    #[test]
    fn stops_after_one_byte_over_limit() {
        let mut bytes = b"GIF89a".to_vec();
        bytes.resize(MAX_OCR_IMAGE_BYTES as usize + 100, 0);
        let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_owned(bytes));
        let result = glib::MainContext::new().block_on(read_image(stream.upcast_ref()));
        assert!(result.is_err());
        assert_eq!(stream.tell(), MAX_OCR_IMAGE_BYTES as i64 + 1);
    }

    #[test]
    fn rejects_non_image_data() {
        let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_static(b"plain text"));
        assert!(glib::MainContext::new().block_on(read_image(stream.upcast_ref())).is_err());
    }
}
