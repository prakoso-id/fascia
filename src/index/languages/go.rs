use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow};
use tree_sitter::{Node, Parser};

use crate::index::languages::{ExtractedFile, LanguageAdapter, ResolveContext};
use crate::index::packages::{normalize_rel_path, parent_rel_dir};
use crate::ledger::models::{EdgeConfidence, EdgeInput, EdgeKind, SymbolInput};

pub struct GoAdapter;

impl LanguageAdapter for GoAdapter {
    fn language_id(&self) -> &'static str {
        "go"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["go"]
    }

    fn extract(
        &self,
        rel_path: &str,
        source: &str,
        ctx: &ResolveContext,
    ) -> Result<ExtractedFile> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_go::LANGUAGE.into())
            .map_err(|e| anyhow!("failed to load tree-sitter-go grammar: {e}"))?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| anyhow!("failed to parse Go file '{rel_path}'"))?;

        let norm_path = normalize_rel_path(rel_path);
        let is_test_file = norm_path.ends_with("_test.go");

        let mut extractor = GoExtractor {
            rel_path: norm_path,
            source: source.as_bytes(),
            ctx,
            is_test: is_test_file,
            symbols: Vec::new(),
            edges: Vec::new(),
            imported_pkgs: HashMap::new(),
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
struct ResolvedGoPkg {
    representative_file: Option<String>,
    external: bool,
}

struct GoExtractor<'a> {
    rel_path: String,
    source: &'a [u8],
    ctx: &'a ResolveContext<'a>,
    is_test: bool,
    symbols: Vec<SymbolInput>,
    edges: Vec<EdgeInput>,
    imported_pkgs: HashMap<String, ResolvedGoPkg>,
    local_symbols: HashSet<String>,
}

impl<'a> GoExtractor<'a> {
    fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.source).unwrap_or("")
    }

    fn collect_top_level(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        for child in root.named_children(&mut cursor) {
            match child.kind() {
                "import_declaration" => self.extract_import_declaration(child),
                "function_declaration" => self.extract_function_declaration(child),
                "method_declaration" => self.extract_method_declaration(child),
                "type_declaration" => self.extract_type_declaration(child),
                _ => {}
            }
        }
    }

    fn extract_import_declaration(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "import_spec" => self.extract_import_spec(child),
                "import_spec_list" => {
                    let mut list_cursor = child.walk();
                    for spec in child.named_children(&mut list_cursor) {
                        if spec.kind() == "import_spec" {
                            self.extract_import_spec(spec);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn extract_import_spec(&mut self, spec: Node<'_>) {
        let Some(path_node) = spec.child_by_field_name("path") else {
            return;
        };
        let raw_text = self.node_text(path_node).trim();
        let import_path = raw_text.trim_matches('"').trim_matches('`').to_string();
        if import_path.is_empty() {
            return;
        }

        let alias = match spec.child_by_field_name("name") {
            Some(name_node) => match name_node.kind() {
                "blank_identifier" | "dot" => None,
                _ => {
                    let text = self.node_text(name_node).trim();
                    (!text.is_empty() && text != "_" && text != ".").then(|| text.to_string())
                }
            },
            None => import_path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
        };

        let line = spec.start_position().row as i64 + 1;
        let resolved_files = self.resolve_go_import(&import_path);

        if resolved_files.is_empty() {
            if let Some(pkg_alias) = alias {
                self.imported_pkgs.insert(
                    pkg_alias,
                    ResolvedGoPkg {
                        representative_file: None,
                        external: true,
                    },
                );
            }
            self.edges.push(EdgeInput {
                src_symbol_id: None,
                dst_file_id: None,
                dst_file_path: None,
                dst_symbol_id: None,
                dst_raw: import_path,
                kind: EdgeKind::Import,
                confidence: EdgeConfidence::Exact,
                is_test: self.is_test,
                external: true,
                line,
            });
        } else {
            let representative = resolved_files.first().cloned();
            if let Some(pkg_alias) = alias {
                self.imported_pkgs.insert(
                    pkg_alias,
                    ResolvedGoPkg {
                        representative_file: representative,
                        external: false,
                    },
                );
            }
            for target_file in resolved_files {
                self.edges.push(EdgeInput {
                    src_symbol_id: None,
                    dst_file_id: None,
                    dst_file_path: Some(target_file),
                    dst_symbol_id: None,
                    dst_raw: import_path.clone(),
                    kind: EdgeKind::Import,
                    confidence: EdgeConfidence::Exact,
                    is_test: self.is_test,
                    external: false,
                    line,
                });
            }
        }
    }

    fn resolve_go_import(&self, import_path: &str) -> Vec<String> {
        let best_pkg = self
            .ctx
            .packages
            .packages()
            .iter()
            .filter(|pkg| pkg.language == "go")
            .filter(|pkg| {
                import_path == pkg.name
                    || (import_path.starts_with(&pkg.name)
                        && import_path.as_bytes().get(pkg.name.len()) == Some(&b'/'))
            })
            .max_by_key(|pkg| pkg.name.len());

        let Some(pkg) = best_pkg else {
            return Vec::new();
        };

        let sub = import_path
            .strip_prefix(&pkg.name)
            .unwrap_or("")
            .trim_start_matches('/');
        let target_dir = join_rel(&pkg.root, sub);

        let mut matches: Vec<String> = self
            .ctx
            .known_files
            .iter()
            .filter(|f| {
                f.ends_with(".go")
                    && !f.ends_with("_test.go")
                    && parent_rel_dir(f) == target_dir
            })
            .cloned()
            .collect();
        matches.sort();
        matches
    }

    fn extract_function_declaration(&mut self, node: Node<'_>) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.node_text(name_node).trim().to_string();
        if name.is_empty() {
            return;
        }
        let visibility = go_visibility(&name);
        let qualified_name = format!("{}::{name}", self.rel_path);
        self.local_symbols.insert(name.clone());
        self.symbols.push(SymbolInput {
            name,
            qualified_name,
            kind: "function".to_string(),
            visibility,
            is_test: self.is_test,
            start_line: node.start_position().row as i64 + 1,
            end_line: node.end_position().row as i64 + 1,
        });
    }

    fn extract_method_declaration(&mut self, node: Node<'_>) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.node_text(name_node).trim().to_string();
        if name.is_empty() {
            return;
        }
        let receiver_type = node
            .child_by_field_name("receiver")
            .and_then(|r| extract_receiver_type_name(r, self.source));
        let qualified_name = match receiver_type {
            Some(ty) => format!("{}::{ty}::{name}", self.rel_path),
            None => format!("{}::{name}", self.rel_path),
        };
        let visibility = go_visibility(&name);
        self.symbols.push(SymbolInput {
            name,
            qualified_name,
            kind: "method".to_string(),
            visibility,
            is_test: self.is_test,
            start_line: node.start_position().row as i64 + 1,
            end_line: node.end_position().row as i64 + 1,
        });
    }

    fn extract_type_declaration(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "type_spec" {
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                let name = self.node_text(name_node).trim().to_string();
                if name.is_empty() {
                    continue;
                }
                let kind = match child.child_by_field_name("type").map(|t| t.kind()) {
                    Some("struct_type") => "struct",
                    Some("interface_type") => "interface",
                    _ => "type",
                };
                let visibility = go_visibility(&name);
                let qualified_name = format!("{}::{name}", self.rel_path);
                self.local_symbols.insert(name.clone());
                self.symbols.push(SymbolInput {
                    name,
                    qualified_name,
                    kind: kind.to_string(),
                    visibility,
                    is_test: self.is_test,
                    start_line: child.start_position().row as i64 + 1,
                    end_line: child.end_position().row as i64 + 1,
                });
            }
        }
    }

    fn walk_for_calls(&mut self, node: Node<'_>) {
        if node.kind() == "call_expression" {
            self.extract_call_expression(node);
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.walk_for_calls(child);
        }
    }

    fn extract_call_expression(&mut self, node: Node<'_>) {
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        let dst_raw = self.node_text(func).trim().to_string();
        if dst_raw.is_empty() {
            return;
        }
        let line = node.start_position().row as i64 + 1;

        let (confidence, dst_file_path, external) = match func.kind() {
            "selector_expression" => {
                if let Some(operand) = func.child_by_field_name("operand")
                    && operand.kind() == "identifier"
                {
                    let pkg_name = self.node_text(operand).trim();
                    if let Some(resolved) = self.imported_pkgs.get(pkg_name) {
                        (
                            EdgeConfidence::Scoped,
                            resolved.representative_file.clone(),
                            resolved.external,
                        )
                    } else {
                        (EdgeConfidence::Heuristic, None, false)
                    }
                } else {
                    (EdgeConfidence::Heuristic, None, false)
                }
            }
            "identifier" => {
                if self.local_symbols.contains(&dst_raw) {
                    (EdgeConfidence::Scoped, Some(self.rel_path.clone()), false)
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
}

fn go_visibility(name: &str) -> String {
    if name.chars().next().is_some_and(char::is_uppercase) {
        "public".to_string()
    } else {
        "private".to_string()
    }
}

fn extract_receiver_type_name(receiver: Node<'_>, source: &[u8]) -> Option<String> {
    let mut stack = vec![receiver];
    while let Some(n) = stack.pop() {
        if n.kind() == "type_identifier" {
            let text = n.utf8_text(source).ok()?.trim();
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
        let mut cursor = n.walk();
        for child in n.named_children(&mut cursor) {
            stack.push(child);
        }
    }
    None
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
    fn test_go_resolves_module_imports_external_and_test_files() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("cmd/server")).unwrap();
        fs::create_dir_all(root.join("internal/auth")).unwrap();

        fs::write(root.join("go.mod"), "module github.com/acme/svc\n\ngo 1.22\n").unwrap();

        let main_source = r#"package main

import (
	"fmt"
	authpkg "github.com/acme/svc/internal/auth"
	"github.com/stretchr/testify/assert"
)

type Server struct{}

func (s *Server) Start() {
	authpkg.Verify()
	fmt.Println("started")
	s.helper()
}

func helper() {}
"#;

        let test_source = r#"package auth

import (
	"testing"
	"github.com/acme/svc/internal/auth"
	"github.com/stretchr/testify/assert"
)

func TestVerify(t *testing.T) {
	assert.NotNil(t, auth.Verify)
}
"#;

        let mut known_files = HashSet::new();
        for f in [
            "cmd/server/main.go",
            "internal/auth/token.go",
            "internal/auth/verify.go",
            "internal/auth/auth_test.go",
        ] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = GoAdapter
            .extract("cmd/server/main.go", main_source, &ctx)
            .expect("extract go main.go");

        assert!(!extracted.is_test_file);

        // Internal package resolves to non-test .go files in internal/auth
        let internal_imports: Vec<_> = extracted
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Import && !e.external)
            .collect();
        let internal_targets: HashSet<&str> = internal_imports
            .iter()
            .filter_map(|e| e.dst_file_path.as_deref())
            .collect();
        assert!(internal_targets.contains("internal/auth/token.go"));
        assert!(internal_targets.contains("internal/auth/verify.go"));
        assert!(!internal_targets.contains("internal/auth/auth_test.go"));
        assert!(
            internal_imports
                .iter()
                .all(|e| e.confidence == EdgeConfidence::Exact && !e.is_test)
        );

        // Stdlib "fmt" and third-party "github.com/stretchr/testify/assert" are external
        let fmt_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "fmt")
            .expect("expected fmt import");
        assert!(fmt_edge.external);
        assert_eq!(fmt_edge.dst_file_path, None);

        let testify_edge = extracted
            .edges
            .iter()
            .find(|e| {
                e.kind == EdgeKind::Import && e.dst_raw == "github.com/stretchr/testify/assert"
            })
            .expect("expected testify import");
        assert!(testify_edge.external);
        assert_eq!(testify_edge.dst_file_path, None);

        // Symbols extracted: Server, Start, helper
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "Server" && s.visibility == "public")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "Start" && s.visibility == "public")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "helper" && s.visibility == "private")
        );

        // Scoped vs heuristic calls
        let scoped_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw.contains("authpkg.Verify"))
            .expect("expected scoped call authpkg.Verify");
        assert_eq!(scoped_call.confidence, EdgeConfidence::Scoped);
        assert!(!scoped_call.external);

        let heuristic_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw.contains("s.helper"))
            .expect("expected heuristic call s.helper");
        assert_eq!(heuristic_call.confidence, EdgeConfidence::Heuristic);
        assert_eq!(heuristic_call.dst_file_path, None);

        // Test file tags is_test_file == true and all edges & symbols is_test == true
        let test_extracted = GoAdapter
            .extract("internal/auth/auth_test.go", test_source, &ctx)
            .expect("extract go auth_test.go");
        assert!(test_extracted.is_test_file);
        assert!(!test_extracted.edges.is_empty());
        assert!(test_extracted.edges.iter().all(|e| e.is_test));
        assert!(!test_extracted.symbols.is_empty());
        assert!(test_extracted.symbols.iter().all(|s| s.is_test));
    }
}
