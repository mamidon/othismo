//! Preparing a JS/TS guest module for the runtime.
//!
//! TypeScript is stripped with oxc. Static import specifiers are collected
//! so `--check` can hold a script to its instance's mounts before anything
//! runs. The packed form is a [`ScriptModule`]: stripped JavaScript files
//! and the entry name.

mod imports;
mod strip;

pub use imports::{Import, collect_imports};
pub use strip::strip_types;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// A guest module ready to pack and run: every file is JavaScript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptModule {
    /// The entry file's name inside [`Self::files`], e.g. `Echo.js`.
    pub entry: String,
    /// Stripped JavaScript, by file name relative to the object's directory.
    pub files: BTreeMap<String, String>,
    /// Every static import the object makes, from every file.
    pub imports: Vec<Import>,
}

impl ScriptModule {
    /// Encodes the module as the bytes a pack stores.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        bson::serialize_to_document(self)?.to_writer(&mut bytes)?;
        Ok(bytes)
    }

    /// Decodes a packed module.
    pub fn decode(bytes: &[u8]) -> Result<ScriptModule> {
        let doc = bson::Document::from_reader(bytes).context("script module is not BSON")?;
        bson::deserialize_from_document(doc).context("script module is malformed")
    }

    /// The entry source.
    pub fn entry_source(&self) -> Result<&str> {
        self.files
            .get(&self.entry)
            .map(String::as_str)
            .with_context(|| format!("script module has no entry `{}`", self.entry))
    }
}

/// Reads `<stem>.js` or `<stem>.ts` beside `header`, follows relative
/// imports, strips TypeScript, and returns the packed module.
///
/// `read` loads a file by path, so tests can supply sources in memory.
pub fn prepare(header: &Path, read: &dyn Fn(&Path) -> Result<Vec<u8>>) -> Result<ScriptModule> {
    let dir = header.parent().unwrap_or(Path::new("."));
    let stem = header.file_stem().context("header has no file stem")?.to_string_lossy();
    let js = dir.join(format!("{stem}.js"));
    let ts = dir.join(format!("{stem}.ts"));
    let entry_path = if read(&js).is_ok() {
        js
    } else if let Ok(bytes) = read(&ts) {
        let src = String::from_utf8(bytes).unwrap_or_default();
        if is_assemblyscript(&src) {
            bail!("{} is AssemblyScript; compile it to {}.wasm", ts.display(), stem);
        }
        ts
    } else {
        bail!("cannot read {}.js or {}.ts", dir.join(&*stem).display(), stem);
    };
    prepare_entry(&entry_path, dir, read)
}

/// Whether a script source exists for `header` (`.js` or `.ts` beside it).
/// A `.ts` that imports the AssemblyScript SDK (`"othismo"`) is not a guest
/// script: those modules are compiled to `.wasm`.
pub fn script_exists(header: &Path, read: &dyn Fn(&Path) -> Result<Vec<u8>>) -> bool {
    let dir = header.parent().unwrap_or(Path::new("."));
    let Some(stem) = header.file_stem() else { return false };
    let stem = stem.to_string_lossy();
    if read(&dir.join(format!("{stem}.js"))).is_ok() {
        return true;
    }
    let Ok(bytes) = read(&dir.join(format!("{stem}.ts"))) else { return false };
    let Ok(src) = std::str::from_utf8(&bytes) else { return false };
    !is_assemblyscript(src)
}

/// AssemblyScript modules in this repo import the `"othismo"` SDK.
pub fn is_assemblyscript(source: &str) -> bool {
    source.contains("from \"othismo\"") || source.contains("from 'othismo'") || source.contains("@external(")
}

fn prepare_entry(entry: &Path, root: &Path, read: &dyn Fn(&Path) -> Result<Vec<u8>>) -> Result<ScriptModule> {
    let mut files = BTreeMap::new();
    let mut imports = Vec::new();
    let mut pending = vec![entry.to_path_buf()];
    let mut seen = BTreeMap::<PathBuf, ()>::new();

    while let Some(path) = pending.pop() {
        if seen.insert(path.clone(), ()).is_some() {
            continue;
        }
        let rel = relative_name(root, &path)?;
        let raw = read(&path).with_context(|| format!("reading {}", path.display()))?;
        let source = String::from_utf8(raw).with_context(|| format!("{} isn't UTF-8", path.display()))?;
        let filename = path.file_name().unwrap_or_default().to_string_lossy();
        let found = collect_imports(&source, &filename).with_context(|| format!("parsing {}", path.display()))?;
        for imp in &found {
            if imp.specifier.starts_with("./") || imp.specifier.starts_with("../") {
                let next = resolve_relative(&path, &imp.specifier, root, read)?;
                pending.push(next);
            }
        }
        imports.extend(found);
        let js = if path.extension().is_some_and(|e| e == "ts") {
            strip_types(&source, &filename).with_context(|| format!("stripping types in {}", path.display()))?
        } else {
            source
        };
        files.insert(rel, js);
    }

    let entry_name = relative_name(root, entry)?;
    Ok(ScriptModule { entry: entry_name, files, imports })
}

fn relative_name(root: &Path, path: &Path) -> Result<String> {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => bail!("{} is outside the object's directory", path.display()),
        }
    }
    if parts.is_empty() {
        bail!("{} is outside the object's directory", path.display());
    }
    Ok(parts.join("/"))
}

fn resolve_relative(from: &Path, spec: &str, root: &Path, read: &dyn Fn(&Path) -> Result<Vec<u8>>) -> Result<PathBuf> {
    let dir = from.parent().unwrap_or(Path::new("."));
    let joined = normalize(&dir.join(spec));
    if !joined.starts_with(root) {
        bail!("relative import `{spec}` from {} leaves the object's directory", from.display());
    }
    for candidate in candidates(&joined) {
        if read(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    bail!("cannot resolve `{spec}` from {}", from.display())
}

fn candidates(path: &Path) -> Vec<PathBuf> {
    if path.extension().is_some() {
        return vec![path.to_path_buf()];
    }
    vec![
        path.to_path_buf(),
        path.with_extension("js"),
        path.with_extension("ts"),
        path.join("index.js"),
        path.join("index.ts"),
    ]
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Namespace imports: specifiers that start with `/`.
pub fn namespace_imports(module: &ScriptModule) -> Vec<&Import> {
    module.imports.iter().filter(|i| i.specifier.starts_with('/')).collect()
}

/// Specifiers that are neither relative nor namespace paths.
pub fn denied_imports(module: &ScriptModule) -> Vec<&Import> {
    module
        .imports
        .iter()
        .filter(|i| {
            let s = i.specifier.as_str();
            !(s.starts_with('/') || s.starts_with("./") || s.starts_with("../"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn mem(files: &[(&str, &str)]) -> impl Fn(&Path) -> Result<Vec<u8>> {
        let map: HashMap<PathBuf, Vec<u8>> =
            files.iter().map(|(p, s)| (PathBuf::from(p), s.as_bytes().to_vec())).collect();
        move |p| map.get(p).cloned().ok_or_else(|| anyhow::anyhow!("missing {}", p.display()))
    }

    #[test]
    fn strips_typescript_and_collects_imports() {
        let read = mem(&[
            (
                "/obj/Echo.ts",
                r#"
                import cons from "/dev/cons";
                import { shout } from "./util.ts";
                const n: number = 1;
                export function start(): void { shout(cons, n); }
                "#,
            ),
            ("/obj/util.ts", "export function shout(cons: { write(s: string): void }, n: number) { cons.write(String(n)); }\n"),
        ]);
        let module = prepare(Path::new("/obj/Echo.oth"), &read).unwrap();
        assert_eq!(module.entry, "Echo.ts");
        assert!(module.files["Echo.ts"].contains("const n = 1"));
        assert!(!module.files["Echo.ts"].contains(": number"));
        let specs: Vec<_> = module.imports.iter().map(|i| i.specifier.as_str()).collect();
        assert!(specs.contains(&"/dev/cons"));
        assert!(specs.contains(&"./util.ts"));
    }

    #[test]
    fn type_only_imports_are_ignored() {
        let found = collect_imports("import type { Foo } from \"/nope\";\nimport cons from \"/dev/cons\";\n", "a.ts").unwrap();
        let specs: Vec<_> = found.iter().map(|i| i.specifier.as_str()).collect();
        assert_eq!(specs, ["/dev/cons"]);
    }
}
