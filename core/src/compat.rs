//! Version-abstraction layer isolating Typst API differences across
//! compiler series (`0.15.x`, `0.14.x`, and future releases).
//!
//! All `#[cfg(feature = "typst_0_14")]` gates live here so `world.rs`,
//! `ide.rs`, `diag.rs`, `fonts.rs`, and `renderpool.rs` stay
//! version-agnostic.

#[cfg(not(feature = "typst_0_13"))]
use typst::LibraryExt as _;
#[cfg(not(feature = "typst_0_14"))]
use std::num::NonZeroUsize;

use ecow::EcoVec;
use typst::diag::{SourceDiagnostic, SourceResult};
#[cfg(not(feature = "typst_0_14"))]
use typst::introspection::Introspector as _;
use typst::layout::{Abs, Point};
use typst::foundations::Bytes;
#[cfg(not(feature = "typst_0_11"))]
use typst::syntax::Side;
use typst::syntax::{FileId, Source, Tag, VirtualPath};
#[cfg(not(feature = "typst_0_12"))]
use typst_ide::IdeWorld;
#[cfg(not(feature = "typst_0_11"))]
use typst_ide::Definition;
use typst_ide::{CompletionKind, Jump, Tooltip};

#[cfg(not(feature = "typst_0_14"))]
pub use typst::foundations::Duration as TodayOffset;
#[cfg(feature = "typst_0_14")]
pub type TodayOffset = i64;

#[cfg(not(feature = "typst_0_14"))]
pub use typst::introspection::PagedPosition;
#[cfg(feature = "typst_0_14")]
pub use typst::layout::Position as PagedPosition;

#[cfg(not(feature = "typst_0_14"))]
pub use typst::text::FontAxis;
#[cfg(feature = "typst_0_14")]
#[derive(serde::Deserialize)]
pub struct FontAxis {
    _tag: [u8; 4],
    _name: String,
    _min: f64,
    _def: f64,
    _max: f64,
    _step: f64,
}

#[cfg(not(feature = "typst_0_10"))]
pub use typst::syntax::package::{PackageSpec, PackageVersion};
#[cfg(feature = "typst_0_10")]
pub use typst::syntax::{PackageSpec, PackageVersion};

#[cfg(not(feature = "typst_0_14"))]
pub use typst_layout::{Page, PagedDocument};
#[cfg(all(feature = "typst_0_14", not(feature = "typst_0_12")))]
pub use typst::layout::{Page, PagedDocument};
#[cfg(all(feature = "typst_0_12", not(feature = "typst_0_10")))]
pub use typst::layout::Page;
#[cfg(feature = "typst_0_10")]
pub type Page = typst::layout::Frame;
#[cfg(feature = "typst_0_12")]
pub use typst::model::Document as PagedDocument;

/// Returns the [`typst::layout::Frame`] of a laid-out [`Page`].
#[inline]
pub fn page_frame(page: &Page) -> &typst::layout::Frame {
    #[cfg(not(feature = "typst_0_10"))]
    {
        &page.frame
    }
    #[cfg(feature = "typst_0_10")]
    {
        page
    }
}

/// Returns the 1-based page number of a laid-out [`Page`].
#[inline]
pub fn page_number(page: &Page, index: u32) -> u32 {
    #[cfg(not(feature = "typst_0_10"))]
    {
        let _ = index;
        page.number as u32
    }
    #[cfg(feature = "typst_0_10")]
    {
        let _ = page;
        index + 1
    }
}

#[cfg(not(feature = "typst_0_11"))]
pub use typst::utils::{hash128, LazyHash};
#[cfg(feature = "typst_0_11")]
pub use comemo::Prehashed as LazyHash;
#[cfg(feature = "typst_0_11")]
pub use typst::util::hash128;

/// Computes a page's layout fingerprint hash.
#[inline]
pub fn page_fingerprint(page: &Page) -> u128 {
    #[cfg(not(feature = "typst_0_11"))]
    {
        hash128(&(&page.frame, &page.fill))
    }
    #[cfg(feature = "typst_0_11")]
    {
        hash128(page_frame(page))
    }
}

/// Checks whether two pages share page-level metadata (fill).
#[inline]
pub fn same_page_meta(was: &Page, is: &Page) -> bool {
    #[cfg(not(feature = "typst_0_11"))]
    {
        was.fill == is.fill
    }
    #[cfg(feature = "typst_0_11")]
    {
        let _ = (was, is);
        true
    }
}

/// Checks whether two `FrameItem`s are equivalent for layout reuse detection.
pub fn same_frame_item(
    was: &typst::layout::FrameItem,
    is: &typst::layout::FrameItem,
    same_frame: fn(&typst::layout::Frame, &typst::layout::Frame) -> bool,
) -> bool {
    use typst::layout::FrameItem;
    match (was, is) {
        (FrameItem::Group(was), FrameItem::Group(is)) => same_frame(&was.frame, &is.frame),
        #[cfg(not(feature = "typst_0_11"))]
        (FrameItem::Tag(_), FrameItem::Tag(_)) => true,
        #[cfg(feature = "typst_0_11")]
        (FrameItem::Meta(_, _), FrameItem::Meta(_, _)) => true,
        (FrameItem::Text(was), FrameItem::Text(is)) => {
            #[cfg(not(feature = "typst_0_10"))]
            let stroke_eq = was.stroke == is.stroke;
            #[cfg(feature = "typst_0_10")]
            let stroke_eq = true;
            #[cfg(not(feature = "typst_0_11"))]
            let region_eq = was.region == is.region;
            #[cfg(feature = "typst_0_11")]
            let region_eq = true;
            was.font == is.font
                && was.size == is.size
                && was.fill == is.fill
                && stroke_eq
                && was.lang == is.lang
                && region_eq
                && was.text == is.text
        }
        _ => hash128(was) == hash128(is),
    }
}

/// Evicts old entries from Typst's memoization cache.
#[inline]
pub fn evict_cache(keep: usize) {
    #[cfg(not(feature = "typst_0_12"))]
    typst::comemo::evict(keep);
    #[cfg(feature = "typst_0_12")]
    comemo::evict(keep);
}

/// Converts a `today(offset)` argument to whole seconds for the host
/// date query.
#[inline]
pub fn today_offset_seconds(offset: Option<TodayOffset>) -> Option<i64> {
    #[cfg(not(feature = "typst_0_14"))]
    {
        offset
            .as_ref()
            .map(|duration| duration.seconds())
            .filter(|seconds| seconds.is_finite() && seconds.fract() == 0.0)
            .map(|seconds| seconds as i64)
    }
    #[cfg(feature = "typst_0_14")]
    {
        offset.map(|hours| hours * 3600)
    }
}

/// Constructs a project-rooted [`FileId`] from a relative path.
#[inline]
pub fn project_file_id(path: &str) -> Option<FileId> {
    #[cfg(not(feature = "typst_0_14"))]
    {
        let vpath = VirtualPath::new(path).ok()?;
        Some(FileId::new(typst::syntax::RootedPath::new(
            typst::syntax::VirtualRoot::Project,
            vpath,
        )))
    }
    #[cfg(feature = "typst_0_14")]
    {
        Some(FileId::new(None, VirtualPath::new(path)))
    }
}

/// Returns the host-facing path of a [`FileId`] (plain project paths, or
/// `@namespace/name:version/file` for packages).
#[inline]
pub fn file_id_path(id: FileId) -> String {
    #[cfg(not(feature = "typst_0_14"))]
    match id.root() {
        typst::syntax::VirtualRoot::Project => id.vpath().get_without_slash().to_string(),
        typst::syntax::VirtualRoot::Package(package) => {
            format!("{package}/{}", id.vpath().get_without_slash())
        }
    }
    #[cfg(feature = "typst_0_14")]
    {
        let rel = id.vpath().as_rootless_path().to_string_lossy();
        match id.package() {
            None => rel.into_owned(),
            Some(package) => format!("{package}/{rel}"),
        }
    }
}

/// Returns whether a [`FileId`] points into an external package.
#[inline]
pub fn is_package_file(id: FileId) -> bool {
    #[cfg(not(feature = "typst_0_14"))]
    {
        matches!(id.root(), typst::syntax::VirtualRoot::Package(_))
    }
    #[cfg(feature = "typst_0_14")]
    {
        id.package().is_some()
    }
}

/// Builds a [`typst::text::FontInfo`] from scanned metadata.
#[inline]
pub fn make_font_info(
    family: String,
    variant: typst::text::FontVariant,
    flags: typst::text::FontFlags,
    axes: Vec<FontAxis>,
    coverage: typst::text::Coverage,
) -> typst::text::FontInfo {
    #[cfg(not(feature = "typst_0_14"))]
    {
        typst::text::FontInfo {
            family,
            variant,
            flags,
            axes,
            coverage,
        }
    }
    #[cfg(feature = "typst_0_14")]
    {
        let _ = axes;
        typst::text::FontInfo {
            family,
            variant,
            flags,
            coverage,
        }
    }
}

/// Extracts plain-text hint strings from a [`SourceDiagnostic`].
#[inline]
pub fn diag_hints(diagnostic: &SourceDiagnostic) -> Vec<String> {
    #[cfg(not(feature = "typst_0_14"))]
    {
        diagnostic.hints.iter().map(|h| h.v.to_string()).collect()
    }
    #[cfg(feature = "typst_0_14")]
    {
        diagnostic.hints.iter().map(|h| h.to_string()).collect()
    }
}

/// Extracts the rootless file path from a [`SourceDiagnostic`]'s span.
#[inline]
pub fn diag_file(diagnostic: &SourceDiagnostic) -> Option<String> {
    #[cfg(not(feature = "typst_0_14"))]
    match diagnostic.span.get() {
        typst::syntax::DiagSpanKind::Detached => None,
        typst::syntax::DiagSpanKind::Number { id, .. }
        | typst::syntax::DiagSpanKind::Range { id, .. } => {
            Some(id.vpath().get_without_slash().to_string())
        }
    }
    #[cfg(feature = "typst_0_14")]
    diagnostic
        .span
        .id()
        .map(|id| id.vpath().as_rootless_path().to_string_lossy().into_owned())
}

/// Returns the laid-out pages slice of a [`PagedDocument`].
#[inline]
pub fn doc_pages(doc: &PagedDocument) -> &[Page] {
    #[cfg(not(feature = "typst_0_14"))]
    {
        doc.pages()
    }
    #[cfg(feature = "typst_0_14")]
    {
        &doc.pages
    }
}

/// Queries a unique label in a compiled [`PagedDocument`].
#[inline]
pub fn query_label(doc: &PagedDocument, label: typst::foundations::Label) -> Option<typst::foundations::Content> {
    #[cfg(not(feature = "typst_0_14"))]
    {
        doc.introspector().query_label(label).ok().cloned()
    }
    #[cfg(all(feature = "typst_0_14", not(feature = "typst_0_10")))]
    {
        doc.introspector.query_label(label).ok().cloned()
    }
    #[cfg(feature = "typst_0_10")]
    {
        doc.introspector.query_label(label).ok().map(|c| (**c).clone())
    }
}

/// Queries all elements matching `selector` in a compiled [`PagedDocument`].
#[inline]
pub fn query_selector(
    doc: &PagedDocument,
    selector: &typst::foundations::Selector,
) -> EcoVec<typst::foundations::Content> {
    #[cfg(not(feature = "typst_0_14"))]
    {
        doc.introspector().query(selector)
    }
    #[cfg(all(feature = "typst_0_14", not(feature = "typst_0_10")))]
    {
        doc.introspector.query(selector)
    }
    #[cfg(feature = "typst_0_10")]
    {
        doc.introspector
            .query(selector)
            .into_iter()
            .map(|c| (*c).clone())
            .collect()
    }
}

/// Resolves the laid-out [`PagedPosition`] of a [`typst::introspection::Location`].
#[inline]
pub fn introspector_position(
    doc: &PagedDocument,
    location: typst::introspection::Location,
) -> Option<PagedPosition> {
    #[cfg(not(feature = "typst_0_14"))]
    {
        doc.introspector().position(location)
    }
    #[cfg(feature = "typst_0_14")]
    {
        Some(doc.introspector.position(location))
    }
}

/// Renders one [`Page`] into raw RGBA bytes `(width, height, rgba)`.
#[inline]
pub fn render_rgba(page: &Page, pixel_per_pt: f32) -> (u32, u32, Vec<u8>) {
    #[cfg(not(feature = "typst_0_14"))]
    let pixmap = typst_render::render(
        page,
        &typst_render::RenderOptions {
            pixel_per_pt: typst::utils::Scalar::new(pixel_per_pt as f64),
            render_bleed: false,
        },
    );
    #[cfg(all(feature = "typst_0_14", not(feature = "typst_0_11")))]
    let pixmap = typst_render::render(page, pixel_per_pt);
    #[cfg(feature = "typst_0_11")]
    let pixmap = typst_render::render(page_frame(page), pixel_per_pt, typst::visualize::Color::WHITE);
    (pixmap.width(), pixmap.height(), pixmap.take())
}

/// Renders one [`Page`] and encodes it to PNG bytes, using `encode_opaque`
/// when all pixels have alpha == 255.
#[inline]
pub fn render_and_encode_png(
    page: &Page,
    pixel_per_pt: f32,
    encode_opaque: impl FnOnce(u32, u32, &[u8]) -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    #[cfg(not(feature = "typst_0_14"))]
    let pixmap = typst_render::render(
        page,
        &typst_render::RenderOptions {
            pixel_per_pt: typst::utils::Scalar::new(pixel_per_pt as f64),
            render_bleed: false,
        },
    );
    #[cfg(all(feature = "typst_0_14", not(feature = "typst_0_11")))]
    let pixmap = typst_render::render(page, pixel_per_pt);
    #[cfg(feature = "typst_0_11")]
    let pixmap = typst_render::render(page_frame(page), pixel_per_pt, typst::visualize::Color::WHITE);

    let opaque = pixmap.data().chunks_exact(4).all(|pixel| pixel[3] == 255);
    if !opaque {
        pixmap
            .encode_png()
            .map_err(|error| format!("png encode failed: {error}"))
    } else {
        encode_opaque(pixmap.width(), pixmap.height(), pixmap.data())
    }
}

/// Exports one [`Page`] to an SVG string.
#[inline]
pub fn export_svg(page: &Page, pretty: bool) -> String {
    #[cfg(not(feature = "typst_0_14"))]
    {
        typst_svg::svg(
            page,
            &typst_svg::SvgOptions {
                render_bleed: false,
                pretty,
            },
        )
    }
    #[cfg(all(feature = "typst_0_14", not(feature = "typst_0_11")))]
    {
        let _ = pretty;
        typst_svg::svg(page)
    }
    #[cfg(feature = "typst_0_11")]
    {
        let _ = pretty;
        typst_svg::svg(page_frame(page))
    }
}

#[cfg(all(feature = "html", not(feature = "typst_0_13")))]
pub use typst_html::HtmlDocument;
#[cfg(all(feature = "html", feature = "typst_0_13"))]
pub use typst::html::HtmlDocument;

/// Builds a default [`typst::Library`].
#[inline]
pub fn build_library(html: bool) -> typst::Library {
    #[cfg(not(feature = "typst_0_13"))]
    {
        if html {
            typst::Library::builder()
                .with_features([typst::Feature::Html].into_iter().collect())
                .build()
        } else {
            typst::Library::builder().build()
        }
    }
    #[cfg(all(feature = "typst_0_13", feature = "html"))]
    {
        if html {
            typst::Library::builder()
                .with_features([typst::Feature::Html].into_iter().collect())
                .build()
        } else {
            typst::Library::default()
        }
    }
    #[cfg(not(feature = "html"))]
    {
        let _ = html;
        typst::Library::default()
    }
}

/// Clears/enables/disables `typst_timing` if supported.
#[inline]
pub fn timing_reset() {
    #[cfg(feature = "timing")]
    if typst_timing::is_enabled() {
        #[cfg(not(feature = "typst_0_13"))]
        typst_timing::disable();
        typst_timing::clear();
    }
}

#[inline]
pub fn timing_start() {
    #[cfg(feature = "timing")]
    {
        typst_timing::clear();
        typst_timing::enable();
    }
}

#[inline]
pub fn timing_stop_export(mut f: impl FnMut(&mut Vec<u8>)) {
    #[cfg(feature = "timing")]
    {
        #[cfg(not(feature = "typst_0_13"))]
        typst_timing::disable();
        let mut trace = Vec::new();
        typst_timing::export_json(&mut trace, |_| (String::new(), 0)).ok();
        f(&mut trace);
    }
    #[cfg(not(feature = "timing"))]
    {
        let mut trace = Vec::new();
        f(&mut trace);
    }
}

/// Returns the heading element's selector.
#[inline]
pub fn heading_selector() -> typst::foundations::Selector {
    use typst::foundations::NativeElement as _;
    #[cfg(not(feature = "typst_0_13"))]
    {
        typst::model::HeadingElem::ELEM.select()
    }
    #[cfg(feature = "typst_0_13")]
    {
        typst::model::HeadingElem::elem().select()
    }
}

/// Wraps a `Vec<u8>` into Typst [`Bytes`].
#[inline]
pub fn bytes_from_vec(data: Vec<u8>) -> Bytes {
    #[cfg(not(feature = "typst_0_12"))]
    {
        Bytes::new(data)
    }
    #[cfg(feature = "typst_0_12")]
    {
        Bytes::from(data)
    }
}

/// Compiles `world` into `(output, warnings)`.
#[inline]
pub fn compile_paged(
    world: &crate::world::WorldView,
) -> (SourceResult<PagedDocument>, EcoVec<SourceDiagnostic>) {
    #[cfg(not(feature = "typst_0_12"))]
    {
        let warned = typst::compile::<PagedDocument>(world);
        (warned.output, warned.warnings)
    }
    #[cfg(all(feature = "typst_0_12", not(feature = "typst_0_11")))]
    {
        let warned = typst::compile(world);
        (warned.output, warned.warnings)
    }
    #[cfg(feature = "typst_0_11")]
    {
        let mut tracer = typst::eval::Tracer::new();
        let output = typst::compile(world, &mut tracer);
        (output, tracer.warnings())
    }
}

/// Extracts `(outlined, plain_text_title)` from a heading element.
#[inline]
pub fn heading_outlined_and_title(
    elem: &typst::foundations::Content,
    outlinable: &dyn typst::model::Outlinable,
) -> Option<(bool, String)> {
    #[cfg(not(feature = "typst_0_12"))]
    {
        let heading = elem.to_packed::<typst::model::HeadingElem>()?;
        Some((outlinable.outlined(), heading.body.plain_text().to_string()))
    }
    #[cfg(all(feature = "typst_0_12", not(feature = "typst_0_10")))]
    {
        let _ = outlinable;
        let heading = elem.to_packed::<typst::model::HeadingElem>()?;
        Some((
            heading.outlined(typst::foundations::StyleChain::default()),
            heading.body.plain_text().to_string(),
        ))
    }
    #[cfg(feature = "typst_0_10")]
    {
        let _ = outlinable;
        let heading = elem.to::<typst::model::HeadingElem>()?;
        Some((
            heading.outlined(typst::foundations::StyleChain::default()),
            heading.body().plain_text().to_string(),
        ))
    }
}

/// Extracts the value from a `MetadataElem` content node.
#[inline]
pub fn metadata_value(content: &typst::foundations::Content) -> Option<typst::foundations::Value> {
    #[cfg(not(feature = "typst_0_10"))]
    {
        Some(content.to_packed::<typst::introspection::MetadataElem>()?.value.clone())
    }
    #[cfg(feature = "typst_0_10")]
    {
        Some(content.to::<typst::introspection::MetadataElem>()?.value().clone())
    }
}

/// Interns a label name into a [`typst::foundations::Label`].
#[inline]
pub fn intern_label(name: &str) -> typst::foundations::Label {
    #[cfg(not(feature = "typst_0_13"))]
    {
        let pico = typst::utils::PicoStr::intern(name);
        typst::foundations::Label::new(pico).expect("label name is non-empty")
    }
    #[cfg(all(feature = "typst_0_13", not(feature = "typst_0_12")))]
    {
        let pico = typst::utils::PicoStr::intern(name);
        typst::foundations::Label::new(pico)
    }
    #[cfg(feature = "typst_0_12")]
    {
        typst::foundations::Label::new(name)
    }
}

/// Extracts the plain string name of a [`typst::foundations::Label`].
#[inline]
pub fn label_name(label: typst::foundations::Label) -> String {
    #[cfg(not(feature = "typst_0_12"))]
    {
        label.resolve().to_string()
    }
    #[cfg(feature = "typst_0_12")]
    {
        label.as_str().to_string()
    }
}

/// Maps a [`CompletionKind`] to its host-facing string.
#[inline]
pub fn completion_kind(kind: &CompletionKind) -> &'static str {
    match kind {
        CompletionKind::Syntax => "syntax",
        CompletionKind::Func => "func",
        CompletionKind::Type => "type",
        CompletionKind::Param => "param",
        CompletionKind::Constant => "constant",
        #[cfg(not(feature = "typst_0_12"))]
        CompletionKind::Path => "path",
        #[cfg(not(feature = "typst_0_12"))]
        CompletionKind::Package => "package",
        #[cfg(not(feature = "typst_0_12"))]
        CompletionKind::Label => "label",
        #[cfg(not(feature = "typst_0_12"))]
        CompletionKind::Font => "font",
        CompletionKind::Symbol(_) => "symbol",
    }
}

/// Normalizes a `Jump` into a version-agnostic enum.
pub enum CompatJump {
    File(FileId, usize),
    Url(String),
    Position(PagedPosition),
}

#[inline]
pub fn classify_jump(jump: Jump) -> CompatJump {
    match jump {
        #[cfg(not(feature = "typst_0_12"))]
        Jump::File(id, offset) => CompatJump::File(id, offset),
        #[cfg(feature = "typst_0_12")]
        Jump::Source(id, offset) => CompatJump::File(id, offset),
        Jump::Url(url) => CompatJump::Url(url.to_string()),
        Jump::Position(pos) => CompatJump::Position(pos),
    }
}

/// Compiles `world` to HTML and renders it to a string.
pub fn compile_html(
    world: &crate::world::WorldView,
) -> (Option<String>, Vec<crate::diag::Diagnostic>) {
    #[cfg(feature = "html")]
    {
        let typst::diag::Warned { output, warnings } = typst::compile::<HtmlDocument>(world);
        let mut diagnostics = crate::diag::convert(world, &output, &warnings);
        let html = match output {
            Ok(document) => {
                #[cfg(not(feature = "typst_0_14"))]
                let res = typst_html::html(&document, &typst_html::HtmlOptions { pretty: false });
                #[cfg(feature = "typst_0_14")]
                let res = typst_html::html(&document);
                match res {
                    Ok(text) => Some(text),
                    Err(errors) => {
                        diagnostics.push(crate::diag::Diagnostic {
                            severity: "error",
                            message: errors
                                .iter()
                                .map(|d| d.message.to_string())
                                .collect::<Vec<_>>()
                                .join("; "),
                            file: None,
                            start: None,
                            end: None,
                            hints: Vec::new(),
                        });
                        None
                    }
                }
            }
            Err(_) => None,
        };
        (html, diagnostics)
    }
    #[cfg(not(feature = "html"))]
    {
        let _ = world;
        (
            None,
            vec![crate::diag::Diagnostic {
                severity: "error",
                message: "HTML export requires Typst 0.13.0 or newer".to_string(),
                file: None,
                start: None,
                end: None,
                hints: Vec::new(),
            }],
        )
    }
}

/// Parses an export page selector (`"1,3-5"`, `"2"`, `"3-"`, `"-5"`) into
/// typst's one-indexed `PageRanges`.
#[cfg(not(feature = "typst_0_11"))]
fn parse_page_ranges(spec: &str) -> Result<typst::layout::PageRanges, String> {
    let mut ranges = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let bound = |raw: &str| -> Result<Option<NonZeroUsize>, String> {
            if raw.is_empty() {
                return Ok(None);
            }
            let value: usize = raw
                .trim()
                .parse()
                .map_err(|_| format!("invalid page number `{raw}`"))?;
            NonZeroUsize::try_from(value)
                .map(Some)
                .map_err(|_| "page numbers start at 1".to_string())
        };
        let range = match part.split_once('-') {
            Some((start, end)) => bound(start)?..=bound(end)?,
            None => {
                let page = bound(part)?;
                page..=page
            }
        };
        ranges.push(range);
    }
    if ranges.is_empty() {
        return Err("empty page selector".into());
    }
    Ok(typst::layout::PageRanges::new(ranges))
}

#[cfg(not(feature = "typst_0_11"))]
/// Parses host PDF standard strings into `(standards, needs_date)`.
pub fn parse_pdf_standards(standards: &[String]) -> (Vec<typst_pdf::PdfStandard>, bool) {
    let mut list = Vec::with_capacity(standards.len());
    for name in standards {
        #[cfg(not(feature = "typst_0_13"))]
        let std = match name.as_str() {
            "1.4" => typst_pdf::PdfStandard::V_1_4,
            "1.5" => typst_pdf::PdfStandard::V_1_5,
            "1.6" => typst_pdf::PdfStandard::V_1_6,
            "1.7" | "v17" => typst_pdf::PdfStandard::V_1_7,
            "2.0" => typst_pdf::PdfStandard::V_2_0,
            "a-1b" => typst_pdf::PdfStandard::A_1b,
            "a-1a" => typst_pdf::PdfStandard::A_1a,
            "a-2b" | "a2b" => typst_pdf::PdfStandard::A_2b,
            "a-2u" => typst_pdf::PdfStandard::A_2u,
            "a-2a" => typst_pdf::PdfStandard::A_2a,
            "a-3b" | "a3b" => typst_pdf::PdfStandard::A_3b,
            "a-3u" => typst_pdf::PdfStandard::A_3u,
            "a-3a" => typst_pdf::PdfStandard::A_3a,
            "a-4" => typst_pdf::PdfStandard::A_4,
            "a-4f" => typst_pdf::PdfStandard::A_4f,
            "a-4e" => typst_pdf::PdfStandard::A_4e,
            "ua-1" => typst_pdf::PdfStandard::Ua_1,
            _ => continue,
        };
        #[cfg(all(feature = "typst_0_13", not(feature = "typst_0_12")))]
        let std = match name.as_str() {
            "1.7" | "v17" => typst_pdf::PdfStandard::V_1_7,
            "a-2b" | "a2b" => typst_pdf::PdfStandard::A_2b,
            "a-3b" | "a3b" => typst_pdf::PdfStandard::A_3b,
            _ => continue,
        };
        #[cfg(feature = "typst_0_12")]
        let std = match name.as_str() {
            "1.7" | "v17" => typst_pdf::PdfStandard::V_1_7,
            "a-2b" | "a2b" => typst_pdf::PdfStandard::A_2b,
            _ => continue,
        };
        list.push(std);
    }
    let needs_date = list.iter().any(|standard| {
        #[cfg(not(feature = "typst_0_13"))]
        {
            !matches!(
                standard,
                typst_pdf::PdfStandard::V_1_4
                    | typst_pdf::PdfStandard::V_1_5
                    | typst_pdf::PdfStandard::V_1_6
                    | typst_pdf::PdfStandard::V_1_7
                    | typst_pdf::PdfStandard::V_2_0
            )
        }
        #[cfg(all(feature = "typst_0_13", not(feature = "typst_0_12")))]
        {
            matches!(
                standard,
                typst_pdf::PdfStandard::A_2b | typst_pdf::PdfStandard::A_3b
            )
        }
        #[cfg(feature = "typst_0_12")]
        {
            matches!(standard, typst_pdf::PdfStandard::A_2b)
        }
    });
    (list, needs_date)
}

/// Exports a compiled [`PagedDocument`] to PDF bytes.
pub fn export_pdf(
    doc: &PagedDocument,
    pages: Option<&str>,
    standards: &[String],
    tagged: bool,
    pretty: bool,
    timestamp: impl FnOnce() -> Option<typst::foundations::Datetime>,
) -> Result<SourceResult<Vec<u8>>, String> {
    #[cfg(not(feature = "typst_0_11"))]
    {
        let page_ranges = pages
            .filter(|spec| !spec.trim().is_empty())
            .map(parse_page_ranges)
            .transpose()?;
        let (list, needs_date) = parse_pdf_standards(standards);
        let timestamp = if needs_date { timestamp() } else { None };
        #[cfg(not(feature = "typst_0_14"))]
        let standards = typst_pdf::PdfStandards::new(&list).map_err(|e| e.message().to_string())?;
        #[cfg(feature = "typst_0_14")]
        let standards = typst_pdf::PdfStandards::new(&list).map_err(|e| e.to_string())?;

        #[cfg(not(feature = "typst_0_14"))]
        let options = typst_pdf::PdfOptions {
            ident: typst::foundations::Smart::Auto,
            creator: typst::foundations::Smart::Auto,
            timestamp: timestamp.map(typst_pdf::Timestamp::new_utc),
            page_ranges,
            standards,
            tagged,
            pretty,
        };
        #[cfg(all(feature = "typst_0_14", not(feature = "typst_0_13")))]
        let options = {
            let _ = pretty;
            typst_pdf::PdfOptions {
                ident: typst::foundations::Smart::Auto,
                timestamp: timestamp.map(typst_pdf::Timestamp::new_utc),
                page_ranges,
                standards,
                tagged,
            }
        };
        #[cfg(all(feature = "typst_0_13", not(feature = "typst_0_12")))]
        let options = {
            let _ = (tagged, pretty);
            typst_pdf::PdfOptions {
                ident: typst::foundations::Smart::Auto,
                timestamp: timestamp.map(typst_pdf::Timestamp::new_utc),
                page_ranges,
                standards,
            }
        };
        #[cfg(feature = "typst_0_12")]
        let options = {
            let _ = (tagged, pretty);
            typst_pdf::PdfOptions {
                ident: typst::foundations::Smart::Auto,
                timestamp,
                page_ranges,
                standards,
            }
        };
        Ok(typst_pdf::pdf(doc, &options))
    }
    #[cfg(all(feature = "typst_0_11", not(feature = "typst_0_10")))]
    {
        let _ = (pages, standards, tagged, pretty, timestamp);
        Ok(Ok(typst_pdf::pdf(doc, typst::foundations::Smart::Auto, None)))
    }
    #[cfg(feature = "typst_0_10")]
    {
        let _ = (pages, standards, tagged, pretty, timestamp);
        Ok(Ok(typst_pdf::pdf(doc, None, None)))
    }
}

/// Maps a syntax [`Tag`] to the host's 21-entry `TAG_NAMES` index.
#[inline]
pub fn tag_index(tag: Tag) -> u32 {
    match tag {
        Tag::Comment => 0,
        Tag::Punctuation => 1,
        Tag::Escape => 2,
        Tag::Strong => 3,
        Tag::Emph => 4,
        Tag::Link => 5,
        Tag::Raw => 6,
        Tag::Label => 7,
        Tag::Ref => 8,
        Tag::Heading => 9,
        Tag::ListMarker => 10,
        Tag::ListTerm => 11,
        #[cfg(not(feature = "typst_0_14"))]
        Tag::MathDelimiter | Tag::MathGroupingParens => 12,
        #[cfg(feature = "typst_0_14")]
        Tag::MathDelimiter => 12,
        Tag::MathOperator => 13,
        Tag::Keyword => 14,
        Tag::Operator => 15,
        Tag::Number => 16,
        Tag::String => 17,
        Tag::Function => 18,
        Tag::Interpolated => 19,
        Tag::Error => 20,
    }
}

/// Computes hover tooltip for `(source, cursor, side)`.
#[inline]
pub fn ide_tooltip(
    world: &crate::world::WorldView,
    doc: Option<&PagedDocument>,
    source: &Source,
    cursor: usize,
    side: i8,
) -> Option<Tooltip> {
    #[cfg(not(feature = "typst_0_11"))]
    {
        let side = if side < 0 { Side::Before } else { Side::After };
        typst_ide::tooltip(world, doc, source, cursor, side)
    }
    #[cfg(feature = "typst_0_11")]
    {
        let _ = side;
        typst_ide::tooltip(world, doc, source, cursor)
    }
}

/// Resolves a go-to-definition target for `(source, cursor, side)`.
#[inline]
pub fn ide_definition(
    world: &crate::world::WorldView,
    doc: Option<&PagedDocument>,
    source: &Source,
    cursor: usize,
    side: i8,
) -> Option<(Option<FileId>, Option<typst::syntax::Span>)> {
    #[cfg(not(feature = "typst_0_12"))]
    {
        let side = if side < 0 { Side::Before } else { Side::After };
        let definition = typst_ide::definition(world, doc, source, cursor, side)?;
        match definition {
            Definition::Span(span) => Some((span.id(), Some(span))),
            #[cfg(not(feature = "typst_0_14"))]
            Definition::File(id) => Some((Some(id), None)),
            Definition::Std(_) => None,
        }
    }
    #[cfg(all(feature = "typst_0_12", not(feature = "typst_0_11")))]
    {
        let side = if side < 0 { Side::Before } else { Side::After };
        let definition = typst_ide::definition(world, doc, source, cursor, side)?;
        let id = definition.span.id()?;
        Some((Some(id), Some(definition.span)))
    }
    #[cfg(feature = "typst_0_11")]
    {
        let _ = (world, doc, source, cursor, side);
        None
    }
}

/// Performs a click-to-source jump on a [`PagedDocument`].
#[inline]
pub fn ide_jump_from_click(
    world: &crate::world::WorldView,
    doc: &PagedDocument,
    page: u32,
    x: f64,
    y: f64,
) -> Option<Jump> {
    #[cfg(not(feature = "typst_0_14"))]
    {
        let _: &dyn IdeWorld = world;
        let position = PagedPosition {
            page: NonZeroUsize::new(page as usize + 1)?,
            point: Point::new(Abs::pt(x), Abs::pt(y)),
        };
        typst_ide::jump_from_click(world, doc, &position)
    }
    #[cfg(all(feature = "typst_0_14", not(feature = "typst_0_12")))]
    {
        let _: &dyn IdeWorld = world;
        let page_ref = doc.pages.get(page as usize)?;
        typst_ide::jump_from_click(world, doc, &page_ref.frame, Point::new(Abs::pt(x), Abs::pt(y)))
    }
    #[cfg(feature = "typst_0_12")]
    {
        let page_ref = doc.pages.get(page as usize)?;
        typst_ide::jump_from_click(
            world,
            doc,
            page_frame(page_ref),
            Point::new(Abs::pt(x), Abs::pt(y)),
        )
    }
}
