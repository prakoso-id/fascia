use std::collections::{HashMap, HashSet};
use std::fs;

use anyhow::{Result, anyhow};
use serde_json::Value;
use tree_sitter::{Node, Parser};

use crate::index::languages::{ExtractedFile, LanguageAdapter, ResolveContext};
use crate::index::packages::{normalize_rel_path, parent_rel_dir};
use crate::ledger::models::{EdgeConfidence, EdgeInput, EdgeKind, SymbolInput};

pub struct TypeScriptAdapter;

impl LanguageAdapter for TypeScriptAdapter {
    fn language_id(&self) -> &'static str {
        "typescript"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["ts", "tsx", "js", "jsx", "mjs", "cjs"]
    }

    fn extract(
        &self,
        rel_path: &str,
        source: &str,
        ctx: &ResolveContext,
    ) -> Result<ExtractedFile> {
        let norm_path = normalize_rel_path(rel_path);
        let ext = norm_path
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();

        let mut parser = Parser::new();
        let language = match ext.as_str() {
            "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
            "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
            _ => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        };
        parser
            .set_language(&language)
            .map_err(|e| anyhow!("failed to load tree-sitter grammar for '{rel_path}': {e}"))?;

        let tree = parser
            .parse(source, None)
            .ok_or_else(|| anyhow!("failed to parse TypeScript/JS file '{rel_path}'"))?;

        let is_test_file = is_ts_test_file(&norm_path);
        let tsconfig = load_nearest_tsconfig(ctx, &norm_path);

        let mut extractor = TsExtractor {
            rel_path: norm_path,
            source: source.as_bytes(),
            ctx,
            tsconfig,
            is_test: is_test_file,
            symbols: Vec::new(),
            edges: Vec::new(),
            imported_bindings: HashMap::new(),
            local_symbols: HashSet::new(),
        };

        let root = tree.root_node();
        extractor.collect_top_level(root);
        extractor.walk_for_calls_and_requires(root);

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

struct TsConfigPaths {
    base_dir: String,
    has_base_url: bool,
    paths: Vec<(String, Vec<String>)>,
}

struct TsExtractor<'a> {
    rel_path: String,
    source: &'a [u8],
    ctx: &'a ResolveContext<'a>,
    tsconfig: Option<TsConfigPaths>,
    is_test: bool,
    symbols: Vec<SymbolInput>,
    edges: Vec<EdgeInput>,
    imported_bindings: HashMap<String, ResolvedBinding>,
    local_symbols: HashSet<String>,
}

impl<'a> TsExtractor<'a> {
    fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.source).unwrap_or("")
    }

    fn collect_top_level(&mut self, root: Node<'_>) {
        let mut cursor = root.walk();
        for child in root.named_children(&mut cursor) {
            match child.kind() {
                "import_statement" => self.extract_import_statement(child),
                "export_statement" => self.extract_export_statement(child),
                "function_declaration" | "generator_function_declaration" => {
                    self.extract_function_declaration(child, "private");
                }
                "class_declaration" | "abstract_class_declaration" => {
                    self.extract_class_declaration(child, "private");
                }
                "interface_declaration" => {
                    self.extract_named_declaration(child, "interface", "private");
                }
                "type_alias_declaration" => {
                    self.extract_named_declaration(child, "type", "private");
                }
                "enum_declaration" => {
                    self.extract_named_declaration(child, "enum", "private");
                }
                "lexical_declaration" | "variable_declaration" => {
                    self.extract_variable_declaration(child, "private");
                }
                _ => {}
            }
        }
    }

    fn extract_import_statement(&mut self, node: Node<'_>) {
        let Some(source_node) = node.child_by_field_name("source") else {
            // Handle TypeScript `import x = require("./y")` if represented inside import_statement
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "import_require_clause"
                    && let Some(src) = child.child_by_field_name("source")
                {
                    let specifier = unquote_js_string(self.node_text(src));
                    if !specifier.is_empty() {
                        let line = node.start_position().row as i64 + 1;
                        let resolved = self.resolve_specifier(&specifier);
                        let binding = ResolvedBinding {
                            dst_file_path: resolved.clone(),
                            external: resolved.is_none(),
                        };
                        let mut c2 = node.walk();
                        for sibling in node.named_children(&mut c2) {
                            if sibling.kind() == "identifier" {
                                let name = self.node_text(sibling).trim();
                                if !name.is_empty() {
                                    self.imported_bindings
                                        .insert(name.to_string(), binding.clone());
                                }
                            }
                        }
                        self.push_module_edge(specifier, resolved, EdgeKind::Import, line);
                    }
                }
            }
            return;
        };

        let specifier = unquote_js_string(self.node_text(source_node));
        if specifier.is_empty() {
            return;
        }
        let line = node.start_position().row as i64 + 1;
        let resolved = self.resolve_specifier(&specifier);
        let binding = ResolvedBinding {
            dst_file_path: resolved.clone(),
            external: resolved.is_none(),
        };

        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "import_clause" {
                self.collect_import_clause_bindings(child, &binding);
            }
        }

        self.push_module_edge(specifier, resolved, EdgeKind::Import, line);
    }

    fn collect_import_clause_bindings(&mut self, clause: Node<'_>, binding: &ResolvedBinding) {
        let mut cursor = clause.walk();
        for child in clause.named_children(&mut cursor) {
            match child.kind() {
                "identifier" => {
                    let name = self.node_text(child).trim();
                    if !name.is_empty() {
                        self.imported_bindings
                            .insert(name.to_string(), binding.clone());
                    }
                }
                "namespace_import" => {
                    let mut c = child.walk();
                    for sub in child.named_children(&mut c) {
                        if sub.kind() == "identifier" {
                            let name = self.node_text(sub).trim();
                            if !name.is_empty() {
                                self.imported_bindings
                                    .insert(name.to_string(), binding.clone());
                            }
                        }
                    }
                }
                "named_imports" => {
                    let mut c = child.walk();
                    for spec in child.named_children(&mut c) {
                        if spec.kind() == "import_specifier" {
                            let local = spec
                                .child_by_field_name("alias")
                                .or_else(|| spec.child_by_field_name("name"));
                            if let Some(id) = local {
                                let name = self.node_text(id).trim();
                                if !name.is_empty() {
                                    self.imported_bindings
                                        .insert(name.to_string(), binding.clone());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn extract_export_statement(&mut self, node: Node<'_>) {
        if let Some(source_node) = node.child_by_field_name("source") {
            let specifier = unquote_js_string(self.node_text(source_node));
            if !specifier.is_empty() {
                let line = node.start_position().row as i64 + 1;
                let resolved = self.resolve_specifier(&specifier);
                self.push_module_edge(specifier, resolved, EdgeKind::Export, line);
            }
        }

        if let Some(decl) = node.child_by_field_name("declaration") {
            match decl.kind() {
                "function_declaration" | "generator_function_declaration" => {
                    self.extract_function_declaration(decl, "public");
                }
                "class_declaration" | "abstract_class_declaration" => {
                    self.extract_class_declaration(decl, "public");
                }
                "interface_declaration" => {
                    self.extract_named_declaration(decl, "interface", "public");
                }
                "type_alias_declaration" => {
                    self.extract_named_declaration(decl, "type", "public");
                }
                "enum_declaration" => {
                    self.extract_named_declaration(decl, "enum", "public");
                }
                "lexical_declaration" | "variable_declaration" => {
                    self.extract_variable_declaration(decl, "public");
                }
                _ => {}
            }
        }
    }

    fn extract_function_declaration(&mut self, node: Node<'_>, visibility: &str) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.node_text(name_node).trim().to_string();
        if name.is_empty() {
            return;
        }
        let qualified_name = format!("{}::{name}", self.rel_path);
        self.local_symbols.insert(name.clone());
        self.symbols.push(SymbolInput {
            name,
            qualified_name,
            kind: "function".to_string(),
            visibility: visibility.to_string(),
            is_test: self.is_test,
            start_line: node.start_position().row as i64 + 1,
            end_line: node.end_position().row as i64 + 1,
        });
    }

    fn extract_class_declaration(&mut self, node: Node<'_>, visibility: &str) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let class_name = self.node_text(name_node).trim().to_string();
        if class_name.is_empty() {
            return;
        }
        let qualified_name = format!("{}::{class_name}", self.rel_path);
        self.local_symbols.insert(class_name.clone());
        self.symbols.push(SymbolInput {
            name: class_name.clone(),
            qualified_name,
            kind: "class".to_string(),
            visibility: visibility.to_string(),
            is_test: self.is_test,
            start_line: node.start_position().row as i64 + 1,
            end_line: node.end_position().row as i64 + 1,
        });

        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            for member in body.named_children(&mut cursor) {
                if member.kind() == "method_definition"
                    && let Some(method_name_node) = member.child_by_field_name("name")
                {
                    let method_name = self.node_text(method_name_node).trim().to_string();
                    if method_name.is_empty() {
                        continue;
                    }
                    let method_vis = self.method_visibility(member);
                    let method_qname = format!("{}::{class_name}::{method_name}", self.rel_path);
                    self.symbols.push(SymbolInput {
                        name: method_name,
                        qualified_name: method_qname,
                        kind: "method".to_string(),
                        visibility: method_vis,
                        is_test: self.is_test,
                        start_line: member.start_position().row as i64 + 1,
                        end_line: member.end_position().row as i64 + 1,
                    });
                }
            }
        }
    }

    fn method_visibility(&self, method: Node<'_>) -> String {
        let mut cursor = method.walk();
        for child in method.named_children(&mut cursor) {
            if child.kind() == "accessibility_modifier" {
                let text = self.node_text(child).trim();
                if text == "private" || text == "protected" {
                    return "private".to_string();
                }
                return "public".to_string();
            }
        }
        "public".to_string()
    }

    fn extract_named_declaration(&mut self, node: Node<'_>, kind: &str, visibility: &str) {
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.node_text(name_node).trim().to_string();
        if name.is_empty() {
            return;
        }
        let qualified_name = format!("{}::{name}", self.rel_path);
        self.local_symbols.insert(name.clone());
        self.symbols.push(SymbolInput {
            name,
            qualified_name,
            kind: kind.to_string(),
            visibility: visibility.to_string(),
            is_test: self.is_test,
            start_line: node.start_position().row as i64 + 1,
            end_line: node.end_position().row as i64 + 1,
        });
    }

    fn extract_variable_declaration(&mut self, node: Node<'_>, visibility: &str) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = child.child_by_field_name("name") else {
                continue;
            };
            let Some(value_node) = child.child_by_field_name("value") else {
                continue;
            };

            if matches!(
                value_node.kind(),
                "arrow_function" | "function_expression" | "generator_function"
            ) && name_node.kind() == "identifier"
            {
                let name = self.node_text(name_node).trim().to_string();
                if !name.is_empty() {
                    let qualified_name = format!("{}::{name}", self.rel_path);
                    self.local_symbols.insert(name.clone());
                    self.symbols.push(SymbolInput {
                        name,
                        qualified_name,
                        kind: "function".to_string(),
                        visibility: visibility.to_string(),
                        is_test: self.is_test,
                        start_line: child.start_position().row as i64 + 1,
                        end_line: child.end_position().row as i64 + 1,
                    });
                }
            } else if value_node.kind() == "call_expression"
                && let Some(specifier) = self.extract_require_specifier(value_node)
            {
                let resolved = self.resolve_specifier(&specifier);
                let binding = ResolvedBinding {
                    dst_file_path: resolved.clone(),
                    external: resolved.is_none(),
                };
                self.collect_pattern_bindings(name_node, &binding);
            }
        }
    }

    fn collect_pattern_bindings(&mut self, pattern: Node<'_>, binding: &ResolvedBinding) {
        match pattern.kind() {
            "identifier" => {
                let name = self.node_text(pattern).trim();
                if !name.is_empty() {
                    self.imported_bindings
                        .insert(name.to_string(), binding.clone());
                }
            }
            "object_pattern" => {
                let mut cursor = pattern.walk();
                for child in pattern.named_children(&mut cursor) {
                    match child.kind() {
                        "shorthand_property_identifier_pattern" => {
                            let name = self.node_text(child).trim();
                            if !name.is_empty() {
                                self.imported_bindings
                                    .insert(name.to_string(), binding.clone());
                            }
                        }
                        "pair_pattern" => {
                            if let Some(val) = child.child_by_field_name("value") {
                                self.collect_pattern_bindings(val, binding);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn walk_for_calls_and_requires(&mut self, node: Node<'_>) {
        if node.kind() == "call_expression" {
            if let Some(specifier) = self.extract_require_specifier(node) {
                let line = node.start_position().row as i64 + 1;
                let resolved = self.resolve_specifier(&specifier);
                self.push_module_edge(specifier, resolved, EdgeKind::Import, line);
                return;
            }
            self.extract_call_expression(node);
        }

        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.walk_for_calls_and_requires(child);
        }
    }

    fn extract_require_specifier(&self, call_node: Node<'_>) -> Option<String> {
        let func = call_node.child_by_field_name("function")?;
        if func.kind() != "identifier" || self.node_text(func).trim() != "require" {
            return None;
        }
        let args = call_node.child_by_field_name("arguments")?;
        let mut cursor = args.walk();
        let first_arg = args.named_children(&mut cursor).next()?;
        if first_arg.kind() != "string" {
            return None;
        }
        let spec = unquote_js_string(self.node_text(first_arg));
        (!spec.is_empty()).then_some(spec)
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
            "member_expression" => {
                if let Some(object) = func.child_by_field_name("object")
                    && object.kind() == "identifier"
                {
                    let obj_name = self.node_text(object).trim();
                    if let Some(binding) = self.imported_bindings.get(obj_name) {
                        (
                            EdgeConfidence::Scoped,
                            binding.dst_file_path.clone(),
                            binding.external,
                        )
                    } else {
                        (EdgeConfidence::Heuristic, None, false)
                    }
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

    fn push_module_edge(
        &mut self,
        specifier: String,
        resolved: Option<String>,
        kind: EdgeKind,
        line: i64,
    ) {
        let external = resolved.is_none();
        self.edges.push(EdgeInput {
            src_symbol_id: None,
            dst_file_id: None,
            dst_file_path: resolved,
            dst_symbol_id: None,
            dst_raw: specifier,
            kind,
            confidence: EdgeConfidence::Exact,
            is_test: self.is_test,
            external,
            line,
        });
    }

    fn resolve_specifier(&self, specifier: &str) -> Option<String> {
        let spec = specifier.trim();
        if spec.is_empty() {
            return None;
        }

        // 1. Relative path
        if spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../") {
            let cur_dir = parent_rel_dir(&self.rel_path);
            let joined = normalize_join(&cur_dir, spec)?;
            return resolve_ts_candidate(&joined, self.ctx.known_files);
        }

        // 2. tsconfig.json compilerOptions.{paths, baseUrl}
        if let Some(tsconfig) = &self.tsconfig
            && let Some(resolved) = self.resolve_via_tsconfig(spec, tsconfig)
        {
            return Some(resolved);
        }

        // 3. Monorepo workspace package via PackageRegistry
        if let Some(resolved) = self.resolve_workspace_package(spec) {
            return Some(resolved);
        }

        None
    }

    fn resolve_via_tsconfig(&self, spec: &str, tsconfig: &TsConfigPaths) -> Option<String> {
        for (pattern, targets) in &tsconfig.paths {
            if let Some(wildcard_match) = match_tsconfig_pattern(pattern, spec) {
                for target in targets {
                    let substituted = if let Some(star) = wildcard_match {
                        target.replacen('*', star, 1)
                    } else {
                        target.clone()
                    };
                    if let Some(joined) = normalize_join(&tsconfig.base_dir, &substituted)
                        && let Some(resolved) = resolve_ts_candidate(&joined, self.ctx.known_files)
                    {
                        return Some(resolved);
                    }
                }
            }
        }

        if tsconfig.has_base_url
            && let Some(joined) = normalize_join(&tsconfig.base_dir, spec)
            && let Some(resolved) = resolve_ts_candidate(&joined, self.ctx.known_files)
        {
            return Some(resolved);
        }

        None
    }

    fn resolve_workspace_package(&self, spec: &str) -> Option<String> {
        let (pkg_name, subpath) = split_npm_specifier(spec)?;
        let pkg_root = self
            .ctx
            .packages
            .resolve_package_root("typescript", pkg_name)?;

        if !subpath.is_empty() {
            if let Some(joined) = normalize_join(pkg_root, subpath)
                && let Some(resolved) = resolve_ts_candidate(&joined, self.ctx.known_files)
            {
                return Some(resolved);
            }
            if let Some(joined_src) = normalize_join(&join_rel(pkg_root, "src"), subpath)
                && let Some(resolved) = resolve_ts_candidate(&joined_src, self.ctx.known_files)
            {
                return Some(resolved);
            }
            return None;
        }

        // Check package.json main/module/types entries if present
        let pkg_json_path = self.ctx.repo_root.join(join_rel(pkg_root, "package.json"));
        if let Ok(raw) = fs::read_to_string(&pkg_json_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
        {
            for field in ["module", "main", "types"] {
                if let Some(entry) = val.get(field).and_then(Value::as_str)
                    && let Some(joined) = normalize_join(pkg_root, entry)
                    && let Some(resolved) = resolve_ts_candidate(&joined, self.ctx.known_files)
                {
                    return Some(resolved);
                }
            }
        }

        // Fallback to common workspace entry points
        for candidate_sub in ["src/index", "index"] {
            if let Some(joined) = normalize_join(pkg_root, candidate_sub)
                && let Some(resolved) = resolve_ts_candidate(&joined, self.ctx.known_files)
            {
                return Some(resolved);
            }
        }

        None
    }
}

fn is_ts_test_file(norm_path: &str) -> bool {
    let mut parts = norm_path.split('/');
    let Some(file_name) = parts.next_back() else {
        return false;
    };
    if file_name.contains(".test.") || file_name.contains(".spec.") {
        return true;
    }
    parts.any(|seg| seg == "__tests__" || seg == "tests")
}

fn unquote_js_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('`') && trimmed.ends_with('`')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn split_npm_specifier(spec: &str) -> Option<(&str, &str)> {
    if spec.starts_with('@') {
        let mut parts = spec.splitn(3, '/');
        let scope = parts.next()?;
        let name = parts.next()?;
        if scope.len() <= 1 || name.is_empty() {
            return None;
        }
        let pkg_len = scope.len() + 1 + name.len();
        let pkg_name = &spec[..pkg_len];
        let subpath = parts.next().unwrap_or("");
        Some((pkg_name, subpath))
    } else {
        let mut parts = spec.splitn(2, '/');
        let pkg_name = parts.next()?;
        if pkg_name.is_empty() {
            return None;
        }
        let subpath = parts.next().unwrap_or("");
        Some((pkg_name, subpath))
    }
}

fn resolve_ts_candidate(candidate: &str, known_files: &HashSet<String>) -> Option<String> {
    let cleaned = candidate.trim_matches('/');
    if !cleaned.is_empty() && known_files.contains(cleaned) {
        return Some(cleaned.to_string());
    }

    // TypeScript ESM allows importing `.ts`/`.tsx` via `.js`/`.jsx`/`.mjs`/`.cjs`
    for js_ext in [".js", ".jsx", ".mjs", ".cjs"] {
        if let Some(stem) = cleaned.strip_suffix(js_ext) {
            for ts_ext in [".ts", ".tsx"] {
                let mapped = format!("{stem}{ts_ext}");
                if known_files.contains(&mapped) {
                    return Some(mapped);
                }
            }
        }
    }

    if !cleaned.is_empty() {
        for ext in [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"] {
            let with_ext = format!("{cleaned}{ext}");
            if known_files.contains(&with_ext) {
                return Some(with_ext);
            }
        }
    }

    for idx_file in ["index.ts", "index.tsx", "index.js", "index.jsx"] {
        let with_idx = if cleaned.is_empty() {
            idx_file.to_string()
        } else {
            format!("{cleaned}/{idx_file}")
        };
        if known_files.contains(&with_idx) {
            return Some(with_idx);
        }
    }

    None
}

fn load_nearest_tsconfig(ctx: &ResolveContext, norm_path: &str) -> Option<TsConfigPaths> {
    let mut dir = parent_rel_dir(norm_path);
    loop {
        let tsconfig_rel = join_rel(&dir, "tsconfig.json");
        let tsconfig_abs = ctx.repo_root.join(&tsconfig_rel);
        if tsconfig_abs.is_file()
            && let Ok(raw) = fs::read_to_string(&tsconfig_abs)
            && let Some(parsed) = parse_tsconfig_jsonc(&raw, &dir)
        {
            return Some(parsed);
        }
        if dir.is_empty() {
            break;
        }
        dir = parent_rel_dir(&dir);
    }
    None
}

fn parse_tsconfig_jsonc(raw: &str, tsconfig_dir: &str) -> Option<TsConfigPaths> {
    let stripped = strip_jsonc_comments_and_trailing_commas(raw);
    let val: Value = serde_json::from_str(&stripped).ok()?;
    let compiler_opts = val.get("compilerOptions")?;

    let base_url_str = compiler_opts
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let has_base_url = base_url_str.is_some();
    let base_dir = match base_url_str {
        Some(bu) => normalize_join(tsconfig_dir, bu).unwrap_or_else(|| tsconfig_dir.to_string()),
        None => tsconfig_dir.to_string(),
    };

    let mut paths = Vec::new();
    if let Some(paths_obj) = compiler_opts.get("paths").and_then(Value::as_object) {
        for (pattern, targets_val) in paths_obj {
            if let Some(arr) = targets_val.as_array() {
                let targets: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect();
                if !targets.is_empty() {
                    paths.push((pattern.clone(), targets));
                }
            }
        }
    }

    if !has_base_url && paths.is_empty() {
        return None;
    }

    Some(TsConfigPaths {
        base_dir,
        has_base_url,
        paths,
    })
}

fn match_tsconfig_pattern<'a>(pattern: &str, spec: &'a str) -> Option<Option<&'a str>> {
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        if spec.starts_with(prefix)
            && spec.ends_with(suffix)
            && spec.len() >= prefix.len() + suffix.len()
        {
            let matched = &spec[prefix.len()..spec.len() - suffix.len()];
            return Some(Some(matched));
        }
        None
    } else if pattern == spec {
        Some(None)
    } else {
        None
    }
}

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    // Pass 1: strip // and /* */ comments while preserving string literals
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        if in_string {
            let b = bytes[i];
            no_comments.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                no_comments.push(bytes[i + 1]);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
        } else if bytes[i] == b'"' {
            in_string = true;
            no_comments.push(b'"');
            i += 1;
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            no_comments.push(bytes[i]);
            i += 1;
        }
    }

    // Pass 2: strip trailing commas before `}` or `]` outside strings
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;

    while j < no_comments.len() {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if b == b'\\' && j + 1 < no_comments.len() {
                out.push(no_comments[j + 1]);
                j += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            j += 1;
        } else if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
        } else if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < no_comments.len() && (no_comments[k] == b'}' || no_comments[k] == b']') {
                j += 1;
            } else {
                out.push(b);
                j += 1;
            }
        } else {
            out.push(b);
            j += 1;
        }
    }

    String::from_utf8(out).unwrap_or_default()
}

fn normalize_join(base: &str, rel: &str) -> Option<String> {
    let mut stack: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    let normalized_rel = rel.replace('\\', "/");
    for seg in normalized_rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => {
                stack.push(other);
            }
        }
    }
    Some(stack.join("/"))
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
    fn test_ts_resolves_relative_barrel_tsconfig_alias_workspace_and_external() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir_all(root.join("apps/web/src/components")).unwrap();
        fs::create_dir_all(root.join("apps/web/src/core")).unwrap();
        fs::create_dir_all(root.join("packages/ui/src")).unwrap();

        fs::write(
            root.join("apps/web/package.json"),
            r#"{"name": "@acme/web", "version": "1.0.0"}"#,
        )
        .unwrap();
        fs::write(
            root.join("apps/web/tsconfig.json"),
            r#"{
  // TypeScript path mapping with comments & trailing commas
  "compilerOptions": {
    "baseUrl": ".",
    /* block comment */
    "paths": {
      "@/*": ["src/*"],
    },
  },
}
"#,
        )
        .unwrap();
        fs::write(
            root.join("packages/ui/package.json"),
            r#"{"name": "@acme/ui", "version": "1.0.0"}"#,
        )
        .unwrap();

        let entry_source = r#"import React from "react";
import { helper } from "./utils";
import { Button } from "./components";
import { verify } from "@/core/auth";
import { Card } from "@acme/ui";
import { Icon } from "@acme/ui/icon";
const legacy = require("./legacy");
export { foo } from "./bar";

export interface AuthState {
  valid: boolean;
}

export type UserId = string;

export class AuthService {
  run() {
    helper();
    verify();
    legacy.init();
    unknownFn();
  }
}

export function bootstrap() {
  return new AuthService();
}
"#;

        let mut known_files = HashSet::new();
        for f in [
            "apps/web/src/app.ts",
            "apps/web/src/utils.ts",
            "apps/web/src/components/index.ts",
            "apps/web/src/core/auth.ts",
            "apps/web/src/legacy.js",
            "apps/web/src/bar.ts",
            "packages/ui/src/index.ts",
            "packages/ui/src/icon.ts",
        ] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let extracted = TypeScriptAdapter
            .extract("apps/web/src/app.ts", entry_source, &ctx)
            .expect("extract app.ts");

        assert!(!extracted.is_test_file);

        // Relative file import: ./utils -> apps/web/src/utils.ts
        let utils_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "./utils")
            .expect("expected ./utils import");
        assert_eq!(
            utils_edge.dst_file_path.as_deref(),
            Some("apps/web/src/utils.ts")
        );
        assert!(!utils_edge.external);
        assert_eq!(utils_edge.confidence, EdgeConfidence::Exact);

        // Barrel import: ./components -> apps/web/src/components/index.ts
        let barrel_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "./components")
            .expect("expected ./components import");
        assert_eq!(
            barrel_edge.dst_file_path.as_deref(),
            Some("apps/web/src/components/index.ts")
        );
        assert!(!barrel_edge.external);

        // tsconfig paths alias: @/core/auth -> apps/web/src/core/auth.ts
        let alias_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "@/core/auth")
            .expect("expected @/core/auth import");
        assert_eq!(
            alias_edge.dst_file_path.as_deref(),
            Some("apps/web/src/core/auth.ts")
        );
        assert!(!alias_edge.external);

        // Monorepo workspace package: @acme/ui -> packages/ui/src/index.ts
        let workspace_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "@acme/ui")
            .expect("expected @acme/ui import");
        assert_eq!(
            workspace_edge.dst_file_path.as_deref(),
            Some("packages/ui/src/index.ts")
        );
        assert!(!workspace_edge.external);

        // Monorepo workspace subpath: @acme/ui/icon -> packages/ui/src/icon.ts
        let workspace_sub_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "@acme/ui/icon")
            .expect("expected @acme/ui/icon import");
        assert_eq!(
            workspace_sub_edge.dst_file_path.as_deref(),
            Some("packages/ui/src/icon.ts")
        );
        assert!(!workspace_sub_edge.external);

        // CommonJS require("./legacy") -> apps/web/src/legacy.js
        let require_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "./legacy")
            .expect("expected require('./legacy') import");
        assert_eq!(
            require_edge.dst_file_path.as_deref(),
            Some("apps/web/src/legacy.js")
        );
        assert!(!require_edge.external);

        // Re-export: export { foo } from "./bar" -> EdgeKind::Export
        let export_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Export && e.dst_raw == "./bar")
            .expect("expected export from ./bar");
        assert_eq!(
            export_edge.dst_file_path.as_deref(),
            Some("apps/web/src/bar.ts")
        );
        assert!(!export_edge.external);

        // External package: "react" -> external == true
        let react_edge = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Import && e.dst_raw == "react")
            .expect("expected react import");
        assert!(react_edge.external);
        assert_eq!(react_edge.dst_file_path, None);

        // Symbols extracted
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "AuthState" && s.kind == "interface")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "UserId" && s.kind == "type")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "AuthService" && s.kind == "class")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|s| s.name == "bootstrap" && s.kind == "function")
        );

        // Scoped vs heuristic calls
        let scoped_helper = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw == "helper")
            .expect("expected scoped call helper");
        assert_eq!(scoped_helper.confidence, EdgeConfidence::Scoped);
        assert_eq!(
            scoped_helper.dst_file_path.as_deref(),
            Some("apps/web/src/utils.ts")
        );

        let scoped_legacy = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw == "legacy.init")
            .expect("expected scoped call legacy.init");
        assert_eq!(scoped_legacy.confidence, EdgeConfidence::Scoped);
        assert_eq!(
            scoped_legacy.dst_file_path.as_deref(),
            Some("apps/web/src/legacy.js")
        );

        let heuristic_unknown = extracted
            .edges
            .iter()
            .find(|e| e.kind == EdgeKind::Call && e.dst_raw == "unknownFn")
            .expect("expected heuristic call unknownFn");
        assert_eq!(heuristic_unknown.confidence, EdgeConfidence::Heuristic);
        assert_eq!(heuristic_unknown.dst_file_path, None);
    }

    #[test]
    fn test_tsx_and_test_file_tagging() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let mut known_files = HashSet::new();
        for f in [
            "src/Button.tsx",
            "src/auth.test.ts",
            "src/auth.spec.tsx",
            "src/__tests__/login.ts",
            "tests/e2e.js",
        ] {
            known_files.insert(f.to_string());
        }

        let packages = PackageRegistry::discover(root, &[]).expect("discover packages");
        let ctx = ResolveContext {
            repo_root: root,
            known_files: &known_files,
            packages: &packages,
        };

        let tsx_source = r#"import React from "react";

export function Button({ label }: { label: string }) {
  return <button type="button">{label}</button>;
}
"#;
        let button_extracted = TypeScriptAdapter
            .extract("src/Button.tsx", tsx_source, &ctx)
            .expect("extract tsx");
        assert!(!button_extracted.is_test_file);
        assert!(
            button_extracted
                .symbols
                .iter()
                .any(|s| s.name == "Button" && s.kind == "function")
        );

        let test_ts = TypeScriptAdapter
            .extract("src/auth.test.ts", "export function testAuth() {}\n", &ctx)
            .expect("extract auth.test.ts");
        assert!(test_ts.is_test_file);
        assert!(test_ts.symbols.iter().all(|s| s.is_test));

        let spec_tsx = TypeScriptAdapter
            .extract("src/auth.spec.tsx", tsx_source, &ctx)
            .expect("extract auth.spec.tsx");
        assert!(spec_tsx.is_test_file);
        assert!(spec_tsx.edges.iter().all(|e| e.is_test));
        assert!(spec_tsx.symbols.iter().all(|s| s.is_test));

        let dunder_test = TypeScriptAdapter
            .extract("src/__tests__/login.ts", "export function check() {}\n", &ctx)
            .expect("extract __tests__/login.ts");
        assert!(dunder_test.is_test_file);

        let tests_dir = TypeScriptAdapter
            .extract("tests/e2e.js", "function runE2e() {}\n", &ctx)
            .expect("extract tests/e2e.js");
        assert!(tests_dir.is_test_file);
    }
}
