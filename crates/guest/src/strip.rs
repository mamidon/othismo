//! Strip TypeScript types with oxc, emitting JavaScript.

use anyhow::{Result, bail};
use oxc_allocator::Allocator;
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::{TransformOptions, Transformer};
use std::path::Path;

/// `source` with TypeScript types removed. JavaScript is returned as oxc prints it.
pub fn strip_types(source: &str, filename: &str) -> Result<String> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(filename).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let errors: Vec<String> = parsed.diagnostics.iter().map(|e| e.to_string()).collect();
        bail!("TypeScript parse errors: {}", errors.join("; "));
    }
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().build(&program);
    if !semantic.diagnostics.is_empty() {
        let errors: Vec<String> = semantic.diagnostics.iter().map(|e| e.to_string()).collect();
        bail!("semantic errors: {}", errors.join("; "));
    }
    let scoping = semantic.semantic.into_scoping();
    let transformed =
        Transformer::new(&allocator, Path::new(filename), &TransformOptions::default()).build_with_scoping(scoping, &mut program);
    if !transformed.diagnostics.is_empty() {
        let errors: Vec<String> = transformed.diagnostics.iter().map(|e| e.to_string()).collect();
        bail!("transform errors: {}", errors.join("; "));
    }
    Ok(Codegen::new().build(&program).code)
}
