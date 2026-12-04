//! Minimal diagnostic conversion: severity, message, hints, and byte
//! range in the file the span points at. (The mainline engine's UTF-16
//! mapping exists for the editor protocol; the POC reports byte offsets.)

use ecow::EcoVec;
use serde::Serialize;
use typst::diag::{Severity, SourceDiagnostic, SourceResult};
use typst::WorldExt;

use crate::world::WorldView;

#[derive(Serialize)]
pub struct Diagnostic {
    pub severity: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<usize>,
    pub hints: Vec<String>,
}

pub fn convert<D>(
    world: &WorldView,
    output: &SourceResult<D>,
    warnings: &EcoVec<SourceDiagnostic>,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    if let Err(errors) = output {
        for diagnostic in errors.iter() {
            out.push(convert_one(world, diagnostic));
        }
    }
    for diagnostic in warnings.iter() {
        out.push(convert_one(world, diagnostic));
    }
    out
}

fn convert_one(world: &WorldView, diagnostic: &SourceDiagnostic) -> Diagnostic {
    let severity = match diagnostic.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };

    let hints = crate::compat::diag_hints(diagnostic);
    let file = crate::compat::diag_file(diagnostic);
    let range = world.range(diagnostic.span);

    Diagnostic {
        severity,
        message: diagnostic.message.to_string(),
        file,
        start: range.as_ref().map(|r| r.start),
        end: range.as_ref().map(|r| r.end),
        hints,
    }
}
