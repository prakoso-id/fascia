pub mod go;
pub mod python;
pub mod rust;
pub mod typescript;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;

use crate::index::packages::PackageRegistry;
use crate::ledger::models::{EdgeInput, SymbolInput};

pub use go::GoAdapter;
pub use python::PythonAdapter;
pub use rust::RustAdapter;
pub use typescript::TypeScriptAdapter;

pub struct ResolveContext<'a> {
    pub repo_root: &'a Path,
    pub known_files: &'a HashSet<String>,
    pub packages: &'a PackageRegistry,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractedFile {
    pub symbols: Vec<SymbolInput>,
    pub edges: Vec<EdgeInput>,
    pub is_test_file: bool,
}

pub trait LanguageAdapter: Send + Sync {
    fn language_id(&self) -> &'static str;
    fn extensions(&self) -> &'static [&'static str];
    fn extract(&self, rel_path: &str, source: &str, ctx: &ResolveContext) -> Result<ExtractedFile>;
}

pub struct LanguageRegistry {
    adapters: Vec<Box<dyn LanguageAdapter>>,
    ext_map: HashMap<String, usize>,
}

impl LanguageRegistry {
    pub fn default_registry() -> Self {
        Self::from_adapters(vec![
            Box::new(RustAdapter),
            Box::new(GoAdapter),
            Box::new(TypeScriptAdapter),
            Box::new(PythonAdapter),
        ])
    }

    pub fn from_adapters(adapters: Vec<Box<dyn LanguageAdapter>>) -> Self {
        let mut ext_map = HashMap::new();
        for (idx, adapter) in adapters.iter().enumerate() {
            for ext in adapter.extensions() {
                let norm = ext.trim_start_matches('.').to_ascii_lowercase();
                ext_map.entry(norm).or_insert(idx);
            }
        }
        Self { adapters, ext_map }
    }

    pub fn adapter_for_path(&self, rel_path: &str) -> Option<&dyn LanguageAdapter> {
        let ext = Path::new(rel_path).extension()?.to_str()?;
        self.adapter_for_extension(ext)
    }

    pub fn adapter_for_extension(&self, ext: &str) -> Option<&dyn LanguageAdapter> {
        let norm = ext.trim_start_matches('.').to_ascii_lowercase();
        let idx = *self.ext_map.get(&norm)?;
        self.adapters.get(idx).map(|a| a.as_ref())
    }

    pub fn adapter_for_language(&self, language_id: &str) -> Option<&dyn LanguageAdapter> {
        self.adapters
            .iter()
            .find(|a| a.language_id().eq_ignore_ascii_case(language_id))
            .map(|a| a.as_ref())
    }

    pub fn adapters(&self) -> &[Box<dyn LanguageAdapter>] {
        &self.adapters
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_registry_registers_all_adapters() {
        let registry = LanguageRegistry::default_registry();
        assert_eq!(registry.adapters().len(), 4);
        assert_eq!(
            registry.adapter_for_path("src/lib.rs").map(|a| a.language_id()),
            Some("rust")
        );
        assert_eq!(
            registry.adapter_for_path("cmd/main.go").map(|a| a.language_id()),
            Some("go")
        );
        for path in [
            "src/app.ts",
            "src/Button.tsx",
            "src/util.js",
            "src/Card.jsx",
            "src/mod.mjs",
            "src/legacy.cjs",
        ] {
            assert_eq!(
                registry.adapter_for_path(path).map(|a| a.language_id()),
                Some("typescript"),
                "expected typescript adapter for {path}"
            );
        }
        assert_eq!(
            registry.adapter_for_path("pkg/app.py").map(|a| a.language_id()),
            Some("python")
        );
    }
}
