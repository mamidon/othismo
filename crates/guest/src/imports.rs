//! Static import specifiers, from oxc's module record.

use anyhow::{Result, bail};
use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};

/// One import a guest module makes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    pub specifier: String,
    /// Type-only imports are not collected.
    pub type_only: bool,
}

/// Every value import, re-export, and literal `import()` in `source`.
pub fn collect_imports(source: &str, filename: &str) -> Result<Vec<Import>> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(filename).unwrap_or_else(|_| SourceType::mjs());
    let parsed = Parser::new(&allocator, source, source_type)
        .with_options(ParseOptions { build_module_record: true, ..ParseOptions::default() })
        .parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let errors: Vec<String> = parsed.diagnostics.iter().map(|e| e.to_string()).collect();
        bail!("parse errors: {}", errors.join("; "));
    }
    let Some(record) = parsed.module_record else {
        return Ok(vec![]);
    };
    let mut out = Vec::new();
    for (name, requests) in &record.requested_modules {
        if requests.iter().all(|r| r.is_type) {
            continue;
        }
        out.push(Import { specifier: name.to_string(), type_only: false });
    }
    for dyn_imp in &record.dynamic_imports {
        let start = dyn_imp.module_request.start as usize;
        let end = dyn_imp.module_request.end as usize;
        let Some(raw) = source.get(start..end) else { continue };
        if let Some(spec) = literal_specifier(raw) {
            out.push(Import { specifier: spec, type_only: false });
        }
    }
    out.sort_by(|a, b| a.specifier.cmp(&b.specifier));
    out.dedup_by(|a, b| a.specifier == b.specifier);
    Ok(out)
}

fn literal_specifier(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && (bytes[0] == b'"' || bytes[0] == b'\'') && bytes[0] == bytes[bytes.len() - 1] {
        return Some(raw[1..raw.len() - 1].to_string());
    }
    None
}
