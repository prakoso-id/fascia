use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow};
use tree_sitter::{Node, Parser};

use crate::index::languages::{ExtractedFile, LanguageAdapter, ResolveContext};
use crate::index::packages::{normalize_rel_path, parent_rel_dir};
use crate::ledger::models::{EdgeConfidence, EdgeInput, EdgeKind, SymbolInput};

pub struct RustAdapter;

impl LanguageAdapter for RustAdapter {
    fn language_id(&self) -> &'static str {
        "rust"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["rs"]
    }

    fn extract(
        &self,
        rel_path: &str,
        source: &str,
        ctx: &ResolveContext,
    ) -> Result<ExtractedFile> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .map_err(|e| anyhow!("failed to load tree-sitter-rust grammar: {e}"))?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| anyhow!("failed to parse Rust file '{rel_path}'"))?;

        let norm_path = normalize_rel_path(rel_path);
        let is_test_file = is_rust_test_file(&norm_path);
        let crate_src_dir = determine_crate_src_dir(&norm_path, ctx);
        let file_dir = parent_rel_dir(&norm_path);
        let file_name = norm_path.rsplit('/').next().unwrap_or(&norm_path);
        let is_dir_root_mod = matches!(file_name, "lib.rs" | "main.rs" | "mod.rs");
        let file_mod_dir = if is_dir_root_mod {
            file_dir.clone()
        } else {
            let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
            join_rel(&file_dir, stem)
        };

        let mut extractor = RustExtractor {
            rel_path: norm_path,
            source: source.as_bytes(),
            ctx,
            crate_src_dir,
            file_dir,
            is_dir_root_mod,
            file_mod_dir,
            symbols: Vec::new(),
            edges: Vec::new(),
        };

        let scope = ScopeState {
            is_test: is_test_file,
            inline_mods: Vec::new(),
            type_prefix: None,
            imports: HashMap::new(),
            locals: HashSet::new(),
        };

        extractor.walk_declaration_container(tree.root_node(), scope);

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

#[derive(Clone)]
struct ScopeState {
    is_test: bool,
    inline_mods: Vec<String>,
    type_prefix: Option<String>,
    imports: HashMap<String, ResolvedBinding>,
    locals: HashSet<String>,
}

impl ScopeState {
    fn qualified_prefix(&self, rel_path: &str) -> String {
        let mut parts = vec![rel_path.to_string()];
        parts.extend(self.inline_mods.iter().cloned());
        if let Some(ty) = &self.type_prefix {
            parts.push(ty.clone());
        }
        parts.join("::")
    }
}

struct RustExtractor<'a> {
    rel_path: String,
    source: &'a [u8],
    ctx: &'a ResolveContext<'a>,
    crate_src_dir: String,
    file_dir: String,
    is_dir_root_mod: bool,
    file_mod_dir: String,
    symbols: Vec<SymbolInput>,
    edges: Vec<EdgeInput>,
}

impl<'a> RustExtractor<'a> {
    fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.source).unwrap_or("")
    }

    fn current_mod_dir(&self, scope: &ScopeState) -> String {
        let mut dir = self.file_mod_dir.clone();
        for m in &scope.inline_mods {
            dir = join_rel(&dir, m);
        }
        dir
    }

    fn walk_declaration_container(&mut self, container: Node<'_>, mut scope: ScopeState) {
        // Collect children with their effective `is_test` flag from sibling `#[cfg(test)]` / `#[test]`
        // attributes and inner `#![cfg(test)]` attributes.
        let mut items: Vec<(Node<'_>, bool)> = Vec::new();
        let mut pending_test_attr = false;
        let mut cursor = container.walk();
        for child in container.children(&mut cursor) {
            match child.kind() {
                "inner_attribute_item" => {
                    if is_test_attribute(self.node_text(child)) {
                        scope.is_test = true;
                    }
                }
                "attribute_item" => {
                    if is_test_attribute(self.node_text(child)) {
                        pending_test_attr = true;
                    }
                }
                "line_comment" | "block_comment" => {}
                kind if is_rust_item_kind(kind) => {
                    let item_is_test = scope.is_test || pending_test_attr;
                    pending_test_attr = false;
                    items.push((child, item_is_test));
                }
                _ => {
                    pending_test_attr = false;
                }
            }
        }

        // Phase 1: Register declarations, imports, and local symbol names in this scope.
        for &(item, item_is_test) in &items {
            match item.kind() {
                "use_declaration" => {
                    self.extract_use_declaration(item, item_is_test, &mut scope);
                }
                "mod_item" => {
                    if item.child_by_field_name("body").is_none() {
                        self.extract_external_mod_item(item, item_is_test, &mut scope);
                    }
                }
                "function_item" => {
                    self.record_symbol(item, "function", item_is_test, &mut scope);
                }
                "struct_item" => {
                    self.record_symbol(item, "struct", item_is_test, &mut scope);
                }
                "enum_item" => {
                    self.record_symbol(item, "enum", item_is_test, &mut scope);
                }
                "trait_item" => {
                    self.record_symbol(item, "trait", item_is_test, &mut scope);
                }
                _ => {}
            }
        }

        // Phase 2: Recurse into inline modules, impl blocks, trait bodies, and function bodies.
        for (item, item_is_test) in items {
            match item.kind() {
                "mod_item" => {
                    if let Some(body) = item.child_by_field_name("body") {
                        let mut child_scope = scope.clone();
                        child_scope.is_test = item_is_test;
                        if let Some(name_node) = item.child_by_field_name("name") {
                            let mod_name = self.node_text(name_node).to_string();
                            if !mod_name.is_empty() {
                                child_scope.inline_mods.push(mod_name);
                            }
                        }
                        self.walk_declaration_container(body, child_scope);
                    }
                }
                "impl_item" => {
                    if let Some(body) = item.child_by_field_name("body") {
                        let mut child_scope = scope.clone();
                        child_scope.is_test = item_is_test;
                        child_scope.type_prefix = item
                            .child_by_field_name("type")
                            .map(|n| self.node_text(n).trim().to_string())
                            .filter(|s| !s.is_empty());
                        self.walk_declaration_container(body, child_scope);
                    }
                }
                "trait_item" => {
                    if let Some(body) = item.child_by_field_name("body") {
                        let mut child_scope = scope.clone();
                        child_scope.is_test = item_is_test;
                        child_scope.type_prefix = item
                            .child_by_field_name("name")
                            .map(|n| self.node_text(n).trim().to_string())
                            .filter(|s| !s.is_empty());
                        self.walk_declaration_container(body, child_scope);
                    }
                }
                "function_item" => {
                    if let Some(body) = item.child_by_field_name("body") {
                        let mut fn_scope = scope.clone();
                        fn_scope.is_test = item_is_test;
                        self.walk_block_for_calls(body, &mut fn_scope);
                    }
                }
                _ => {}
            }
        }
    }

    fn record_symbol(
        &mut self,
        node: Node<'_>,
        kind: &str,
        is_test: bool,
        scope: &mut ScopeState,
    ) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.node_text(name_node).trim().to_string();
        if name.is_empty() {
            return;
        }
        let visibility = if has_pub_visibility(node, self.source) {
            "public".to_string()
        } else {
            "private".to_string()
        };
        let qualified_name = format!("{}::{name}", scope.qualified_prefix(&self.rel_path));
        let start_line = node.start_position().row as i64 + 1;
        let end_line = node.end_position().row as i64 + 1;

        scope.locals.insert(name.clone());
        self.symbols.push(SymbolInput {
            name,
            qualified_name,
            kind: kind.to_string(),
            visibility,
            is_test,
            start_line,
            end_line,
        });
    }

    fn extract_external_mod_item(&mut self, node: Node<'_>, is_test: bool, scope: &mut ScopeState) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.node_text(name_node).trim();
        if name.is_empty() {
            return;
        }

        let cur_dir = self.current_mod_dir(scope);
        let mut candidates = vec![
            join_rel(&cur_dir, &format!("{name}.rs")),
            join_rel(&cur_dir, &format!("{name}/mod.rs")),
        ];
        if !self.is_dir_root_mod && scope.inline_mods.is_empty() {
            candidates.push(join_rel(&self.file_dir, &format!("{name}.rs")));
            candidates.push(join_rel(&self.file_dir, &format!("{name}/mod.rs")));
        }

        let resolved = candidates
            .into_iter()
            .find(|c| self.ctx.known_files.contains(c));
        let external = resolved.is_none();

        scope.imports.insert(
            name.to_string(),
            ResolvedBinding {
                dst_file_path: resolved.clone(),
                external,
            },
        );

        let line = node.start_position().row as i64 + 1;
        self.edges.push(EdgeInput {
            src_symbol_id: None,
            dst_file_id: None,
            dst_file_path: resolved,
            dst_symbol_id: None,
            dst_raw: format!("mod {name}"),
            kind: EdgeKind::Import,
            confidence: EdgeConfidence::Exact,
            is_test,
            external,
            line,
        });
    }

    fn extract_use_declaration(&mut self, node: Node<'_>, is_test: bool, scope: &mut ScopeState) {
        let Some(arg) = node.child_by_field_name("argument") else {
            return;
        };
        let kind = if has_pub_visibility(node, self.source) {
            EdgeKind::Export
        } else {
            EdgeKind::Import
        };
        let line = node.start_position().row as i64 + 1;

        let mut expanded = Vec::new();
        self.expand_use_tree(arg, &[], &mut expanded);

        for (segments, alias) in expanded {
            if segments.is_empty() {
                continue;
            }
            let dst_raw = segments.join("::");
            let (dst_file_path, external) = self.resolve_rust_path(&segments, scope);

            let binding_name = alias.or_else(|| segments.last().cloned());
            if let Some(binding) = binding_name
                && binding != "*"
                && binding != "_"
            {
                scope.imports.insert(
                    binding,
                    ResolvedBinding {
                        dst_file_path: dst_file_path.clone(),
                        external,
                    },
                );
            }

            self.edges.push(EdgeInput {
                src_symbol_id: None,
                dst_file_id: None,
                dst_file_path,
                dst_symbol_id: None,
                dst_raw,
                kind,
                confidence: EdgeConfidence::Exact,
                is_test,
                external,
                line,
            });
        }
    }

    fn expand_use_tree(
        &self,
        node: Node<'_>,
        prefix: &[String],
        out: &mut Vec<(Vec<String>, Option<String>)>,
    ) {
        match node.kind() {
            "identifier" | "crate" | "super" => {
                let mut segs = prefix.to_vec();
                segs.push(self.node_text(node).trim().to_string());
                out.push((segs, None));
            }
            "self" => {
                if prefix.is_empty() {
                    out.push((vec!["self".to_string()], None));
                } else {
                    let binding = prefix.last().cloned();
                    out.push((prefix.to_vec(), binding));
                }
            }
            "scoped_identifier" => {
                let mut segs = prefix.to_vec();
                self.collect_path_segments(node, &mut segs);
                out.push((segs, None));
            }
            "use_as_clause" => {
                let alias = node
                    .child_by_field_name("alias")
                    .map(|n| self.node_text(n).trim().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(path) = node.child_by_field_name("path") {
                    let mut segs = prefix.to_vec();
                    if path.kind() != "self" || segs.is_empty() {
                        self.collect_path_segments(path, &mut segs);
                    }
                    out.push((segs, alias));
                }
            }
            "scoped_use_list" => {
                let mut new_prefix = prefix.to_vec();
                if let Some(path) = node.child_by_field_name("path") {
                    self.collect_path_segments(path, &mut new_prefix);
                }
                if let Some(list) = node.child_by_field_name("list") {
                    self.expand_use_tree(list, &new_prefix, out);
                }
            }
            "use_list" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.expand_use_tree(child, prefix, out);
                }
            }
            "use_wildcard" => {
                let mut segs = prefix.to_vec();
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    self.collect_path_segments(child, &mut segs);
                }
                out.push((segs, Some("*".to_string())));
            }
            _ => {}
        }
    }

    fn collect_path_segments(&self, node: Node<'_>, out: &mut Vec<String>) {
        match node.kind() {
            "identifier" | "crate" | "super" | "self" => {
                let text = self.node_text(node).trim();
                if !text.is_empty() {
                    out.push(text.to_string());
                }
            }
            "scoped_identifier" => {
                if let Some(path) = node.child_by_field_name("path") {
                    self.collect_path_segments(path, out);
                }
                if let Some(name) = node.child_by_field_name("name") {
                    let text = self.node_text(name).trim();
                    if !text.is_empty() {
                        out.push(text.to_string());
                    }
                }
            }
            _ => {
                let text = self.node_text(node).trim();
                for part in text.split("::") {
                    let p = part.trim();
                    if !p.is_empty() {
                        out.push(p.to_string());
                    }
                }
            }
        }
    }

    fn resolve_rust_path(&self, segments: &[String], scope: &ScopeState) -> (Option<String>, bool) {
        if segments.is_empty() {
            return (None, true);
        }

        let first = segments[0].as_str();
        match first {
            "crate" => {
                let rest = &segments[1..];
                let resolved = resolve_segments_in_dir(
                    &self.crate_src_dir,
                    rest,
                    self.ctx.known_files,
                )
                .or_else(|| {
                    first_known(
                        &[
                            join_rel(&self.crate_src_dir, "lib.rs"),
                            join_rel(&self.crate_src_dir, "main.rs"),
                        ],
                        self.ctx.known_files,
                    )
                });
                let external = resolved.is_none();
                (resolved, external)
            }
            "self" => {
                let rest = &segments[1..];
                let cur_dir = self.current_mod_dir(scope);
                let resolved = resolve_segments_in_dir(&cur_dir, rest, self.ctx.known_files)
                    .or_else(|| {
                        self.ctx
                            .known_files
                            .contains(&self.rel_path)
                            .then(|| self.rel_path.clone())
                    });
                let external = resolved.is_none();
                (resolved, external)
            }
            "super" => {
                let mut super_count = 0usize;
                while super_count < segments.len() && segments[super_count] == "super" {
                    super_count += 1;
                }
                let rest = &segments[super_count..];
                let cur_dir = self.current_mod_dir(scope);
                let mut parts: Vec<&str> = cur_dir
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .collect();
                for _ in 0..super_count {
                    parts.pop();
                }
                let base_dir = parts.join("/");
                let resolved = resolve_segments_in_dir(&base_dir, rest, self.ctx.known_files)
                    .or_else(|| {
                        let mut fallbacks = Vec::new();
                        if !base_dir.is_empty() {
                            fallbacks.push(format!("{base_dir}.rs"));
                        }
                        fallbacks.push(join_rel(&base_dir, "mod.rs"));
                        fallbacks.push(join_rel(&base_dir, "lib.rs"));
                        fallbacks.push(join_rel(&base_dir, "main.rs"));
                        first_known(&fallbacks, self.ctx.known_files)
                    });
                let external = resolved.is_none();
                (resolved, external)
            }
            _ => {
                if let Some(pkg_root) = self.ctx.packages.resolve_package_root("rust", first) {
                    let ws_src_dir = join_rel(pkg_root, "src");
                    let rest = &segments[1..];
                    let resolved =
                        resolve_segments_in_dir(&ws_src_dir, rest, self.ctx.known_files)
                            .or_else(|| {
                                first_known(
                                    &[
                                        join_rel(&ws_src_dir, "lib.rs"),
                                        join_rel(&ws_src_dir, "main.rs"),
                                        join_rel(pkg_root, "lib.rs"),
                                        join_rel(pkg_root, "main.rs"),
                                    ],
                                    self.ctx.known_files,
                                )
                            });
                    let external = resolved.is_none();
                    (resolved, external)
                } else {
                    (None, true)
                }
            }
        }
    }

    fn walk_block_for_calls(&mut self, node: Node<'_>, scope: &mut ScopeState) {
        match node.kind() {
            "use_declaration" => {
                self.extract_use_declaration(node, scope.is_test, scope);
                return;
            }
            "call_expression" => {
                self.extract_call_expression(node, scope);
            }
            "function_item" => {
                // Nested function inside a block
                self.record_symbol(node, "function", scope.is_test, scope);
                if let Some(body) = node.child_by_field_name("body") {
                    let mut nested = scope.clone();
                    self.walk_block_for_calls(body, &mut nested);
                }
                return;
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.walk_block_for_calls(child, scope);
        }
    }

    fn extract_call_expression(&mut self, node: Node<'_>, scope: &ScopeState) {
        let Some(mut func) = node.child_by_field_name("function") else {
            return;
        };
        while func.kind() == "generic_function" {
            let Some(inner) = func.child_by_field_name("function") else {
                break;
            };
            func = inner;
        }

        let line = node.start_position().row as i64 + 1;
        let dst_raw = self.node_text(func).trim().to_string();
        if dst_raw.is_empty() {
            return;
        }

        let (confidence, dst_file_path, external) = match func.kind() {
            "identifier" => {
                if let Some(binding) = scope.imports.get(&dst_raw) {
                    (
                        EdgeConfidence::Scoped,
                        binding.dst_file_path.clone(),
                        binding.external,
                    )
                } else if scope.locals.contains(&dst_raw) {
                    (EdgeConfidence::Scoped, Some(self.rel_path.clone()), false)
                } else {
                    (EdgeConfidence::Heuristic, None, false)
                }
            }
            "scoped_identifier" => {
                let mut segs = Vec::new();
                self.collect_path_segments(func, &mut segs);
                if let Some(first) = segs.first().map(String::as_str) {
                    if matches!(first, "crate" | "super" | "self")
                        || self.ctx.packages.resolve_package_root("rust", first).is_some()
                    {
                        let (path, ext) = self.resolve_rust_path(&segs, scope);
                        (EdgeConfidence::Scoped, path, ext)
                    } else if let Some(binding) = scope.imports.get(first) {
                        (
                            EdgeConfidence::Scoped,
                            binding.dst_file_path.clone(),
                            binding.external,
                        )
                    } else if scope.locals.contains(first) {
                        (EdgeConfidence::Scoped, Some(self.rel_path.clone()), false)
                    } else {
                        (EdgeConfidence::Heuristic, None, false)
                    }
                } else {
                    (EdgeConfidence::Heuristic, None, false)
                }
            }
            "field_expression" => (EdgeConfidence::Heuristic, None, false),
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
            is_test: scope.is_test,
            external,
            line,
        });
    }
}

fn is_rust_test_file(rel_path: &str) -> bool {
    rel_path.starts_with("tests/")
        || rel_path.contains("/tests/")
        || rel_path.ends_with("_test.rs")
}

fn is_rust_item_kind(kind: &str) -> bool {
    matches!(
        kind,
        "use_declaration"
            | "mod_item"
            | "function_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "impl_item"
            | "type_item"
            | "const_item"
            | "static_item"
            | "macro_definition"
            | "extern_crate_declaration"
            | "foreign_mod_item"
    )
}

fn is_test_attribute(text: &str) -> bool {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(inner) = compact
        .strip_prefix("#![")
        .or_else(|| compact.strip_prefix("#["))
        .and_then(|s| s.strip_suffix(']'))
    else {
        return false;
    };

    let attr_path = inner.split(['(', '=']).next().unwrap_or("");
    if attr_path == "test" || attr_path.ends_with("::test") {
        return true;
    }

    if attr_path == "cfg"
        && let Some(cfg_body) = inner
            .strip_prefix("cfg(")
            .and_then(|s| s.strip_suffix(')'))
    {
        return cfg_expr_has_positive_test(cfg_body);
    }

    false
}

fn cfg_expr_has_positive_test(expr: &str) -> bool {
    let expr = expr.trim();
    if expr == "test" {
        return true;
    }
    if let Some(inner) = expr.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_commas(inner)
            .into_iter()
            .any(cfg_expr_has_positive_test);
    }
    if let Some(inner) = expr.strip_prefix("any(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_commas(inner)
            .into_iter()
            .any(cfg_expr_has_positive_test);
    }
    false
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    let mut start = 0usize;

    for (idx, ch) in s.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn has_pub_visibility(node: Node<'_>, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "visibility_modifier" {
            let text = child.utf8_text(source).unwrap_or("").trim();
            if text.starts_with("pub") {
                return true;
            }
        }
    }
    false
}

fn determine_crate_src_dir(rel_path: &str, ctx: &ResolveContext) -> String {
    if let Some(pkg) = ctx.packages.owning_package_for_language(rel_path, "rust") {
        let src_dir = join_rel(&pkg.root, "src");
        let prefix = format!("{src_dir}/");
        if rel_path.starts_with(&prefix)
            || ctx.known_files.contains(&join_rel(&src_dir, "lib.rs"))
            || ctx.known_files.contains(&join_rel(&src_dir, "main.rs"))
        {
            return src_dir;
        }
        return pkg.root.clone();
    }

    if let Some(idx) = rel_path.find("/src/") {
        return rel_path[..idx + 4].to_string();
    }
    if rel_path.starts_with("src/") {
        return "src".to_string();
    }
    String::new()
}

fn resolve_segments_in_dir(
    base_dir: &str,
    segments: &[String],
    known_files: &HashSet<String>,
) -> Option<String> {
    for len in (1..=segments.len()).rev() {
        let sub = segments[..len].join("/");
        let joined = join_rel(base_dir, &sub);
        let rs_candidate = format!("{joined}.rs");
        if known_files.contains(&rs_candidate) {
            return Some(rs_candidate);
        }
        let mod_candidate = format!("{joined}/mod.rs");
        if known_files.contains(&mod_candidate) {
            return Some(mod_candidate);
        }
    }
    None
}

fn first_known(candidates: &[String], known_files: &HashSet<String>) -> Option<String> {
    candidates
        .iter()
        .find(|c| known_files.contains(c.as_str()))
        .cloned()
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
    fn test_rust_resolves_mod_crate_super_workspace_and_external() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("crates/app/src/api")).unwrap();
        fs::create_dir_all(root.join("crates/app/src/ledger")).unwrap();
        fs::create_dir_all(root.join("crates/my-workspace-crate/src")).unwrap();

        fs::write(
            root.join("crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/my-workspace-crate/Cargo.toml"),
            "[package]\nname = \"my-workspace-crate\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let source = r#"
mod sub;

use crate::ledger::StateDb;
use super::helper;
use my_workspace_crate::Foo;
use serde::Serialize;
pub use crate::ledger::models::{EdgeInput, SymbolInput};

pub fn run() {}
"#;

        let mut known_files = HashSet::new();
        for f in [
            "crates/app/src/lib.rs",
            "crates/app/src/api/mod.rs",
            "crates/app/src/api/sub.rs",
            "crates/app/src/helper.rs",
            "crates/app/src/ledger/mod.rs",
            "crates/app/src/ledger/models.rs",
            "crates/my-workspace-crate/src/lib.rs",
        ] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = RustAdapter
            .extract("crates/app/src/api/mod.rs", source, &ctx)
            .expect("extract rust");

        assert!(!extracted.is_test_file);

        // mod sub; -> crates/app/src/api/sub.rs
        let mod_edge = extracted
            .edges
            .iter()
            .find(|e| e.dst_file_path.as_deref() == Some("crates/app/src/api/sub.rs"))
            .expect("expected mod sub; edge");
        assert!(!mod_edge.external);
        assert_eq!(mod_edge.confidence, EdgeConfidence::Exact);
        assert_eq!(mod_edge.kind, EdgeKind::Import);

        // use crate::ledger::StateDb; -> crates/app/src/ledger/mod.rs
        let crate_edge = extracted
            .edges
            .iter()
            .find(|e| {
                e.dst_file_path.as_deref() == Some("crates/app/src/ledger/mod.rs")
                    && e.kind == EdgeKind::Import
            })
            .expect("expected use crate::ledger::StateDb edge");
        assert!(!crate_edge.external);
        assert_eq!(crate_edge.confidence, EdgeConfidence::Exact);

        // use super::helper; -> crates/app/src/helper.rs
        let super_edge = extracted
            .edges
            .iter()
            .find(|e| e.dst_file_path.as_deref() == Some("crates/app/src/helper.rs"))
            .expect("expected use super::helper edge");
        assert!(!super_edge.external);
        assert_eq!(super_edge.confidence, EdgeConfidence::Exact);

        // use my_workspace_crate::Foo; -> crates/my-workspace-crate/src/lib.rs
        let ws_edge = extracted
            .edges
            .iter()
            .find(|e| e.dst_file_path.as_deref() == Some("crates/my-workspace-crate/src/lib.rs"))
            .expect("expected workspace crate edge");
        assert!(!ws_edge.external);
        assert_eq!(ws_edge.confidence, EdgeConfidence::Exact);

        // use serde::Serialize; -> external
        let ext_edge = extracted
            .edges
            .iter()
            .find(|e| e.dst_raw.contains("serde"))
            .expect("expected serde external edge");
        assert!(ext_edge.external);
        assert_eq!(ext_edge.dst_file_path, None);

        // pub use crate::ledger::models::{EdgeInput, SymbolInput}; -> Export to models.rs
        let export_edges: Vec<_> = extracted
            .edges
            .iter()
            .filter(|e| {
                e.dst_file_path.as_deref() == Some("crates/app/src/ledger/models.rs")
                    && e.kind == EdgeKind::Export
            })
            .collect();
        assert!(
            !export_edges.is_empty(),
            "expected pub use to emit Export edge to models.rs"
        );
        assert!(
            export_edges
                .iter()
                .all(|e| !e.external && e.confidence == EdgeConfidence::Exact)
        );
    }

    #[test]
    fn test_rust_cfg_test_ast_tagging() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let source = r#"
use crate::ledger::StateDb;

pub struct ProductionService;

pub fn prod_fn() {}

#[cfg(test)]
mod tests {
    use crate::cli::Args;

    fn test_it() {}
}
"#;

        let mut known_files = HashSet::new();
        for f in [
            "src/lib.rs",
            "src/service.rs",
            "src/ledger.rs",
            "src/cli.rs",
        ] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = RustAdapter
            .extract("src/service.rs", source, &ctx)
            .expect("extract rust");

        assert!(!extracted.is_test_file);

        let prod_edge = extracted
            .edges
            .iter()
            .find(|e| e.dst_file_path.as_deref() == Some("src/ledger.rs"))
            .expect("expected production import edge");
        assert!(!prod_edge.is_test);

        let test_edge = extracted
            .edges
            .iter()
            .find(|e| e.dst_file_path.as_deref() == Some("src/cli.rs"))
            .expect("expected test import edge inside #[cfg(test)]");
        assert!(test_edge.is_test);

        let prod_sym = extracted
            .symbols
            .iter()
            .find(|s| s.name == "prod_fn")
            .expect("expected prod_fn symbol");
        assert!(!prod_sym.is_test);

        let prod_struct = extracted
            .symbols
            .iter()
            .find(|s| s.name == "ProductionService")
            .expect("expected ProductionService symbol");
        assert!(!prod_struct.is_test);

        let test_sym = extracted
            .symbols
            .iter()
            .find(|s| s.name == "test_it")
            .expect("expected test_it symbol");
        assert!(test_sym.is_test);
    }

    #[test]
    fn test_rust_scoped_vs_heuristic_calls() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let source = r#"
use crate::ledger::open_db;

fn local_helper() {}

pub fn run(obj: Foo) {
    open_db();
    local_helper();
    obj.new();
}
"#;

        let mut known_files = HashSet::new();
        for f in ["src/lib.rs", "src/app.rs", "src/ledger.rs"] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = RustAdapter
            .extract("src/app.rs", source, &ctx)
            .expect("extract rust");

        let imported_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw.contains("open_db"))
            .expect("expected call to open_db");
        assert_eq!(imported_call.confidence, EdgeConfidence::Scoped);
        assert_eq!(imported_call.dst_file_path.as_deref(), Some("src/ledger.rs"));

        let local_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw.contains("local_helper"))
            .expect("expected call to local_helper");
        assert_eq!(local_call.confidence, EdgeConfidence::Scoped);
        assert_eq!(local_call.dst_file_path.as_deref(), Some("src/app.rs"));

        let method_call = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw.contains("new"))
            .expect("expected heuristic call to obj.new()");
        assert_eq!(method_call.confidence, EdgeConfidence::Heuristic);
        assert_eq!(method_call.dst_file_path, None);
    }

    #[test]
    fn test_rust_tokio_test_args_and_middle_cfg_all_test_attributes() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let source = r#"
#[tokio::test(flavor = "multi_thread")]
async fn async_multi_thread_test() {}

#[cfg(all(unix, test, feature = "foo"))]
fn unix_middle_test_helper() {}

#[cfg(not(test))]
fn prod_only_fn() {}

#[cfg(all(unix, not(test)))]
fn unix_prod_only_fn() {}
"#;

        let mut known_files = HashSet::new();
        known_files.insert("src/lib.rs".to_string());

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = RustAdapter
            .extract("src/lib.rs", source, &ctx)
            .expect("extract rust");

        let tokio_sym = extracted
            .symbols
            .iter()
            .find(|s| s.name == "async_multi_thread_test")
            .expect("expected async_multi_thread_test symbol");
        assert!(
            tokio_sym.is_test,
            "#[tokio::test(flavor = \"multi_thread\")] must set is_test == true"
        );

        let middle_cfg_sym = extracted
            .symbols
            .iter()
            .find(|s| s.name == "unix_middle_test_helper")
            .expect("expected unix_middle_test_helper symbol");
        assert!(
            middle_cfg_sym.is_test,
            "#[cfg(all(unix, test, feature = \"foo\"))] must set is_test == true"
        );

        let prod_only_sym = extracted
            .symbols
            .iter()
            .find(|s| s.name == "prod_only_fn")
            .expect("expected prod_only_fn symbol");
        assert!(
            !prod_only_sym.is_test,
            "#[cfg(not(test))] must keep is_test == false"
        );

        let unix_prod_sym = extracted
            .symbols
            .iter()
            .find(|s| s.name == "unix_prod_only_fn")
            .expect("expected unix_prod_only_fn symbol");
        assert!(
            !unix_prod_sym.is_test,
            "#[cfg(all(unix, not(test)))] must keep is_test == false"
        );
    }

    #[test]
    fn test_rust_polyglot_monorepo_resolves_crate_root_over_nested_package_json() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("src/web")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"polyglot-rust\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/web/package.json"),
            r#"{"name": "@polyglot/web", "version": "1.0.0"}"#,
        )
        .unwrap();

        let source = "use crate::core::engine;\npub fn handle() { engine(); }\n";

        let mut known_files = HashSet::new();
        for f in ["src/lib.rs", "src/core.rs", "src/web/handler.rs"] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = RustAdapter
            .extract("src/web/handler.rs", source, &ctx)
            .expect("extract rust in polyglot repo");

        let core_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_file_path.as_deref() == Some("src/core.rs"))
            .expect("expected crate::core::engine to resolve via root Cargo.toml to src/core.rs");
        assert!(!core_edge.external);
    }
}
