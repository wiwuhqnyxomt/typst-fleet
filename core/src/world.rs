//! One compiler state: the font book, the host's project mirror (files
//! and parsed sources, pushed by the host and extended by host fetches),
//! and the request dispatcher. The compile runs on the calling worker
//! thread; `Mutex`es only satisfy the `World: Send + Sync` bound — no
//! other thread touches a state mid-compile.

use crate::channel::{host_query, now_ms};
use crate::compat::{self, doc_pages, page_frame, LazyHash, PackageSpec, PackageVersion, PagedDocument, TodayOffset};
use crate::diag;
use crate::fonts::RemoteFonts;
use crate::ide;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Mutex;
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime};
use typst::layout::{Frame, FrameItem};
use typst::model::Outlinable;
use typst::syntax::{FileId, Source};
use typst::text::{Font, FontBook};
use typst::WorldExt;
use typst::{Library, World};

/// How many compiles in a row may go without using a memoized result
/// before typst's cache drops it. A generation is one trim.
///
/// Every compile that lays something out leaves a whole document behind:
/// typst memoizes the layout of the document itself, and no later compile
/// looks that up again, since a hit needs the same content hash and each
/// edit changes it. What keeps typing incremental is what lies beneath —
/// the paragraphs — and every compile looks those up. So one generation
/// holds all typing needs, and each one beyond it holds a document's
/// whole layout more: about 59 MiB on a 131-page document, against the
/// engine's 1 GiB. Keeping more makes typing no faster: 1 to 20
/// generations all measure the same keystroke.
///
/// Two are the least that keeps two compilations alternating on one
/// engine (a paged and an HTML preview of a state, or two states on a
/// worker) both incremental: with one, each throws the other's layout
/// away — on a 33-page document the next paged compile then costs 42 ms
/// where 7 do. A small engine keeps two; a large one keeps one, except
/// after a switch (see [`SMALL_ENGINE`]).
const CACHE_GENERATIONS: usize = 2;

/// Up to this much memory an engine is small, and keeps
/// [`CACHE_GENERATIONS`] whatever its host does; past it, a compile that
/// laid something out keeps one.
///
/// What a compile needs does not depend on the engine's size; what it
/// costs does. On a small engine a second document's layout is nothing,
/// so it can afford to be ready for a host that alternates targets. On a
/// large one that layout is the scarcer thing: with two generations, 260
/// pages settled at 590 MiB and the engine's ceiling was in sight at
/// 450. A compile that switches target or main file still keeps two, so
/// an HTML export or a change of preview mode leaves the paged layout
/// warm, and the next compile drops it. Once an engine has been this
/// large it stays economical: its memory never shrinks, and a small
/// document types no slower for it.
const SMALL_ENGINE: usize = 128 * 1024 * 1024;

/// How far the shared memory may grow between trims of the cache.
///
/// A compile that lays nothing out can still leave garbage behind: an
/// edit in a file that includes others re-evaluates every one of them,
/// and only a trim frees what that retained — about 9 MiB per keystroke
/// on a 40-chapter project, on a single large file more. A trim ages the
/// entries such a compile never looked up, so it must not happen on every
/// idle compile. It happens once the memory has grown this far since the
/// last trim: the memory never shrinks (what is freed is kept for reuse),
/// so its growth is exactly what the compiles since have net-retained,
/// whatever produced it. With `CACHE_GENERATIONS` = 2, two such intervals
/// of garbage are retained at most. The price is the cliff moved out of
/// the way, not removed: three trims with no real compile between them
/// drop the paragraphs, and the next edit in the prose is laid out from
/// nothing — after a dozen or so comment keystrokes on that 40-chapter
/// project, after hundreds on a single file of a few pages. (typst's own
/// CLI trims after every recompile and pays it after eleven.)
const TRIM_GROWTH: usize = 32 * 1024 * 1024;

/// The shared memory's size in bytes.
#[allow(unused_unsafe)]
fn heap_bytes() -> usize {
    unsafe { core::arch::wasm32::memory_size(0) * 65536 }
}

/// Renders one page of an already-shared cached layout into PNG bytes —
/// the exact body of [`State::export_png`], split out so the render
/// pool's worker threads can run the identical path concurrently
/// against the shared `Arc<PagedDocument>` (byte-identical outputs by
/// construction, not by reimplementation).
pub(crate) fn export_png_page(
    doc: &PagedDocument,
    page: u32,
    ppi: f32,
) -> Result<Vec<u8>, String> {
    let index = State::page_index(doc, page)?;
    let page = doc_pages(doc)
        .get(index)
        .ok_or("page vanished from the cached layout")?;
    // The reference engine applies no ppi clamp: the raster size is
    // exactly typst-render's math (f32 pixel_per_pt, rounded, min 1).
    // Re-derive that size here so the size guard below sees the true
    // raster dimensions before any allocation happens.
    let pixel_per_pt = (ppi / 72.0) as f32;
    let frame = page_frame(page);
    let pxw = (pixel_per_pt * frame.size().x.to_pt() as f32)
        .round()
        .max(1.0) as u32;
    let pxh = (pixel_per_pt * frame.size().y.to_pt() as f32)
        .round()
        .max(1.0) as u32;
    // The reference engine rejects rasters whose RGBA payload would
    // exceed i32::MAX bytes with a clean "too large dimensions"
    // error instead of attempting the allocation. Mirror that bound:
    // beyond it our linear memory cannot hold the pixmap either, and
    // the allocator would abort the worker (a trap, not an error).
    if pxw as u64 * pxh as u64 * 4 > i32::MAX as u64 {
        return Err(format!(
            "png export failed: too large dimensions {pxw}x{pxh} at {ppi} ppi"
        ));
    }
    let pixmap_page = page;
    compat::render_and_encode_png(pixmap_page, ppi / 72.0, State::encode_rgba_png)
}

/// Estimated raster byte footprint of one page at `ppi` — the same
/// size math as the export guard, for the render pool's wave budgeting
/// (pages that would blow the heap must not share a wave).
pub(crate) fn png_raster_bytes(doc: &PagedDocument, page: u32, pixel_per_pt: f32) -> u64 {
    let Ok(index) = State::page_index(doc, page) else {
        return 0;
    };
    let Some(page) = compat::doc_pages(doc).get(index) else {
        return 0;
    };
    let frame = page_frame(page);
    let pxw = (pixel_per_pt * frame.size().x.to_pt() as f32)
        .round()
        .max(1.0) as u64;
    let pxh = (pixel_per_pt * frame.size().y.to_pt() as f32)
        .round()
        .max(1.0) as u64;
    pxw.saturating_mul(pxh).saturating_mul(4)
}

/// The project as one state knows it, keyed by host-facing path (see
/// [`file_id_path`]): project files as the host mirrors them or served
/// them once, package files as the host served them once (a package is
/// immutable for a given version).
///
/// Parsed sources live next to the bytes because typst re-reads every
/// imported file on every compile: comemo validates a memoized evaluation
/// by calling `world.source(id)` again and hashing the result. With a
/// cached [`Source`] that is a map lookup plus a memoized hash; without
/// it each compile re-fetches and re-parses everything the document
/// imports — a cost that grows with the whole project and is paid per
/// keystroke.
#[derive(Default)]
pub(crate) struct Mirror {
    files: HashMap<String, Bytes>,
    sources: HashMap<String, Source>,
}

impl Mirror {
    /// Mirrors one project file's text: the bytes for `world.file`, and
    /// the parsed source for `world.source` — reparsed incrementally
    /// when the file is already known, as on every keystroke.
    fn put_text(&mut self, path: &str, text: String) {
        let Some(id) = compat::project_file_id(path) else {
            return;
        };
        let key = file_id_path(id);
        let bytes = match self.sources.entry(key.clone()) {
            Entry::Occupied(entry) => {
                entry.into_mut().replace(&text);
                compat::bytes_from_vec(text.into_bytes())
            }
            Entry::Vacant(entry) => {
                let source = Source::new(id, text);
                let bytes = compat::bytes_from_vec(source.text().as_bytes().to_vec());
                entry.insert(source);
                bytes
            }
        };
        self.files.insert(key, bytes);
    }

    /// Forgets one file (the host deleted it or will serve a new copy).
    fn remove(&mut self, key: &str) {
        self.files.remove(key);
        self.sources.remove(key);
    }
}

pub struct State {
    library: LazyHash<Library>,
    /// The paged library with the `html` feature enabled — `compile-html`
    /// runs against this one. Feature-gated modules (`html.elem`, …) only
    /// exist in this variant, so the paged library stays byte-identical
    /// to the preview's.
    html_library: LazyHash<Library>,
    remote: RemoteFonts,
    book: LazyHash<FontBook>,
    /// Everything the state may read, pushed by the host (`sync`) or
    /// fetched from it once.
    mirror: Mutex<Mirror>,
    /// Fonts registered at runtime (the host's lazy-font retry path);
    /// indices continue after the scan entries.
    extra_fonts: Mutex<Vec<Font>>,
    /// The last successful layout, for `render_page` and outline-style
    /// reads. Mirrors the engine's document cache.
    cached: Option<CachedDoc>,
    /// The shared memory's size at the last trim (see `TRIM_GROWTH`).
    heap_at_trim: usize,
    /// The main file of the last compile (successful or not); its source
    /// is the mirror's, so outline-style reads resolve spans exactly the
    /// way the compiling world did.
    main: Option<FileId>,
    /// What the last compile compiled: its main file and whether for
    /// HTML. A compile that changes either switched (see
    /// [`CACHE_GENERATIONS`]).
    stream: Option<(FileId, bool)>,
    /// `today()` for the op in flight, keyed by its UTC offset: the date
    /// cannot change while one op runs, and each ask is a host round trip.
    today: Mutex<Option<(Option<TodayOffset>, Option<Datetime>)>>,
    /// The package index the host pushed (`setRemotePackages`), feeding
    /// `#import "@` completion through `IdeWorld::packages`. The original
    /// engine holds no index engine-side (hosts with one serve package
    /// completions themselves); this core takes the host's index instead,
    /// which is the same contract the typst.app host fulfils.
    packages: Vec<(PackageSpec, Option<ecow::EcoString>)>,
}

/// The last compile's document, and what is derived from it on demand.
pub(crate) struct CachedDoc {
    pub(crate) doc: std::sync::Arc<PagedDocument>,
    /// Counts the compiles that laid anything out. What a rendered
    /// page's header names as the document it belongs to.
    revision: u64,
    /// Each page's fingerprint, hashed the first time the host asks for
    /// it (see [`CachedDoc::fingerprint`]).
    fingerprints: Vec<std::sync::OnceLock<u128>>,
}

impl CachedDoc {
    /// What a raster of the page draws — its frame and fill — as a
    /// fingerprint: equal fingerprints mean the page need not be rendered
    /// again. Hashing a page costs by its content, so it happens here, once
    /// per document and page, and never as part of a compile.
    fn fingerprint(&self, index: usize) -> u128 {
        *self.fingerprints[index].get_or_init(|| {
            let page = &doc_pages(&self.doc)[index];
            compat::page_fingerprint(page)
        })
    }
}

/// Whether `next` shows the same pieces of layout as `before`.
///
/// A piece of layout — a laid-out paragraph, a header, a page's content —
/// is a frame whose items sit behind an `Arc`: a clone shares them with
/// its original. A compile answered from typst's cache hands out clones
/// of what the compile before received, however freshly it composes the
/// pages around them: page frames are rebuilt on every compile, out of
/// pieces that are not. So pages are compared piece by piece, and a
/// compile that laid something out holds at least one piece the compile
/// before did not.
fn same_document(before: &PagedDocument, next: &PagedDocument) -> bool {
    let (was, is) = (doc_pages(before), doc_pages(next));
    was.len() == is.len()
        && was
            .iter()
            .zip(is)
            .all(|(was, is)| compat::same_page_meta(was, is) && same_frame(page_frame(was), page_frame(is)))
}

/// Whether two frames are one frame's clones, or hold the same pieces at
/// the same places.
fn same_frame(was: &Frame, is: &Frame) -> bool {
    if was.size() != is.size() {
        return false;
    }
    let (was, is) = (was.items().as_slice(), is.items().as_slice());
    was.len() == is.len()
        && (was.as_ptr() == is.as_ptr()
            || was
                .iter()
                .zip(is)
                .all(|((at, was), (there, is))| at == there && same_item(was, is)))
}

fn same_item(was: &FrameItem, is: &FrameItem) -> bool {
    compat::same_frame_item(was, is, same_frame)
}

impl State {
    pub fn new(remote: RemoteFonts) -> Self {
        Self {
            book: LazyHash::new(remote.book()),
            remote,
            library: LazyHash::new(compat::build_library(false)),
            html_library: LazyHash::new(compat::build_library(true)),
            mirror: Mutex::new(Mirror::default()),
            extra_fonts: Mutex::new(Vec::new()),
            cached: None,
            heap_at_trim: 0,
            main: None,
            stream: None,
            today: Mutex::new(None),
            packages: Vec::new(),
        }
    }

    /// The request dispatcher: compile (layout-only by default), mirror
    /// sync and invalidation, and project clears. Compiles park on
    /// futexes only for what the mirror lacks.
    pub fn handle(&mut self, request: &str) -> String {
        #[derive(serde::Deserialize)]
        struct OpRequest {
            op: String,
            /// The host's current copy of `path`'s text. It lands in the
            /// mirror before the op runs: a compile then needs neither an
            /// invalidate round trip nor a host query for the main file,
            /// and a highlight or tokenize of any file needs no compile.
            #[serde(default)]
            doc: Option<Text>,
            #[serde(default)]
            path: Option<String>,
            /// More of the host's project mirror, landed before the op
            /// runs (see [`Mirror`]).
            #[serde(default)]
            sync: Option<Vec<FileSync>>,
            /// Compile ops only: answer with how many times each of typst's
            /// timing scopes ran (see [`timing_counts`]).
            #[serde(default)]
            profile: bool,
            /// Compile ops only: skip the inline outline. A heading-heavy
            /// document pays the outline query on every keystroke otherwise,
            /// so a host that refreshes it itself on a debounce (through the
            /// `outline` op) sets this. Absent = compute it.
            #[serde(default)]
            outline: Option<bool>,
            // IDE op parameters (all optional; ops read what they need).
            #[serde(default)]
            cursor: Option<u32>,
            #[serde(default)]
            explicit: Option<bool>,
            #[serde(default)]
            side: Option<i8>,
            #[serde(default)]
            page: Option<u32>,
            #[serde(default)]
            x: Option<f64>,
            #[serde(default)]
            y: Option<f64>,
            #[serde(default)]
            expr: Option<String>,
            /// set-packages payload: the host's package index, decoded
            /// straight into entries (no intermediate JSON DOM for a
            /// multi-thousand-entry catalog).
            #[serde(default)]
            packages: Option<Vec<PackageEntry>>,
            /// fingerprints payload: the pages asked about, zero-indexed.
            #[serde(default)]
            pages: Option<Vec<u32>>,
        }

        // The request is the host's input: malformed, it is an error to
        // report, not a panic (which aborts this worker).
        let Ok(mut request) = serde_json::from_str::<OpRequest>(request) else {
            return serde_json::json!({ "error": "invalid fleet request", "crashed": true })
                .to_string();
        };

        // Timing scopes are collected for the one op that asked — never
        // beyond it (a panicked profile would otherwise keep recording).
        compat::timing_reset();

        // What was staged for this request is its own now; whatever it
        // does not take is dropped with it (see [`stage_text`]).
        let mut staged = take_staged();

        // The mirror lands first, so no op can read text older than the
        // host's. The compile ops place their own `doc` (the main file's).
        let compiling = matches!(request.op.as_str(), "compile" | "compile-html");
        if let Some(entries) = request.sync.take() {
            if let Err(error) = self.sync(entries, &mut staged) {
                return host_error(error);
            }
        }
        if let (Some(text), false) = (request.doc.take(), compiling) {
            if let Some(path) = request.path.clone() {
                if let Err(error) = self.sync([FileSync { path, text }], &mut staged) {
                    return host_error(error);
                }
            }
        }
        *self.today.lock().expect("today cache poisoned") = None;

        match request.op.as_str() {
            "compile" => {
                let Some(id) = self.main_id(request.path.as_deref().unwrap_or("main.typ")) else {
                    return serde_json::json!({ "error": "invalid main path", "crashed": true })
                        .to_string();
                };
                if let Some(text) = request.doc.take() {
                    if let Err(error) = self.sync([FileSync { path: file_id_path(id), text }], &mut staged) {
                        return host_error(error);
                    }
                }
                // Outline-style reads resolve spans against the same
                // sources the compile saw, even when it failed.
                let source = self.main_source(id);
                self.main = Some(id);
                let switched = self.enter_stream(id, false);

                if request.profile {
                    compat::timing_start();
                }
                let started = now_ms();
                let world = self.world(source);
                let (output, warnings) = compat::compile_paged(&world);
                let elapsed_ms = now_ms() - started;
                let profile = if request.profile {
                    serde_json::to_value(timing_counts()).unwrap_or(serde_json::Value::Null)
                } else {
                    serde_json::Value::Null
                };

                // A compile that laid something out is a generation; one
                // that handed the same pieces out again is not (see
                // [`same_document`], [`trim_cache`]). A failed one is no
                // document.
                let is_new = match output.as_ref().ok() {
                    Some(doc) => self
                        .cached
                        .as_ref()
                        .map_or(true, |last| !same_document(&last.doc, doc)),
                    None => false,
                };
                // Said to the host: a document that is the same needs no
                // page looked at again (no document at all is `null`).
                let same = output.as_ref().ok().map(|_| !is_new);

                let diagnostics = diag::convert(&world, &output, &warnings);
                let (page_dims, page_count) = match output {
                    Ok(doc) => {
                        let page_dims = doc_pages(&doc)
                            .iter()
                            .map(|page| {
                                serde_json::json!({
                                    "width": page_frame(page).size().x.to_pt(),
                                    "height": page_frame(page).size().y.to_pt(),
                                })
                            })
                            .collect::<Vec<_>>();
                        let page_count = doc_pages(&doc).len();
                        let revision = self
                            .cached
                            .as_ref()
                            .map_or(1, |last| last.revision + u64::from(is_new));
                        self.cached = Some(CachedDoc {
                            doc: std::sync::Arc::new(doc),
                            revision,
                            fingerprints: (0..page_count)
                                .map(|_| std::sync::OnceLock::new())
                                .collect(),
                        });
                        (Some(page_dims), Some(page_count))
                    }
                    Err(_) => (None, None),
                };
                // Trim after a compile that laid something out, and after
                // an idle one only once the memory has grown as far as
                // `TRIM_GROWTH` since the last trim — gently, for the
                // reason in `trim_cache`.
                let heap = heap_bytes();
                if is_new {
                    self.trim_cache(self.generations(switched));
                    self.heap_at_trim = heap;
                } else if heap.saturating_sub(self.heap_at_trim) >= TRIM_GROWTH {
                    self.trim_cache(CACHE_GENERATIONS);
                    self.heap_at_trim = heap;
                }
                // The outline is a read of the layout just produced; a
                // heading-heavy document pays it on every keystroke, so a
                // host may skip it (`outline: false`) and refresh the outline
                // itself on a debounce through the `outline` op.
                let outline = if request.outline.unwrap_or(true) {
                    self.outline()
                        .ok()
                        .map(|entries| serde_json::json!({ "entries": entries }))
                } else {
                    None
                };

                let response = serde_json::json!({
                    "diagnostics": diagnostics,
                    "pageDims": page_dims,
                    "pageCount": page_count,
                    "outline": outline,
                    "same": same,
                    "elapsedMs": elapsed_ms,
                    "profile": profile,
                })
                .to_string();
                response
            }
            "compile-html" => {
                // HTML export compiles against the html-feature library —
                // a separate target (`HtmlDocument`), not a conversion of
                // the cached paged layout. The warning typst emits for
                // html exports travels with the diagnostics, exactly like
                // the reference engine's.
                let Some(id) = self.main_id(request.path.as_deref().unwrap_or("main.typ")) else {
                    return serde_json::json!({ "error": "invalid main path", "crashed": true })
                        .to_string();
                };
                if let Some(text) = request.doc.take() {
                    if let Err(error) = self.sync([FileSync { path: file_id_path(id), text }], &mut staged) {
                        return host_error(error);
                    }
                }
                let source = self.main_source(id);
                self.main = Some(id);
                let switched = self.enter_stream(id, true);
                let started = now_ms();
                let world = self.world_in(&self.html_library, source);
                let (html, diagnostics) = compat::compile_html(&world);
                let response = serde_json::json!({
                    "diagnostics": diagnostics,
                    "html": html,
                    "elapsedMs": now_ms() - started,
                })
                .to_string();
                self.trim_cache(self.generations(switched));
                response
            }
            "outline" => {
                let started = now_ms();
                match self.outline() {
                    Ok(entries) => serde_json::json!({
                        "entries": entries,
                        "elapsedMs": now_ms() - started,
                    })
                    .to_string(),
                    Err(message) => serde_json::json!({ "error": message }).to_string(),
                }
            }
            "fingerprints" => {
                // Of the latest document, for the pages asked about
                // (zero-indexed; `null` for one it does not have).
                let hashes = self.cached.as_ref().map(|cached| {
                    request
                        .pages
                        .unwrap_or_default()
                        .iter()
                        .map(|&index| {
                            let index = index as usize;
                            (index < doc_pages(&cached.doc).len())
                                .then(|| format!("{:032x}", cached.fingerprint(index)))
                        })
                        .collect::<Vec<_>>()
                });
                serde_json::json!({ "hashes": hashes }).to_string()
            }
            "sync" => serde_json::json!({ "ok": true }).to_string(),
            // For a host to test its recovery: this build aborts on panic,
            // so this costs the engine its state (see `with_state`).
            "crash" => panic!("crash requested by the host"),
            "highlight" => {
                let data = request
                    .path
                    .as_deref()
                    .and_then(|path| ide::highlight(self, path));
                serde_json::json!({ "data": data }).to_string()
            }
            "spellcheck-tokenize" => {
                let data = request
                    .path
                    .as_deref()
                    .and_then(|path| ide::spellcheck_tokenize(self, path));
                serde_json::json!({ "data": data }).to_string()
            }
            "autocomplete" => {
                let result = request.path.as_deref().and_then(|path| {
                    ide::autocomplete(
                        self,
                        path,
                        request.cursor.unwrap_or(0),
                        request.explicit.unwrap_or(false),
                    )
                });
                serde_json::json!({ "result": result }).to_string()
            }
            "tooltip" => {
                let html = request.path.as_deref().and_then(|path| {
                    ide::tooltip(self, path, request.cursor.unwrap_or(0), request.side.unwrap_or(1))
                });
                serde_json::json!({ "html": html }).to_string()
            }
            "definition" => {
                let target = request.path.as_deref().and_then(|path| {
                    ide::definition(
                        self,
                        path,
                        request.cursor.unwrap_or(0),
                        request.side.unwrap_or(1),
                    )
                });
                serde_json::json!({ "target": target }).to_string()
            }
            "references" => {
                let result = ide::references(self);
                serde_json::json!({ "list": result.list, "split": result.split }).to_string()
            }
            "jump-from-click" => {
                let target = ide::jump_from_click(
                    self,
                    request.page.unwrap_or(0),
                    request.x.unwrap_or(0.0),
                    request.y.unwrap_or(0.0),
                );
                serde_json::json!({ "target": target }).to_string()
            }
            "jump-from-cursor" => {
                let positions = request
                    .path
                    .as_deref()
                    .map(|path| ide::jump_from_cursor(self, path, request.cursor.unwrap_or(0)))
                    .unwrap_or_default();
                serde_json::json!({ "positions": positions }).to_string()
            }
            "evaluate" => {
                let value = request
                    .expr
                    .as_deref()
                    .and_then(|expr| ide::eval(self, expr));
                serde_json::json!({ "value": value }).to_string()
            }
            "invalidate" => {
                // Forget one project file (its bytes and its parse) so the
                // next read asks the host for it again — for a deletion,
                // or a host that changed a file behind the mirror's back.
                let path = request.path.unwrap_or_default();
                let mut mirror = self.mirror.lock().expect("mirror poisoned");
                mirror.remove(&path);
                if let Some(id) = compat::project_file_id(path.as_str()) {
                    mirror.remove(&file_id_path(id));
                }
                serde_json::json!({ "ok": true }).to_string()
            }
            "clear" => {
                let mut mirror = self.mirror.lock().expect("mirror poisoned");
                mirror.files.clear();
                mirror.sources.clear();
                serde_json::json!({ "ok": true }).to_string()
            }
            "set-packages" => {
                // The host's package index (setRemotePackages): specs plus
                // descriptions for `#import "@` completion. Entries with
                // unparseable versions are skipped — completion lists the
                // rest rather than failing wholesale.
                let entries = request.packages.unwrap_or_default();
                // Set semantics: the host may re-send the catalog (re-login,
                // re-populate) — replacing, never appending, keeps completion
                // free of duplicates.
                self.packages.clear();
                self.packages.reserve(entries.len());
                for entry in entries {
                    // typst's PackageVersion is a plain major.minor.patch
                    // triple; index entries with anything else (prerelease
                    // tags, bare names) are skipped.
                    let mut digits = entry.version.split('.');
                    let version = match (
                        digits.next().and_then(|part| part.parse().ok()),
                        digits.next().and_then(|part| part.parse().ok()),
                        digits.next().and_then(|part| part.parse().ok()),
                        digits.next(),
                    ) {
                        (
                            Some(major),
                            Some(minor),
                            Some(patch),
                            None,
                        ) => PackageVersion {
                            major,
                            minor,
                            patch,
                        },
                        _ => continue,
                    };
                    self.packages.push((
                        PackageSpec {
                            namespace: entry.namespace.into(),
                            name: entry.name.into(),
                            version,
                        },
                        entry.description.map(Into::into),
                    ));
                }
                serde_json::json!({ "count": self.packages.len() }).to_string()
            }
            other => format!(
                "{}",
                serde_json::json!({ "error": format!("unknown op {other:?}") })
            ),
        }
    }

    /// Drops memoized results that no compile has needed for a while.
    ///
    /// typst memoizes every stage and never evicts: that is the embedder's
    /// job. Without it each compile left a whole document layout behind
    /// for good — about 15 MiB per keystroke on a 33-page document — so
    /// the heap only ever grew, and every compile ran slower than the one
    /// before it. Results a compile hits start over, which is what keeps
    /// recompiles incremental.
    ///
    /// Drops memoized results that no compile has needed for a while.
    ///
    /// Called after every compile that laid something out. A compile
    /// answered from the cache hands the last document's pieces out again
    /// without looking up the entries beneath that hit, so trimming after
    /// every one of them dropped a layout that was in full use: a few
    /// keystrokes inside a comment, then one in the prose, and the prose
    /// was laid out from nothing. An idle compile is trimmed by the
    /// growth of the memory instead (see `TRIM_GROWTH`), and then never
    /// economically — it did not look up the paragraphs, so an economical
    /// trim would drop them. An IDE op is not trimmed at all: it retains
    /// nothing worth trimming, and aging the layout on its behalf would
    /// throw a warm document away.
    fn trim_cache(&self, keep: usize) {
        compat::evict_cache(keep);
    }

    /// How many generations a compile that laid something out keeps (see
    /// [`CACHE_GENERATIONS`]). `switched`: it changed target or main
    /// file, so the layout it left is the one to keep.
    fn generations(&self, switched: bool) -> usize {
        if switched || heap_bytes() <= SMALL_ENGINE {
            CACHE_GENERATIONS
        } else {
            1
        }
    }

    /// Records that the state now compiles `main`, for HTML or for pages,
    /// and says whether that is a switch from what it compiled last.
    fn enter_stream(&mut self, main: FileId, html: bool) -> bool {
        std::mem::replace(&mut self.stream, Some((main, html))) != Some((main, html))
    }

    /// Lands host-mirrored text files (see [`Mirror`]).
    fn sync(
        &self,
        entries: impl IntoIterator<Item = FileSync>,
        staged: &mut [Option<Vec<u8>>],
    ) -> Result<(), String> {
        let mut mirror = self.mirror.lock().expect("mirror poisoned");
        for entry in entries {
            let text = entry.text.take(staged)?;
            mirror.put_text(&entry.path, text);
        }
        Ok(())
    }

    /// The file id of a compile's main path; `None` if it is not a
    /// project path the compiler can name.
    fn main_id(&self, path: &str) -> Option<FileId> {
        compat::project_file_id(path)
    }

    /// The main file as the mirror holds it: what the host last pushed,
    /// or a parse of what it served once.
    fn main_source(&self, id: FileId) -> Source {
        load_source(&self.mirror, id).unwrap_or_else(|_| Source::new(id, String::new()))
    }

    /// A borrowed world snapshot for one paged compile of `source`.
    fn world(&self, source: Source) -> WorldView<'_> {
        self.world_in(&self.library, source)
    }

    fn world_in<'a>(&'a self, library: &'a LazyHash<Library>, source: Source) -> WorldView<'a> {
        WorldView {
            library,
            book: &self.book,
            remote: &self.remote,
            extra_fonts: &self.extra_fonts,
            main: source.id(),
            source,
            mirror: &self.mirror,
            today: &self.today,
            packages: &self.packages,
        }
    }

    /// The IDE world: a world view rebuilt from the last compile's
    /// configuration (main file, fonts, mirror), paired with the last
    /// successful layout. `None` before any successful compile — exactly
    /// when the engine's IDE layer reports nulls.
    pub(crate) fn ide_parts(&self) -> Option<(WorldView<'_>, &CachedDoc)> {
        let main = self.main?;
        let cached = self.cached.as_ref()?;
        Some((self.world(self.cached_source(main)?), cached))
    }

    /// The last compile's main file id and source (set on every compile,
    /// successful or not — mirrors the engine's `ide_main`).
    pub(crate) fn main_parts(&self) -> Option<(FileId, Source)> {
        let main = self.main?;
        Some((main, self.cached_source(main)?))
    }

    /// A file's source as the mirror holds it: the host's latest copy,
    /// a parse of what the host served once, or (one host round trip)
    /// whatever the host serves now.
    pub(crate) fn cached_source(&self, id: FileId) -> Option<Source> {
        load_source(&self.mirror, id).ok()
    }

    /// A world view over the last compile's configuration with one
    /// source replaced — the eval probe's synthetic main.
    pub(crate) fn world_with_main_override(&self, source: Source) -> WorldView<'_> {
        self.world(source)
    }

    /// Registers font bytes (the host's lazy-font retry path) after the
    /// scan fonts; returns the total font count.
    pub fn add_font(&mut self, data: Vec<u8>) -> u32 {
        let mut extras = self.extra_fonts.lock().expect("extra fonts poisoned");
        for font in Font::iter(compat::bytes_from_vec(data)) {
            extras.push(font);
        }
        let mut book = self.remote.book();
        for font in extras.iter() {
            book.push(font.info().clone());
        }
        self.book = LazyHash::new(book);
        (self.remote.len() + extras.len()) as u32
    }

    /// Renders one page of the cached layout into RGBA with a 24-byte
    /// header (magic, width, height, page number, document hash LE).
    /// Reuses the layout — no recompile — exactly like the engine's
    /// render path.
    pub fn render_page(&self, index: u32, ppi: f32) -> Result<Vec<u8>, String> {
        let ppi = ppi.clamp(1.0, 2400.0);
        let pixel_per_pt = ppi / 72.0;
        let cached = self
            .cached
            .as_ref()
            .ok_or("no compiled document available; compile once before rendering")?;
        let page = doc_pages(&cached.doc)
            .get(index as usize)
            .ok_or_else(|| {
                format!(
                    "page index {index} out of range; the document has {} page(s)",
                    doc_pages(&cached.doc).len()
                )
            })?;
        // Anti-trap guard (see export_png): the raw path carries the full
        // RGBA raster through the bus, so refuse rasters that cannot fit
        // a 32-bit byte count before the allocator can abort the worker.
        let raster_ppp = pixel_per_pt as f32;
        let frame = page_frame(page);
        let pxw = (raster_ppp * frame.size().x.to_pt() as f32).round().max(1.0) as u32;
        let pxh = (raster_ppp * frame.size().y.to_pt() as f32).round().max(1.0) as u32;
        if pxw as u64 * pxh as u64 * 4 > i32::MAX as u64 {
            return Err(format!(
                "render failed: too large dimensions {pxw}x{pxh} at {ppi} ppi"
            ));
        }
        let (width, height, rgba) = compat::render_rgba(page, pixel_per_pt);
        let mut out = Vec::with_capacity(24 + rgba.len());
        out.extend_from_slice(b"TPR1"); // magic, ASCII order
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&compat::page_number(page, index).to_le_bytes());
        out.extend_from_slice(&cached.revision.to_le_bytes());
        out.extend_from_slice(&rgba);
        Ok(out)
    }

    /// Exports binary bytes (pdf/png/svg) from the state's cached layout —
    /// the JSON `op` picks the format. Never recompiles: a fresh paged
    /// compile must land first (the `compile` op), exactly like the
    /// reference engine's export path reading its own cache.
    pub fn export_binary(&self, request: &str) -> Result<Vec<u8>, String> {
        #[derive(serde::Deserialize)]
        struct ExportRequest {
            op: String,
            /// 1-based page number (png/svg); 0 or absent = first page.
            #[serde(default)]
            page: u32,
            /// Page selector for pdf (`"1,3-5"`); absent = all pages.
            #[serde(default)]
            pages: Option<String>,
            #[serde(default)]
            ppi: Option<f32>,
            #[serde(default)]
            tagged: bool,
            #[serde(default)]
            pretty: bool,
            #[serde(default)]
            standards: Vec<String>,
        }
        let request: ExportRequest = serde_json::from_str(request)
            .map_err(|error| format!("invalid export request: {error}"))?;
        match request.op.as_str() {
            "export-pdf" => self.export_pdf(
                request.pages.as_deref(),
                request.tagged,
                &request.standards,
                request.pretty,
            ),
            "export-png" => self.export_png(request.page, request.ppi.unwrap_or(144.0)),
            "export-svg" => self.export_svg(request.page, request.pretty),
            other => Err(format!("unknown export op `{other}`")),
        }
    }

    pub(crate) fn cached_layout(&self) -> Result<std::sync::Arc<PagedDocument>, String> {
        let cached = self
            .cached
            .as_ref()
            .ok_or("no compiled document available; compile once before exporting")?;
        Ok(cached.doc.clone())
    }

    /// One-indexed request page -> zero-based index into `doc.pages()`.
    fn page_index(doc: &PagedDocument, page: u32) -> Result<usize, String> {
        let count = doc_pages(doc).len();
        let index = if page == 0 { 0 } else { (page - 1) as usize };
        if index >= count {
            Err(format!(
                "page {page} out of range; the document has {count} page(s)"
            ))
        } else {
            Ok(index)
        }
    }

    pub fn export_pdf(
        &self,
        pages: Option<&str>,
        tagged: bool,
        standards: &[String],
        pretty: bool,
    ) -> Result<Vec<u8>, String> {
        let doc = self.cached_layout()?;
        compat::export_pdf(&doc, pages, standards, tagged, pretty, Self::pdf_datetime)?
            .map_err(|errors| source_diagnostics_message(&errors))
    }

    /// The current host time as a UTC [`Datetime`].
    fn pdf_datetime() -> Option<Datetime> {
        // Civil-from-days (Howard Hinnant) — `time`'s unix-timestamp
        // helpers are feature-gated and typst's feature set doesn't
        // include them.
        let ms = now_ms() as i64;
        let days = ms.div_euclid(86_400_000);
        let ms_of_day = ms.rem_euclid(86_400_000);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
        let y = if m <= 2 { y + 1 } else { y };
        let date = time::Date::from_calendar_date(y as i32, time::Month::try_from(m).ok()?, d)
            .ok()?;
        let secs_total = (ms_of_day / 1000) as u32;
        let time_of_day = time::Time::from_hms(
            (secs_total / 3600) as u8,
            ((secs_total / 60) % 60) as u8,
            (secs_total % 60) as u8,
        )
        .ok()?;
        Some(Datetime::Datetime(time::PrimitiveDateTime::new(
            date,
            time_of_day,
        )))
    }

    pub fn export_png(&self, page: u32, ppi: f32) -> Result<Vec<u8>, String> {
        let doc = self.cached_layout()?;
        export_png_page(&doc, page, ppi)
    }

    /// PNG-encodes a rendered pixmap with the reference engine's bytes.
    ///
    /// The reference path is tiny-skia's `encode_png`, which clones the
    /// entire raster to demultiply alpha — a second multi-gigabyte
    /// allocation that OOMs the 4 GiB wasm heap for huge exports. Page
    /// rasters are premultiplied RGBA whose alpha is 255 everywhere
    /// unless the page fill is `none`; for opaque rasters the
    /// demultiply is the identity, so we encode straight from the
    /// existing buffer with the same encoder settings (tiny-skia sets
    /// only Rgba/8-bit; everything else stays at the png crate's
    /// defaults) and get identical bytes with no copy. Non-opaque
    /// rasters take the reference path unchanged.
    fn encode_rgba_png(width: u32, height: u32, raw: &[u8]) -> Result<Vec<u8>, String> {
        let mut data = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut data, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|error| format!("png encode failed: {error}"))?;
            writer
                .write_image_data(raw)
                .map_err(|error| format!("png encode failed: {error}"))?;
        }
        Ok(data)
    }

    pub fn export_svg(&self, page: u32, pretty: bool) -> Result<Vec<u8>, String> {
        let doc = self.cached_layout()?;
        let index = Self::page_index(&doc, page)?;
        let page = compat::doc_pages(&doc)
            .get(index)
            .ok_or("page vanished from the cached layout")?;
        Ok(compat::export_svg(page, pretty).into_bytes())
    }

    /// Extracts the document's heading outline from the cached layout, in
    /// document order. Port of the engine's `outline`: introspected
    /// headings, skipping `outlined: false`, with the resolved level,
    /// the heading body's plain text as title, the source byte range,
    /// and the laid-out position. Span ranges resolve against a world
    /// view rebuilt from the last compile's main source — the same
    /// `WorldExt::range` path the engine took.
    pub fn outline(&self) -> Result<Vec<OutlineEntry>, String> {
        let missing = || {
            "no compiled document available; compile once before reading the outline".to_string()
        };
        let cached = self.cached.as_ref().ok_or_else(missing)?;
        let main = self.main.ok_or_else(missing)?;
        let source = self.cached_source(main).ok_or_else(missing)?;

        let world = self.world(source);

        let selector = compat::heading_selector();
        let mut entries = Vec::new();
        for elem in compat::query_selector(&cached.doc, &selector) {
            let Some(outlinable) = elem.with::<dyn Outlinable>() else {
                continue;
            };
            let Some((outlined, title)) = compat::heading_outlined_and_title(&elem, outlinable) else {
                continue;
            };
            if !outlined {
                continue;
            }
            let level = outlinable.level().get() as u32;

            let file = span_file_path(elem.span());
            let range = world.range(elem.span());

            let pos = elem
                .location()
                .and_then(|location| compat::introspector_position(&cached.doc, location));
            let (page, x, y) = pos
                .map(|position| {
                    (
                        position.page.get() as u32 - 1,
                        position.point.x.to_pt(),
                        position.point.y.to_pt(),
                    )
                })
                .unwrap_or((0, 0.0, 0.0));

            entries.push(OutlineEntry {
                title,
                level,
                file,
                start: range.as_ref().map(|r| r.start as u32),
                end: range.as_ref().map(|r| r.end as u32),
                page,
                x,
                y,
            });
        }
        Ok(entries)
    }
}

/// How many times each of typst's timing scopes ran in the op that asked
/// to be profiled.
///
/// typst wraps its stages in timing scopes, and a memoized call that hits
/// runs none of its body — so a scope's count is the number of its cache
/// misses: the cheapest honest answer to "what did this compile actually
/// do". It needs no clock (the scopes are counted, not timed). Resolving
/// each scope's span to a file and line would take a world; only the
/// names matter here.
fn timing_counts() -> BTreeMap<String, u64> {
    /// One recorded scope, as `typst_timing` exports it.
    #[derive(serde::Deserialize)]
    struct Event<'a> {
        #[serde(default)]
        name: Option<&'a str>,
        ph: &'a str,
    }

    // The events travel as one JSON array.
    let mut trace = Vec::new();
    compat::timing_stop_export(|t| trace = std::mem::take(t));
    let events: Vec<Event<'_>> = serde_json::from_slice(&trace).unwrap_or_default();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for event in &events {
        if event.ph == "B" {
            if let Some(name) = event.name {
                *counts.entry(name.to_owned()).or_default() += 1;
            }
        }
    }
    counts
}

/// One outline entry, matching the original engine's `outline-entry`
/// record (optional fields omitted when unresolved).
#[derive(serde::Serialize)]
pub struct OutlineEntry {
    pub title: String,
    pub level: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u32>,
    pub page: u32,
    pub x: f64,
    pub y: f64,
}

/// One host-pushed package-index entry (`set-packages` payload):
/// identity plus the description `#import "@` completion shows.
#[derive(serde::Deserialize)]
pub(crate) struct PackageEntry {
    namespace: String,
    name: String,
    version: String,
    #[serde(default)]
    description: Option<String>,
}

/// One host-mirrored project file: a `sync` entry, or an op's inline
/// `doc` for its own `path`.
#[derive(serde::Deserialize)]
pub(crate) struct FileSync {
    path: String,
    text: Text,
}

/// Text handed to the core: inline in the request's JSON, or staged
/// before it as the bytes the host holds and referred to by its index
/// (see [`stage_text`]).
#[derive(serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum Text {
    Staged { staged: usize },
    Inline(String),
}

impl Text {
    /// The text itself, moved out of `staged` where it was staged: not
    /// a copy, and nothing staged is taken twice. Bytes that are not
    /// UTF-8 become what the host's decoder would have made of them —
    /// replacement characters, for typst to show — as inline text did.
    fn take(self, staged: &mut [Option<Vec<u8>>]) -> Result<String, String> {
        match self {
            Text::Staged { staged: index } => staged
                .get_mut(index)
                .and_then(Option::take)
                .ok_or_else(|| format!("no text staged at {index}"))
                .map(|bytes| {
                    String::from_utf8(bytes)
                        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
                }),
            Text::Inline(text) => Ok(text),
        }
    }
}

thread_local! {
    /// The text staged for the request this engine handles next
    /// (see [`stage_text`]).
    static STAGED: std::cell::RefCell<Vec<Option<Vec<u8>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Stages text for the next request on this engine, as the bytes the host
/// holds, and returns the index a request refers to it by.
///
/// Inline in JSON, a file's text is escaped on the host's side, parsed
/// out of it on this one, and copied each way: for a single large file
/// that was 5 ms per MiB on every keystroke. Staged, it is written into
/// this memory once and moved into the mirror.
pub(crate) fn stage_text(bytes: Vec<u8>) -> usize {
    STAGED.with_borrow_mut(|staged| {
        staged.push(Some(bytes));
        staged.len() - 1
    })
}

/// Takes the text staged for the request being handled, leaving none for
/// the one after it.
fn take_staged() -> Vec<Option<Vec<u8>>> {
    STAGED.with_borrow_mut(std::mem::take)
}

/// An answer for a request the host got wrong, as opposed to one that
/// broke the engine: the state is intact and keeps answering.
fn host_error(error: String) -> String {
    serde_json::json!({ "error": error }).to_string()
}

/// Builds a parsed source from a file's bytes: UTF-8 required, a leading
/// byte-order mark stripped.
pub(crate) fn source_from_bytes(id: FileId, bytes: &Bytes) -> FileResult<Source> {
    let text = std::str::from_utf8(bytes.as_slice()).map_err(|_| FileError::InvalidUtf8)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    Ok(Source::new(id, text.into()))
}

/// The host-facing path of a file id — and the mirror's key for it:
/// plain project paths, and the canonical `@namespace/name:version/file`
/// form for package files, which the host's package manager understands.
pub(crate) fn file_id_path(id: FileId) -> String {
    compat::file_id_path(id)
}

/// The host-facing path of the file a span points into.
fn span_file_path(span: typst::syntax::Span) -> Option<String> {
    Some(file_id_path(span.id()?))
}

/// A borrowed world snapshot for one compile.
pub(crate) struct WorldView<'a> {
    library: &'a LazyHash<Library>,
    book: &'a LazyHash<FontBook>,
    remote: &'a RemoteFonts,
    extra_fonts: &'a Mutex<Vec<Font>>,
    main: FileId,
    source: Source,
    mirror: &'a Mutex<Mirror>,
    today: &'a Mutex<Option<(Option<TodayOffset>, Option<Datetime>)>>,
    /// The host-pushed package index (`#import "@` completion).
    packages: &'a [(PackageSpec, Option<ecow::EcoString>)],
}

impl World for WorldView<'_> {
    fn library(&self) -> &LazyHash<Library> {
        self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        self.book
    }

    #[cfg(not(feature = "typst_0_11"))]
    fn main(&self) -> FileId {
        self.main
    }
    #[cfg(feature = "typst_0_11")]
    fn main(&self) -> Source {
        self.source.clone()
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main {
            return Ok(self.source.clone());
        }
        load_source(self.mirror, id)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        load_bytes(self.mirror, id)
    }

    fn font(&self, index: usize) -> Option<Font> {
        let scan_len = self.remote.len();
        if index < scan_len {
            return self.remote.get(index, crate::fonts::fetch_remote_font);
        }
        // Extra fonts registered at runtime (lazy-font retry path).
        let extras = self
            .extra_fonts
            .lock()
            .expect("extra fonts poisoned");
        extras.get(index - scan_len).cloned()
    }

    fn today(&self, offset: Option<TodayOffset>) -> Option<Datetime> {
        // One host round trip per op: `handle` drops the answer when an
        // op starts, and the date cannot move while one op runs.
        let mut cache = self.today.lock().expect("today cache poisoned");
        if let Some((cached_offset, date)) = cache.as_ref() {
            if cached_offset == &offset {
                return *date;
            }
        }
        // Mirror the engine: whole seconds travel to the host, which
        // applies them to its own clock and answers the date parts.
        let seconds = compat::today_offset_seconds(offset.clone());
        let answer = host_query(
            &serde_json::json!({ "kind": "date", "offset": seconds }).to_string(),
        )
        .ok()?;
        let date: (i32, u8, u8) = serde_json::from_slice(&answer).ok()?;
        let date = Datetime::from_ymd(date.0, date.1, date.2);
        *cache = Some((offset, date));
        date
    }
}

#[cfg(not(feature = "typst_0_12"))]
impl typst_ide::IdeWorld for WorldView<'_> {
    fn upcast(&self) -> &dyn World {
        self
    }

    fn packages(&self) -> &[(PackageSpec, Option<ecow::EcoString>)] {
        self.packages
    }

    /// The project files this state knows: the main file plus every file
    /// in the mirror (drives path completion and `@` imports).
    fn files(&self) -> Vec<FileId> {
        let mirror = self.mirror.lock().expect("mirror poisoned");
        let mut ids: Vec<FileId> = Vec::with_capacity(mirror.files.len() + 1);
        ids.push(self.main);
        for path in mirror.files.keys() {
            if let Some(id) = compat::project_file_id(path.as_str()) {
                ids.push(id);
            }
        }
        ids
    }
}

/// Flattens typst's source diagnostics into one string for the JSON
/// error channel (they carry no `Display`).
fn source_diagnostics_message(errors: &ecow::EcoVec<typst::diag::SourceDiagnostic>) -> String {
    errors
        .iter()
        .map(|diagnostic| diagnostic.message.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Fetches a file the mirror lacks through the blocking host channel,
/// and mirrors the answer. Project files resolve through the host's
/// project — never silently over the network with an empty path: a miss
/// must surface as typst's typed `NotFound` ("file not found (searched
/// at …)"), same contract as the mainline engine. Package files carry
/// their spec on the `FileId` and resolve through the canonical
/// `@ns/name:version/…` path, which the host's package manager
/// understands; they are immutable for a version, so one fetch is final
/// — and a package is fetched whole, once (see [`package_tree`]).
fn fetch(mirror: &Mutex<Mirror>, id: FileId, key: &str) -> FileResult<Bytes> {
    fetch_whole(mirror, id, key, true)
}

/// [`fetch`]; `whole` asks a package for every file of it at once.
fn fetch_whole(
    mirror: &Mutex<Mirror>,
    id: FileId,
    key: &str,
    whole: bool,
) -> FileResult<Bytes> {
    let is_package = compat::is_package_file(id);
    let kind = if is_package { "package" } else { "file" };
    // A package is asked for whole: the host then answers every file of
    // it at once, and its next file is a mirror hit rather than a round
    // trip of its own. A host that does not know the request answers the
    // one file, as before.
    let mut request = serde_json::json!({ "kind": kind, "path": key });
    if is_package && whole {
        request["all"] = true.into();
    }
    let request = request.to_string();
    // The host channel carries a query in one slot; this is host input,
    // to report — not to abort the worker over.
    if request.len() > crate::channel::REQ_CAP {
        return Err(FileError::Other(Some("path too long for the host channel".into())));
    }
    let data = host_query(&request).map_err(|message| {
        if message.contains("not found") {
            FileError::NotFound(std::path::PathBuf::from(key))
        } else {
            FileError::Other(Some(message.into()))
        }
    })?;
    let bytes = compat::bytes_from_vec(data);

    if is_package && whole {
        if let Some(tree) = package_tree(bytes.as_slice()) {
            let answer = {
                let mut mirror = mirror.lock().expect("mirror poisoned");
                // `@namespace/name:version/path`: the path is what follows
                // the slash after the version — the spec holds a slash too.
                let versioned = key.split_once(':').map_or("", |(_, rest)| rest);
                let path_at = versioned
                    .find('/')
                    .map_or(key.len(), |at| key.len() - versioned.len() + at + 1);
                let (root, wanted) = key.split_at(path_at);
                let wanted = wanted.trim_start_matches("./");
                let mut answer = None;
                for (path, data) in tree {
                    let data = compat::bytes_from_vec(data);
                    if path == wanted {
                        answer = Some(data.clone());
                    }
                    mirror.files.insert(format!("{root}{path}"), data);
                }
                answer
            };
            if let Some(answer) = answer {
                mirror
                    .lock()
                    .expect("mirror poisoned")
                    .files
                    .insert(key.to_string(), answer.clone());
                return Ok(answer);
            }
            // The package arrived, but not under the name asked for:
            // ask for that one file alone.
            return fetch_whole(mirror, id, key, false);
        }
    }

    let mut mirror = mirror.lock().expect("mirror poisoned");
    // A project file the host served again may differ from the copy that
    // was parsed before, so that parse must go; a package's stands.
    if !is_package {
        mirror.sources.remove(key);
    }
    mirror.files.insert(key.to_string(), bytes.clone());
    Ok(bytes)
}

/// A host's whole-package answer to a package query that asked for `all`:
/// every file of the package, so that no file of it needs a query of its
/// own. An answer of another kind — the one file, from a host without
/// `all` — is `None`.
///
/// A leading NUL cannot open a UTF-8 source file, which is what tells
/// this answer apart from a single file's bytes. Then, little-endian: the
/// `u32` file count, and per file the `u32` path length, the path
/// (relative to the package root), the `u32` length and the bytes.
fn package_tree(answer: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    struct Cursor<'a>(&'a [u8]);
    impl<'a> Cursor<'a> {
        fn take(&mut self, len: usize) -> Option<&'a [u8]> {
            // The reference is copied out first: parts split from it then
            // keep its lifetime, not the borrow of this cursor.
            let rest = self.0;
            let (head, tail) = rest.split_at_checked(len)?;
            self.0 = tail;
            Some(head)
        }
        fn number(&mut self) -> Option<usize> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?) as usize)
        }
    }

    let mut cursor = Cursor(answer.strip_prefix(b"\0fleettree")?);
    let count = cursor.number()?;
    // The count is the host's word: do not reserve on it alone.
    let mut files = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let len = cursor.number()?;
        let path = String::from_utf8(cursor.take(len)?.to_vec()).ok()?;
        let len = cursor.number()?;
        let bytes = cursor.take(len)?.to_vec();
        files.push((path, bytes));
    }
    cursor.0.is_empty().then_some(files)
}

/// One file's bytes: the mirror's copy, else the host's (then mirrored).
fn load_bytes(mirror: &Mutex<Mirror>, id: FileId) -> FileResult<Bytes> {
    let key = file_id_path(id);
    let hit = mirror
        .lock()
        .expect("mirror poisoned")
        .files
        .get(&key)
        .cloned();
    match hit {
        Some(bytes) => Ok(bytes),
        None => fetch(mirror, id, &key),
    }
}

/// One file's parsed source: the mirror's, else a parse of its bytes —
/// which is what makes the next compile's re-import of the file free.
fn load_source(mirror: &Mutex<Mirror>, id: FileId) -> FileResult<Source> {
    let key = file_id_path(id);
    let hit = mirror
        .lock()
        .expect("mirror poisoned")
        .sources
        .get(&key)
        .cloned();
    if let Some(source) = hit {
        return Ok(source);
    }
    let bytes = load_bytes(mirror, id)?;
    let source = source_from_bytes(id, &bytes)?;
    mirror
        .lock()
        .expect("mirror poisoned")
        .sources
        .insert(key, source.clone());
    Ok(source)
}
