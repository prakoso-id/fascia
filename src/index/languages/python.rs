use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow};
use tree_sitter::{Node, Parser};

use crate::index::languages::{ExtractedFile, LanguageAdapter, ResolveContext};
use crate::index::packages::{normalize_rel_path, parent_rel_dir};
use crate::ledger::models::{EdgeConfidence, EdgeInput, EdgeKind, SymbolInput};

pub struct PythonAdapter;

impl LanguageAdapter for PythonAdapter {
    fn language_id(&self) -> &'static str {
        "python"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["py"]
    }

    fn extract(
        &self,
        rel_path: &str,
        source: &str,
        ctx: &ResolveContext,
    ) -> Result<ExtractedFile> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .map_err(|e| anyhow!("failed to load tree-sitter-python grammar: {e}"))?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| anyhow!("failed to parse Python file '{rel_path}'"))?;

        let norm_path = normalize_rel_path(rel_path);
        let is_test_file = is_python_test_file(&norm_path);

        let mut extractor = PythonExtractor {
            rel_path: norm_path,
            source: source.as_bytes(),
            ctx,
            is_test: is_test_file,
            symbols: Vec::new(),
            edges: Vec::new(),
            imported_bindings: HashMap::new(),
            local_symbols: HashSet::new(),
        };

        let root = tree.root_node();
        extractor.collect_top_level(root);
        extractor.walk_for_calls(root);

        Ok(ExtractedFile {
            symbols: extractor.symbols,
            edges: extractor.edges,
            is_test_file,
        })
    }
}

#[derive(Clone)]
struct ResolvedBinding {
    dst_file_path: Option<String>,
    external: bool,
}

struct PythonExtractor<'a> {
    rel_path: String,
    source: &'a [u8],
    ctx: &'a ResolveContext<'a>,
    is_test: bool,
    symbols: Vec<SymbolInput>,
    edges: Vec<EdgeInput>,
    imported_bindings: HashMap<String, ResolvedBinding>,
    local_symbols: HashSet<String>,
}

impl<'a> PythonExtractor<'a> {
    fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.source).unwrap_or("")
    }

    fn collect_top_level(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        for child in root.named_children(&mut cursor) {
            self.visit_top_level_node(child);
        }
    }

    fn visit_top_level_node(&mut self, node: Node<'_>) {
        match node.kind() {
            "import_statement" => self.extract_import_statement(node),
            "import_from_statement" => self.extract_import_from_statement(node),
            "function_definition" => self.extract_function_definition(node, None),
            "class_definition" => self.extract_class_definition(node),
            "decorated_definition" => {
                if let Some(def) = node.child_by_field_name("definition") {
                    self.visit_top_level_node(def);
                }
            }
            _ => {}
        }
    }

    fn extract_import_statement(&mut self, node: Node<'_>) {
        let line = node.start_position().row as i64 + 1;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            let (mod_name, alias) = match child.kind() {
                "dotted_name" => {
                    let name = self.node_text(child).trim().to_string();
                    (name, None)
                }
                "aliased_import" => {
                    let Some(name_node) = child.child_by_field_name("name") else {
                        continue;
                    };
                    let name = self.node_text(name_node).trim().to_string();
                    let alias = child
                        .child_by_field_name("alias")
                        .map(|a| self.node_text(a).trim().to_string())
                        .filter(|s| !s.is_empty());
                    (name, alias)
                }
                _ => continue,
            };

            if mod_name.is_empty() {
                continue;
            }

            let resolved = self.resolve_absolute_module(&mod_name);
            let binding = ResolvedBinding {
                dst_file_path: resolved.clone(),
                external: resolved.is_none(),
            };

            if let Some(alias_name) = alias {
                self.imported_bindings.insert(alias_name, binding);
            } else {
                self.imported_bindings
                    .insert(mod_name.clone(), binding.clone());
                if let Some(first_seg) = mod_name.split('.').next()
                    && !first_seg.is_empty()
                {
                    self.imported_bindings
                        .entry(first_seg.to_string())
                        .or_insert(binding);
                }
            }

            self.edges.push(EdgeInput {
                src_symbol_id: None,
                dst_file_id: None,
                dst_file_path: resolved.clone(),
                dst_symbol_id: None,
                dst_raw: mod_name,
                kind: EdgeKind::Import,
                confidence: EdgeConfidence::Exact,
                is_test: self.is_test,
                external: resolved.is_none(),
                line,
            });
        }
    }

    fn extract_import_from_statement(&mut self, node: Node<'_>) {
        let line = node.start_position().row as i64 + 1;
        let Some(module_node) = node.child_by_field_name("module_name") else {
            return;
        };

        let (leading_dots, mod_tail) = match module_node.kind() {
            "relative_import" => {
                let mut dots = 0usize;
                let mut tail = String::new();
                let mut cursor = module_node.walk();
                for child in module_node.named_children(&mut cursor) {
                    match child.kind() {
                        "import_prefix" => {
                            dots = self
                                .node_text(child)
                                .chars()
                                .filter(|&c| c == '.')
                                .count();
                        }
                        "dotted_name" => {
                            tail = self.node_text(child).trim().to_string();
                        }
                        _ => {}
                    }
                }
                (dots, tail)
            }
            "dotted_name" => (0usize, self.node_text(module_node).trim().to_string()),
            _ => return,
        };

        let mut items: Vec<(String, String)> = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.id() == module_node.id() {
                continue;
            }
            match child.kind() {
                "dotted_name" => {
                    let name = self.node_text(child).trim().to_string();
                    if !name.is_empty() {
                        items.push((name.clone(), name));
                    }
                }
                "aliased_import" => {
                    if let Some(name_node) = child.child_by_field_name("name") {
                        let name = self.node_text(name_node).trim().to_string();
                        let alias = child
                            .child_by_field_name("alias")
                            .map(|a| self.node_text(a).trim().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| name.clone());
                        if !name.is_empty() {
                            items.push((name, alias));
                        }
                    }
                }
                _ => {}
            }
        }

        let base_raw = format!("{}{}", ".".repeat(leading_dots), mod_tail);
        let base_resolved = self.resolve_python_module(leading_dots, &mod_tail);

        let mut emitted_targets: HashSet<(Option<String>, String)> = HashSet::new();

        if items.is_empty() {
            self.edges.push(EdgeInput {
                src_symbol_id: None,
                dst_file_id: None,
                dst_file_path: base_resolved.clone(),
                dst_symbol_id: None,
                dst_raw: base_raw,
                kind: EdgeKind::Import,
                confidence: EdgeConfidence::Exact,
                is_test: self.is_test,
                external: base_resolved.is_none(),
                line,
            });
            return;
        }

        for (item_name, local_alias) in items {
            let sub_tail = if mod_tail.is_empty() {
                item_name.clone()
            } else {
                format!("{mod_tail}.{item_name}")
            };
            let sub_resolved = self.resolve_python_module(leading_dots, &sub_tail);

            let (chosen_resolved, chosen_raw) = if sub_resolved.is_some() {
                (
                    sub_resolved,
                    format!("{}{}", ".".repeat(leading_dots), sub_tail),
                )
            } else {
                (base_resolved.clone(), base_raw.clone())
            };

            self.imported_bindings.insert(
                local_alias,
                ResolvedBinding {
                    dst_file_path: chosen_resolved.clone(),
                    external: chosen_resolved.is_none(),
                },
            );

            if emitted_targets.insert((chosen_resolved.clone(), chosen_raw.clone())) {
                self.edges.push(EdgeInput {
                    src_symbol_id: None,
                    dst_file_id: None,
                    dst_file_path: chosen_resolved.clone(),
                    dst_symbol_id: None,
                    dst_raw: chosen_raw,
                    kind: EdgeKind::Import,
                    confidence: EdgeConfidence::Exact,
                    is_test: self.is_test,
                    external: chosen_resolved.is_none(),
                    line,
                });
            }
        }
    }

    fn resolve_python_module(&self, leading_dots: usize, mod_tail: &str) -> Option<String> {
        if leading_dots > 0 {
            self.resolve_relative_module(leading_dots, mod_tail)
        } else {
            self.resolve_absolute_module(mod_tail)
        }
    }

    fn resolve_relative_module(&self, leading_dots: usize, mod_tail: &str) -> Option<String> {
        let mut cur_dir = parent_rel_dir(&self.rel_path);
        for _ in 1..leading_dots {
            if cur_dir.is_empty() {
                return None;
            }
            cur_dir = parent_rel_dir(&cur_dir);
        }

        let rel_sub = mod_tail.replace('.', "/");
        let candidate_base = join_rel(&cur_dir, &rel_sub);
        resolve_py_candidate(&candidate_base, self.ctx.known_files)
    }

    fn resolve_absolute_module(&self, mod_name: &str) -> Option<String> {
        let mod_path = mod_name.trim().replace('.', "/");
        if mod_path.is_empty() {
            return None;
        }

        let mut roots: Vec<String> = Vec::new();

        // 1. Owning Python package root
        if let Some(pkg) = self
            .ctx
            .packages
            .owning_package_for_language(&self.rel_path, "python")
        {
            push_unique(&mut roots, pkg.root.clone());
            push_unique(&mut roots, join_rel(&pkg.root, "src"));
        }

        // 2. Python package matching the top-level module name
        if let Some(top_mod) = mod_name.split('.').next()
            && let Some(pkg_root) = self.ctx.packages.resolve_package_root("python", top_mod)
        {
            push_unique(&mut roots, pkg_root.to_string());
            push_unique(&mut roots, join_rel(pkg_root, "src"));
        }

        // 3. Repo root and repo src/ layout
        push_unique(&mut roots, String::new());
        push_unique(&mut roots, "src".to_string());

        for root in roots {
            let candidate_base = join_rel(&root, &mod_path);
            if let Some(found) = resolve_py_candidate(&candidate_base, self.ctx.known_files) {
                return Some(found);
            }
        }

        None
    }

    fn extract_function_definition(&mut self, node: Node<'_>, class_name: Option<&str>) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.node_text(name_node).trim().to_string();
        if name.is_empty() {
            return;
        }
        let visibility = python_visibility(&name);
        let (kind, qualified_name) = match class_name {
            Some(cls) => ("method", format!("{}::{cls}::{name}", self.rel_path)),
            None => {
                self.local_symbols.insert(name.clone());
                ("function", format!("{}::{name}", self.rel_path))
            }
        };
        self.symbols.push(SymbolInput {
            name,
            qualified_name,
            kind: kind.to_string(),
            visibility,
            is_test: self.is_test,
            start_line: node.start_position().row as i64 + 1,
            end_line: node.end_position().row as i64 + 1,
        });
    }

    fn extract_class_definition(&mut self, node: Node<'_>) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let class_name = self.node_text(name_node).trim().to_string();
        if class_name.is_empty() {
            return;
        }
        let visibility = python_visibility(&class_name);
        let qualified_name = format!("{}::{class_name}", self.rel_path);
        self.local_symbols.insert(class_name.clone());
        self.symbols.push(SymbolInput {
            name: class_name.clone(),
            qualified_name,
            kind: "class".to_string(),
            visibility,
            is_test: self.is_test,
            start_line: node.start_position().row as i64 + 1,
            end_line: node.end_position().row as i64 + 1,
        });

        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            for member in body.named_children(&mut cursor) {
                match member.kind() {
                    "function_definition" => {
                        self.extract_function_definition(member, Some(&class_name));
                    }
                    "decorated_definition" => {
                        if let Some(def) = member.child_by_field_name("definition")
                            && def.kind() == "function_definition"
                        {
                            self.extract_function_definition(def, Some(&class_name));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn walk_for_calls(&mut self, node: Node<'_>) {
        if node.kind() == "call" {
            self.extract_call(node);
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.walk_for_calls(child);
        }
    }

    fn extract_call(&mut self, node: Node<'_>) {
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        let dst_raw = self.node_text(func).trim().to_string();
        if dst_raw.is_empty() {
            return;
        }
        let line = node.start_position().row as i64 + 1;

        let (confidence, dst_file_path, external) = match func.kind() {
            "identifier" => {
                if let Some(binding) = self.imported_bindings.get(&dst_raw) {
                    (
                        EdgeConfidence::Scoped,
                        binding.dst_file_path.clone(),
                        binding.external,
                    )
                } else if self.local_symbols.contains(&dst_raw) {
                    (EdgeConfidence::Scoped, Some(self.rel_path.clone()), false)
                } else {
                    (EdgeConfidence::Heuristic, None, false)
                }
            }
            "attribute" => {
                if let Some(obj) = func.child_by_field_name("object")
                    && let Some(binding) = self.lookup_attribute_binding(obj)
                {
                    (
                        EdgeConfidence::Scoped,
                        binding.dst_file_path.clone(),
                        binding.external,
                    )
                } else {
                    (EdgeConfidence::Heuristic, None, false)
                }
            }
            _ => (EdgeConfidence::Heuristic, None, false),
        };

        self.edges.push(EdgeInput {
            src_symbol_id: None,
            dst_file_id: None,
            dst_file_path,
            dst_symbol_id: None,
            dst_raw,
            kind: EdgeKind::Call,
            confidence,
            is_test: self.is_test,
            external,
            line,
        });
    }

    fn lookup_attribute_binding(&self, obj: Node<'_>) -> Option<&ResolvedBinding> {
        let full = self.node_text(obj).trim();
        if let Some(binding) = self.imported_bindings.get(full) {
            return Some(binding);
        }
        let mut prefix = full;
        while let Some((head, _)) = prefix.rsplit_once('.') {
            if let Some(binding) = self.imported_bindings.get(head) {
                return Some(binding);
            }
            prefix = head;
        }
        None
    }
}

fn is_python_test_file(norm_path: &str) -> bool {
    let mut parts = norm_path.split('/');
    let Some(file_name) = parts.next_back() else {
        return false;
    };
    if (file_name.starts_with("test_") && file_name.ends_with(".py"))
        || file_name.ends_with("_test.py")
    {
        return true;
    }
    parts.any(|seg| seg == "tests")
}

fn python_visibility(name: &str) -> String {
    if name.starts_with('_') {
        "private".to_string()
    } else {
        "public".to_string()
    }
}

fn resolve_py_candidate(candidate_base: &str, known_files: &HashSet<String>) -> Option<String> {
    let cleaned = candidate_base.trim_matches('/');
    if !cleaned.is_empty() {
        let py_file = format!("{cleaned}.py");
        if known_files.contains(&py_file) {
            return Some(py_file);
        }
        let init_file = format!("{cleaned}/__init__.py");
        if known_files.contains(&init_file) {
            return Some(init_file);
        }
    } else if known_files.contains("__init__.py") {
        return Some("__init__.py".to_string());
    }
    None
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn join_rel(base: &str, sub: &str) -> String {
    let b = base.trim_matches('/');
    let s = sub.trim_matches('/');
    match (b.is_empty(), s.is_empty()) {
        (true, true) => String::new(),
        (true, false) => s.to_string(),
        (false, true) => b.to_string(),
        (false, false) => format!("{b}/{s}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::index::packages::PackageRegistry;
    use crate::ledger::models::{EdgeConfidence, EdgeKind};

    #[test]
    fn test_python_resolves_relative_package_init_src_layout_and_external() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src/mypkg/sub")).unwrap();
        fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"mypkg\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let source = r#"import os
import numpy as np
import mypkg
import mypkg.service
from .helpers import calc
from ..core import Engine

class Runner:
    def execute(self):
        calc()
        Engine()
        mypkg.service.run()
        np.array([1, 2])
        mystery_call()

def top_fn():
    return Runner()
"#;

        let mut known_files = HashSet::new();
        for f in [
            "src/mypkg/__init__.py",
            "src/mypkg/core.py",
            "src/mypkg/service.py",
            "src/mypkg/sub/__init__.py",
            "src/mypkg/sub/helpers.py",
            "src/mypkg/sub/worker.py",
        ] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = PythonAdapter
            .extract("src/mypkg/sub/worker.py", source, &ctx)
            .expect("extract worker.py");

        assert!(!extracted.is_test_file);

        // Relative import: from .helpers import calc -> src/mypkg/sub/helpers.py
        let helpers_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw.contains(".helpers"))
            .expect("expected .helpers import");
        assert_eq!(
            helpers_edge.dst_file_path.as_deref(),
            Some("src/mypkg/sub/helpers.py")
        );
        assert!(!helpers_edge.external);
        assert_eq!(helpers_edge.confidence, EdgeConfidence::Exact);

        // Parent relative import: from ..core import Engine -> src/mypkg/core.py
        let core_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw.contains("..core"))
            .expect("expected ..core import");
        assert_eq!(
            core_edge.dst_file_path.as_deref(),
            Some("src/mypkg/core.py")
        );
        assert!(!core_edge.external);

        // Package __init__.py resolution via src/ layout: import mypkg -> src/mypkg/__init__.py
        let pkg_init_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "mypkg")
            .expect("expected mypkg import");
        assert_eq!(
            pkg_init_edge.dst_file_path.as_deref(),
            Some("src/mypkg/__init__.py")
        );
        assert!(!pkg_init_edge.external);

        // Submodule under src/: import mypkg.service -> src/mypkg/service.py
        let svc_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "mypkg.service")
            .expect("expected mypkg.service import");
        assert_eq!(
            svc_edge.dst_file_path.as_deref(),
            Some("src/mypkg/service.py")
        );
        assert!(!svc_edge.external);

        // Stdlib & third-party are external
        let os_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "os")
            .expect("expected os import");
        assert!(os_edge.external);
        assert_eq!(os_edge.dst_file_path, None);

        let numpy_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "numpy")
            .expect("expected numpy import");
        assert!(numpy_edge.external);
        assert_eq!(numpy_edge.dst_file_path, None);

        // Symbols
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "Runner" && s.kind == "class")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "execute" && s.kind == "method")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "top_fn" && s.kind == "function")
        );

        // Scoped vs heuristic calls
        let calc_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw == "calc")
            .expect("expected calc call");
        assert_eq!(calc_call.confidence, EdgeConfidence::Scoped);
        assert_eq!(
            calc_call.dst_file_path.as_deref(),
            Some("src/mypkg/sub/helpers.py")
        );

        let svc_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw == "mypkg.service.run")
            .expect("expected mypkg.service.run call");
        assert_eq!(svc_call.confidence, EdgeConfidence::Scoped);
        assert_eq!(
            svc_call.dst_file_path.as_deref(),
            Some("src/mypkg/service.py")
        );
        assert!(!svc_call.external);

        let np_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw == "np.array")
            .expect("expected np.array call");
        assert_eq!(np_call.confidence, EdgeConfidence::Scoped);
        assert_eq!(np_call.dst_file_path, None);
        assert!(np_call.external);

        let mystery_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw == "mystery_call")
            .expect("expected mystery_call");
        assert_eq!(mystery_call.confidence, EdgeConfidence::Heuristic);
        assert_eq!(mystery_call.dst_file_path, None);
    }

    #[test]
    fn test_python_test_file_tagging() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let mut known_files = HashSet::new();
        for f in [
            "test_auth.py",
            "pkg/auth_test.py",
            "tests/unit/foo.py",
            "pkg/auth.py",
        ] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let sample = "import os\ndef test_ok():\n    pass\n";

        for test_path in ["test_auth.py", "pkg/auth_test.py", "tests/unit/foo.py"] {
            let ext = PythonAdapter
                .extract(test_path, sample, &ctx)
                .expect("extract python test file");
            assert!(ext.is_test_file, "expected is_test_file for {test_path}");
            assert!(!ext.edges.is_empty());
            assert!(ext.edges.iter().all(|e| e.is_test));
            assert!(!ext.symbols.is_empty());
            assert!(ext.symbols.iter().all(|s| s.is_test));
        }

        let non_test = PythonAdapter
            .extract("pkg/auth.py", "def login():\n    pass\n", &ctx)
            .expect("extract non-test file");
        assert!(!non_test.is_test_file);
    }
}
