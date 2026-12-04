//! IDE feature layer: syntax highlighting, spellcheck tokenization,
//! autocomplete, hover tooltips, go-to-definition, click/cursor jumps,
//! and referenceable labels. Port of the engine's `ide.rs` onto the
//! fleet state: every op rebuilds a borrowed world view from the last
//! compile's configuration and reads the cached layout — it never
//! mutates state and never recompiles.
//!
//! Every cursor or range crossing the JSON boundary is a UTF-16
//! code-unit offset (CodeMirror positions); byte offsets never leak.

use serde::Serialize;
use typst::foundations::{Repr, Value};
use typst::syntax::{FileId, LinkedNode, Source, SyntaxKind};
use typst::WorldExt as _;
use typst_ide::{CompletionKind, Jump, Tooltip};

use crate::compat::{self, tag_index, CompatJump, PagedPosition};
use crate::world::State;

/// The completion-kind strings the host's completion menu understands (it
/// keys ordering/boosting on exactly these).
fn completion_kind(kind: &CompletionKind) -> &'static str {
    compat::completion_kind(kind)
}

// ------------------------------------------------- path normalization

/// Resolves a project path to its file id (the engine's
/// `normalize_project_path` contract).
pub(crate) fn project_file_id(input: &str) -> Option<FileId> {
    let normalized = normalize_project_path(input)?;
    compat::project_file_id(normalized.as_str())
}

/// Project paths are relative, slash-separated, never empty, and collapse
/// `.`/`..` segments; anything else is rejected.
fn normalize_project_path(input: &str) -> Option<String> {
    if input.trim().is_empty() || input.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for component in input.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return None;
                }
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

// --------------------------------------------------------- utf-16 mapping

/// Byte offset -> UTF-16 code units. Clamps to the nearest lower char
/// boundary so mid-char input stays in range.
fn byte_to_utf16(text: &str, byte: usize) -> u32 {
    let mut end = byte.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].chars().map(char::len_utf16).sum::<usize>() as u32
}

/// UTF-16 code units -> byte offset. Clamps to the source length.
fn utf16_to_byte(text: &str, utf16: u32) -> usize {
    let mut units = 0usize;
    for (offset, ch) in text.char_indices() {
        if units >= utf16 as usize {
            return offset;
        }
        units += ch.len_utf16();
    }
    text.len()
}

/// Resolves a project path to its file id and cached source.
fn source_for_path(state: &State, path: &str) -> Option<(FileId, Source)> {
    let id = project_file_id(path)?;
    let source = state.cached_source(id)?;
    Some((id, source))
}

// ---------------------------------------------------------- highlighting

/// Flat `[start, end, tag-index]` triples, UTF-16 offsets, document order.
///
/// Walks the syntax tree top-down; the first tagged ancestor covers its
/// whole range and the walk does not descend into it, so ranges are
/// non-overlapping and ordered — exactly what the host's
/// `RangeSetBuilder` accepts.
pub fn highlight(state: &State, path: &str) -> Option<Vec<u32>> {
    let (_, source) = source_for_path(state, path)?;
    let mut byte_ranges: Vec<(usize, usize, u32)> = Vec::new();
    collect_highlight_ranges(&LinkedNode::new(source.root()), &mut byte_ranges);

    // One linear pass converts every byte offset to UTF-16 units: the
    // ranges are document-ordered, so the moving cursor never revisits.
    let text = source.text();
    let mut out = Vec::with_capacity(byte_ranges.len() * 3);
    let mut walked_units = 0usize;
    let mut walked_bytes = 0usize;
    for (start, end, tag) in byte_ranges {
        for ch in text[walked_bytes..start].chars() {
            walked_units += ch.len_utf16();
        }
        let start_units = walked_units;
        for ch in text[start..end].chars() {
            walked_units += ch.len_utf16();
        }
        walked_bytes = end;
        out.push(start_units as u32);
        out.push(walked_units as u32);
        out.push(tag);
    }
    Some(out)
}

/// Depth-first walk emitting the first tagged node per subtree.
fn collect_highlight_ranges(node: &LinkedNode<'_>, out: &mut Vec<(usize, usize, u32)>) {
    for child in node.children() {
        match typst::syntax::highlight(&child) {
            Some(tag) => {
                let range = child.range();
                out.push((range.start, range.end, tag_index(tag)));
            }
            None => collect_highlight_ranges(&child, out),
        }
    }
}

// ------------------------------------------------------ spellcheck words

/// Flat `[start, end]` UTF-16 pairs of prose words in document order.
///
/// Words are alphanumeric runs (allowing internal apostrophes/hyphens)
/// containing at least one letter, harvested from markup text nodes so
/// code, labels, and math stay out of the squiggles.
pub fn spellcheck_tokenize(state: &State, path: &str) -> Option<Vec<u32>> {
    let (_, source) = source_for_path(state, path)?;
    let text = source.text();

    let mut text_ranges: Vec<(usize, usize)> = Vec::new();
    collect_text_ranges(&LinkedNode::new(source.root()), &mut text_ranges);

    let mut out = Vec::new();
    let mut units_before = 0usize;
    let mut bytes_before = 0usize;
    for (node_start, node_end) in text_ranges {
        // Advance the unit cursor to the node start in one sweep.
        for ch in text[bytes_before..node_start].chars() {
            units_before += ch.len_utf16();
        }
        bytes_before = node_start;

        let node_text = &text[node_start..node_end];
        let mut word: Option<(usize, usize)> = None;
        for (idx, ch) in node_text.char_indices() {
            if ch.is_alphanumeric() || ch == '\'' || ch == '’' || ch == '-' {
                if word.is_none() {
                    word = Some((idx, idx));
                }
                word = word.map(|(start, _)| (start, idx + ch.len_utf8()));
            } else {
                flush_word(&mut word, node_text, units_before, &mut out);
            }
        }
        flush_word(&mut word, node_text, units_before, &mut out);
    }
    Some(out)
}

/// Emits one pending word range (UTF-16) if any, then clears it.
fn flush_word(
    word: &mut Option<(usize, usize)>,
    node_text: &str,
    units_before: usize,
    out: &mut Vec<u32>,
) {
    if let Some((start, end)) = *word {
        // A word run must contain at least one letter; pure numbers
        // (including 2024-05-01 style dates) are never misspellings.
        if node_text[start..end].chars().any(char::is_alphabetic) {
            let start_units = units_before
                + node_text[..start]
                    .chars()
                    .map(char::len_utf16)
                    .sum::<usize>();
            let end_units = start_units
                + node_text[start..end]
                    .chars()
                    .map(char::len_utf16)
                    .sum::<usize>();
            out.push(start_units as u32);
            out.push(end_units as u32);
        }
    }
    *word = None;
}

/// Byte ranges of markup text leaves, in document order.
fn collect_text_ranges(node: &LinkedNode<'_>, out: &mut Vec<(usize, usize)>) {
    if node.kind() == SyntaxKind::Text {
        let range = node.range();
        if range.end > range.start {
            out.push((range.start, range.end));
        }
        return;
    }
    for child in node.children() {
        collect_text_ranges(&child, out);
    }
}

// --------------------------------------------------------- autocomplete

/// One completion suggestion (the engine's `completion` record).
#[derive(Serialize)]
pub struct Completion {
    pub kind: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apply: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Autocomplete suggestions at a cursor. `from` is the replacement start,
/// a UTF-16 offset like every cursor crossing this boundary.
#[derive(Serialize)]
pub struct AutocompleteResult {
    pub from: u32,
    pub completions: Vec<Completion>,
}

pub fn autocomplete(
    state: &State,
    path: &str,
    cursor: u32,
    explicit: bool,
) -> Option<AutocompleteResult> {
    let (world, cached) = state.ide_parts()?;
    let (_, source) = source_for_path(state, path)?;
    let byte = utf16_to_byte(source.text(), cursor);
    let (from, completions) =
        typst_ide::autocomplete(&world, Some(cached.doc.as_ref()), &source, byte, explicit)?;
    Some(AutocompleteResult {
        from: byte_to_utf16(source.text(), from),
        completions: completions
            .into_iter()
            .map(|completion| Completion {
                kind: completion_kind(&completion.kind).to_string(),
                label: completion.label.to_string(),
                apply: completion.apply.map(|apply| apply.to_string()),
                detail: completion.detail.map(|detail| detail.to_string()),
            })
            .collect(),
    })
}

// --------------------------------------------------------------- tooltip

/// Hover tooltip as a small self-contained HTML snippet: `<p>` for prose,
/// `<p><code>` for code, both HTML-escaped.
pub fn tooltip(state: &State, path: &str, cursor: u32, side: i8) -> Option<String> {
    let (world, cached) = state.ide_parts()?;
    let (_, source) = source_for_path(state, path)?;
    let byte = utf16_to_byte(source.text(), cursor);
    let tooltip = compat::ide_tooltip(&world, Some(cached.doc.as_ref()), &source, byte, side)?;
    let html = match tooltip {
        Tooltip::Text(text) => format!("<p>{}</p>", escape_html(&text)),
        Tooltip::Code(code) => format!("<p><code>{}</code></p>", escape_html(&code)),
    };
    Some(html)
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

// ------------------------------------------------------------ definition

/// A laid-out position. `page` is a 0-based page index; `x`/`y` are
/// typst points from the page's top-left corner.
#[derive(Serialize)]
pub struct JumpPosition {
    pub page: u32,
    pub x: f64,
    pub y: f64,
}

/// A jump into a project source file. `pos` is a UTF-16 offset.
#[derive(Serialize)]
pub struct JumpFile {
    pub path: String,
    pub pos: u32,
}

/// Where a definition, click, or cursor jump lands. Variant names match
/// the original engine's WIT wire names (`file`/`url`/`position`).
#[derive(Serialize)]
#[serde(rename_all = "lowercase", tag = "tag", content = "val")]
pub enum JumpTarget {
    File(JumpFile),
    Url(String),
    Position(JumpPosition),
}

pub fn definition(state: &State, path: &str, cursor: u32, side: i8) -> Option<JumpTarget> {
    let (world, cached) = state.ide_parts()?;
    let (_, source) = source_for_path(state, path)?;
    let byte = utf16_to_byte(source.text(), cursor);
    match compat::ide_definition(&world, Some(cached.doc.as_ref()), &source, byte, side)? {
        (Some(id), Some(span)) => {
            let range = world.range(span)?;
            Some(file_target(state, id, range.start))
        }
        (Some(id), None) => Some(file_target(state, id, 0)),
        (None, _) => None,
    }
}

/// Converts a typst-ide jump into the wire union.
fn jump_to_target(state: &State, jump: Jump) -> Option<JumpTarget> {
    Some(match compat::classify_jump(jump) {
        CompatJump::File(id, offset) => file_target(state, id, offset),
        CompatJump::Url(url) => JumpTarget::Url(url),
        CompatJump::Position(position) => JumpTarget::Position(paged_target(&position)),
    })
}

/// Source file jump target with a UTF-16 offset. Offsets into files whose
/// cached source is gone degrade to the file start rather than failing
/// the whole jump.
fn file_target(state: &State, id: FileId, byte: usize) -> JumpTarget {
    let units = state
        .cached_source(id)
        .map(|source| byte_to_utf16(source.text(), byte))
        .unwrap_or(0);
    JumpTarget::File(JumpFile {
        path: crate::world::file_id_path(id),
        pos: units,
    })
}

fn paged_target(position: &PagedPosition) -> JumpPosition {
    JumpPosition {
        page: (position.page.get() - 1) as u32,
        x: position.point.x.to_pt(),
        y: position.point.y.to_pt(),
    }
}

// ----------------------------------------------------------------- jumps

pub fn jump_from_click(state: &State, page: u32, x: f64, y: f64) -> Option<JumpTarget> {
    let (world, cached) = state.ide_parts()?;
    let jump = compat::ide_jump_from_click(&world, cached.doc.as_ref(), page, x, y)?;
    jump_to_target(state, jump)
}

pub fn jump_from_cursor(state: &State, path: &str, cursor: u32) -> Vec<JumpPosition> {
    let Some((_, cached)) = state.ide_parts() else {
        return Vec::new();
    };
    let Some((_, source)) = source_for_path(state, path) else {
        return Vec::new();
    };
    let byte = utf16_to_byte(source.text(), cursor);
    typst_ide::jump_from_cursor(cached.doc.as_ref(), &source, byte)
        .iter()
        .map(paged_target)
        .collect()
}

// ------------------------------------------------------------ references

/// One referenceable element: a document label or a bibliography entry.
#[derive(Serialize)]
pub struct ReferenceEntry {
    pub label: String,
    /// Bibliography detail (entry type) when the entry comes from a
    /// bibliography.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

/// Referenceable elements of the cached document, in document order.
/// Entries after `split` are bibliography entries.
#[derive(Serialize)]
pub struct ReferencesResult {
    pub list: Vec<ReferenceEntry>,
    pub split: u32,
}

pub fn references(state: &State) -> ReferencesResult {
    let Some((_, cached)) = state.ide_parts() else {
        return ReferencesResult {
            list: Vec::new(),
            split: 0,
        };
    };
    let (labels, split) = typst_ide::analyze_labels(cached.doc.as_ref());
    ReferencesResult {
        list: labels
            .into_iter()
            .map(|(label, details)| ReferenceEntry {
                label: compat::label_name(label),
                details: details.map(|detail| detail.to_string()),
            })
            .collect(),
        split: split as u32,
    }
}

// ------------------------------------------------------------------ eval

/// Label pinned to the synthetic metadata probe appended to the main file
/// for `eval`. Chosen to never collide with user labels.
const EVAL_LABEL: &str = "__tw_eval";

pub fn eval(state: &State, expr: &str) -> Option<String> {
    if expr.trim().is_empty() {
        return None;
    }
    // `eval` needs a compiled document (its configuration and
    // introspector), so fail before any compile.
    let _ = state.ide_parts()?;
    let (main, main_source) = state.main_parts()?;

    // The probe document: the real main text plus one metadata element
    // carrying the expression's value, so queries see real document
    // content. Parenthesizing keeps arbitrary expressions parseable
    // inside the call.
    let mut synthetic = main_source.text().to_string();
    synthetic.push_str("\n\n#metadata((");
    synthetic.push_str(expr);
    synthetic.push_str(")) <");
    synthetic.push_str(EVAL_LABEL);
    synthetic.push_str(">\n");

    // Layout runs against the probe document because the introspector
    // only knows content it has seen.
    let probe_world = state.world_with_main_override(Source::new(main, synthetic.into()));
    let (warned_output, _warnings) = compat::compile_paged(&probe_world);
    let document = warned_output.ok()?;

    // Runtime interning: `PicoStr::constant` only auto-interns inline
    // charset strings, and the underscore in the label would panic.
    let label = compat::intern_label(EVAL_LABEL);
    let content = compat::query_label(&document, label)?;
    let val = compat::metadata_value(&content)?;
    Some(value_to_string(&val))
}

/// Plain text for strings (speaker notes read naturally), `repr` for
/// everything else.
fn value_to_string(value: &Value) -> String {
    match value {
        Value::Str(text) => text.to_string(),
        other => other.repr().to_string(),
    }
}
