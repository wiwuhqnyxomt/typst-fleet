//! Port of the engine's remote-font machinery: the font-scanner scan
//! (bincode) feeds the font book eagerly, font *files* load lazily
//! through the blocking host channel on first use during layout.

use crate::channel;
use ecow::EcoString;
use std::sync::{Arc, Mutex};
use crate::compat::{self, FontAxis};
use typst::text::{Coverage, Font, FontBook, FontFlags, FontInfo, FontVariant};

/// One remotely registered font: book info plus the file name to fetch
/// when the font is first selected by layout. `slot` caches the parse
/// result (permanent failures as `Some(None)`, so they don't retry on
/// every compile).
pub struct RemoteFontEntry {
    file: EcoString,
    face: u32,
    info: FontInfo,
    slot: Mutex<Option<Option<Font>>>,
}

impl RemoteFontEntry {
    fn get(&self, fetch: impl FnOnce(&str) -> Option<Vec<u8>>) -> Option<Font> {
        let mut slot = self.slot.lock().expect("remote font slot poisoned");
        if let Some(cached) = slot.as_ref() {
            return cached.clone();
        }
        let loaded = fetch(&self.file)
            .and_then(|data| Font::iter(compat::bytes_from_vec(data)).nth(self.face as usize));
        *slot = Some(loaded.clone());
        loaded
    }
}

#[derive(Clone)]
pub struct RemoteFonts {
    entries: Arc<Vec<Arc<RemoteFontEntry>>>,
}

impl RemoteFonts {
    /// Decodes the font-scanner scan (field-for-field `ScanInfo` mirror —
    /// bincode is not self-describing, so the shape must match the
    /// scanner byte-for-byte).
    pub fn from_scan(scan: &[u8]) -> Self {
        #[derive(serde::Deserialize)]
        struct ScanEntry {
            info: ScanInfo,
            file: String,
            face: u32,
        }

        #[derive(serde::Deserialize)]
        struct ScanInfo {
            family: String,
            variant: FontVariant,
            flags: FontFlags,
            axes: Vec<FontAxis>,
            coverage: Coverage,
        }

        let entries: Vec<ScanEntry> = if scan.is_empty() {
            // No scan registered (fonts arrive via `state_add_font`).
            Vec::new()
        } else {
            bincode::serde::decode_from_slice(scan, bincode::config::standard())
                .expect("font scan is not in the scanner's bincode format")
                .0
        };

        let book_entries = entries
            .into_iter()
            .map(|entry| {
                Arc::new(RemoteFontEntry {
                    file: entry.file.into(),
                    face: entry.face,
                    info: compat::make_font_info(
                        entry.info.family,
                        entry.info.variant,
                        entry.info.flags,
                        entry.info.axes,
                        entry.info.coverage,
                    ),
                    slot: Mutex::new(None),
                })
            })
            .collect();

        Self {
            entries: Arc::new(book_entries),
        }
    }

    pub fn book(&self) -> FontBook {
        let mut book = FontBook::new();
        for entry in self.entries.iter() {
            book.push(entry.info.clone());
        }
        book
    }

    /// Number of scan entries; extra fonts registered at runtime start
    /// after these indices.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, index: usize, fetch: impl FnOnce(&str) -> Option<Vec<u8>>) -> Option<Font> {
        self.entries.get(index).and_then(|entry| entry.get(fetch))
    }
}

/// Fetches a font file through the blocking host channel.
pub fn fetch_remote_font(file: &str) -> Option<Vec<u8>> {
    let request = serde_json::json!({ "kind": "font", "file": file });
    channel::host_query(&request.to_string()).ok()
}
