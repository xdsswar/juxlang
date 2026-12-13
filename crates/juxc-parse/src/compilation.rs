//! Top-level entry walk — compilation-unit, package, imports, top-level
//! declaration dispatch, visibility, and top-level error recovery.
//!
//! Split out from `lib.rs` during the action-focused module
//! reorganization. Behavior is identical to the original methods.

use juxc_ast::{
    CompilationUnit, ImportDecl, ImportItem, ImportSpec, PackageDecl, QualifiedName, TopLevelDecl,
    Visibility,
};
use juxc_diagnostics::{code, Diagnostic};
use juxc_lex::{Keyword, TokenKind};
use juxc_source::Span;

use crate::Parser;

impl<'a> Parser<'a> {
    // ------------------------------------------------------------------
    // Compilation unit (§A.2.1)
    //
    //   compilation-unit = package-decl? import-decl* top-level-decl*
    // ------------------------------------------------------------------

    /// Top-level entry point. Always returns a `CompilationUnit`, even if
    /// fatally malformed (with diagnostics explaining the damage).
    pub(crate) fn parse_compilation_unit(&mut self) -> CompilationUnit {
        let start = self.peek_span();

        let package = self.try_parse_package_decl();
        let imports = self.parse_imports();

        let mut items = Vec::new();
        // Script mode (§E.1.1): bare statements at the top level are
        // collected here and wrapped in a synthetic `void main()` at
        // the end of the unit. Declarations and statements may mix
        // freely; the statements run in source order.
        let mut script_stmts: Vec<juxc_ast::Stmt> = Vec::new();
        let mut script_start: Option<Span> = None;
        while !self.at_eof() {
            // Remember the cursor so we can guarantee forward progress: a
            // `parse_top_level_decl` / `recover_to_top_level` pair that
            // consumes *nothing* (e.g. recovery anchored on a keyword the
            // dispatch doesn't actually handle) would otherwise spin forever
            // and blow the heap. The guard below force-advances in that case.
            let before = self.pos;
            // Unambiguous statement-leading keywords never start a
            // declaration — route them straight to the statement
            // parser. Everything else tries the declaration grammar
            // first, and on failure REWINDS and retries as a
            // statement (covers `print("hi");`, `x = 1;`, etc.).
            if self.at_script_stmt_keyword() {
                if script_start.is_none() {
                    script_start = Some(self.peek_span());
                }
                if let Some(stmt) = self.parse_stmt() {
                    script_stmts.push(stmt);
                    script_stmts.append(&mut self.pending_stmts);
                } else {
                    self.recover_to_stmt_boundary();
                }
            } else if self.at_annotation_block() {
                items.extend(self.parse_annotation_block());
            } else {
                let diags_before = self.diagnostics.len();
                if let Some(item) = self.parse_top_level_decl() {
                    items.push(item);
                } else {
                    // Speculative-rewind: stash the decl-attempt
                    // diagnostics, retry from the same spot as a
                    // statement. If the statement parse succeeds the
                    // decl errors were misfires and stay dropped; if
                    // it fails too, the decl diagnostics were the
                    // better story — restore them and recover.
                    let stashed: Vec<_> = self.diagnostics.drain(diags_before..).collect();
                    self.pos = before;
                    // A type declaration that failed is never a statement:
                    // retried as one it became E0993 "a class cannot be
                    // declared inside a function body" plus a synthetic
                    // `main` that collided with the real one (LEAKS L22).
                    // Its own diagnostics are the story; skip it whole.
                    if self.local_type_declaration_ahead().is_some() {
                        self.diagnostics.extend(stashed);
                        while !self.at(&TokenKind::LBrace)
                            && !self.at(&TokenKind::Semicolon)
                            && !self.at_eof()
                        {
                            self.advance();
                        }
                        self.skip_balanced_braces();
                        self.eat(&TokenKind::Semicolon);
                        if self.pos == before {
                            self.advance();
                        }
                        continue;
                    }
                    let stmt_diags_before = self.diagnostics.len();
                    // Where the statement STARTS: read before parsing it, not
                    // after, or the synthetic entry's span begins one statement
                    // late.
                    let stmt_start = self.peek_span();
                    match self.parse_stmt() {
                        Some(stmt) => {
                            if script_start.is_none() {
                                script_start = Some(stmt_start);
                            }
                            script_stmts.push(stmt);
                            script_stmts.append(&mut self.pending_stmts);
                        }
                        None => {
                            self.diagnostics.truncate(stmt_diags_before);
                            self.diagnostics.extend(stashed);
                            self.pos = before;
                            self.advance_past_decl_failure();
                            // Recovery: jump to the next plausible top-level keyword.
                            self.recover_to_top_level();
                        }
                    }
                }
            }
            if self.pos == before {
                // No token was consumed this iteration — the current token is
                // a recovery anchor with no matching production. Step over it
                // so the loop always terminates; the failed parse attempts
                // already emitted a diagnostic.
                self.advance();
            }
        }
        // Wrap collected script statements in the synthetic entry
        // (§E.1.1). Span: first statement through last. An explicit
        // `main` in the same file collides in the symbol table and
        // surfaces as the usual duplicate-declaration diagnostic.
        // §E.1.1 / §E.1.2: top-level statements BECOME `main`, so a file that
        // also declares `main` has statements with nowhere to run. The usual
        // symptom is a top-level variable (`int? count = 0;`), which the
        // grammar allows only as a `const` (§A.2.2). One diagnostic at the
        // first statement replaces the duplicate-entry pair.
        let declares_main = items
            .iter()
            .any(|item| matches!(item, TopLevelDecl::Function(f) if f.name.text == "main"));
        if !script_stmts.is_empty() && declares_main {
            let span = script_start.unwrap_or(start);
            let message = if matches!(script_stmts.first(), Some(juxc_ast::Stmt::VarDecl(_))) {
                "a top-level variable must be a constant: write `const` (or `final`) before its type, or make it a `static` field of a class"
            } else {
                "this file declares `main`, so top-level statements have nowhere to run: move them into `main`"
            };
            self.diagnostics.push(
                Diagnostic::error(code::Code::E0200_UnexpectedToken, message).with_span(span),
            );
            script_stmts.clear();
        }
        if !script_stmts.is_empty() {
            let start_span = script_start.unwrap_or(start);
            let end_span = self.last_consumed_span();
            let body_span = start_span.join(end_span);
            items.push(TopLevelDecl::Function(juxc_ast::FnDecl {
                annotations: Vec::new(),
                visibility: Visibility::Public,
                modifiers: Vec::new(),
                return_type: juxc_ast::ReturnType::Void,
                name: juxc_ast::Ident { text: "main".to_string(), span: start_span },
                generic_params: Vec::new(),
                params: Vec::new(),
                throws: Vec::new(),
                wheres: Vec::new(),
                body: Some(juxc_ast::Block { statements: script_stmts, span: body_span }),
                is_property: false,
                is_c_variadic: false,
                span: body_span,
            }));
        }
        // Flatten nested-type declarations out to the top level so
        // the symbol table, resolver, and backend treat them like
        // any other top-level type. The lift RENAMES each nested
        // type to its owner-qualified form (`Config` inside
        // `HttpServer` becomes `HttpServer.Config`, recursively for
        // deeper nesting) — that is the §M.9 namespacing: two
        // classes can both nest a `Config`, qualified access
        // `new HttpServer.Config()` resolves naturally through the
        // FQN machinery, and unqualified references from inside the
        // owner resolve via the enclosing-class fallback in tycheck.
        // Per spec §M.9.1 nested types are *all* implicitly
        // `static`, so the lift doesn't lose semantics.
        let mut flattened: Vec<TopLevelDecl> = Vec::new();
        for item in items.drain(..) {
            collect_nested_flat(item, &mut flattened);
        }
        let mut items = flattened;
        items.extend(self.anon_decls.drain(..).map(TopLevelDecl::Class));

        // Span the whole file from the first token to the EOF marker.
        let end = self.peek_span();
        // The parser is source-origin-agnostic: every freshly-parsed unit
        // starts non-external. The driver flips `is_external` on after the
        // fact for `.jux.d` declaration stubs (§G.9.1).
        CompilationUnit { package, imports, items, is_external: false, span: start.join(end) }
    }

    /// `package qualified-name ';'` — optional, only valid at the very
    /// top of the file. Per §A.2.1.
    fn try_parse_package_decl(&mut self) -> Option<PackageDecl> {
        if !self.at_kw(Keyword::Package) {
            return None;
        }
        let start = self.peek_span();
        self.advance(); // 'package'
        let name = self.parse_qualified_name();
        self.expect(&TokenKind::Semicolon, "';' after package declaration");
        let end = self.last_consumed_span();
        Some(PackageDecl { name, span: start.join(end) })
    }

    /// Zero or more `import-decl`s per §A.2.1:
    /// ```text
    /// import-decl  = 'import' import-spec ';'
    /// ```
    ///
    /// A `@cfg(...)` directly before an `import` belongs to that import
    /// (grammar A.2.1), and is kept on it for the driver's cfg pass.
    fn parse_imports(&mut self) -> Vec<ImportDecl> {
        let mut imports = Vec::new();
        loop {
            if self.at_kw(Keyword::Import) {
                imports.push(self.parse_import_decl());
            } else if self.at_cfg_import() {
                let cfg = self.parse_annotations().into_iter().next();
                let mut import = self.parse_import_decl();
                import.cfg = cfg;
                imports.push(import);
            } else {
                break;
            }
        }
        imports
    }

    /// `@cfg ( … ) import` at the cursor.
    fn at_cfg_import(&self) -> bool {
        let kind = |i: usize| self.tokens.get(i).map(|t| &t.kind);
        if !matches!(kind(self.pos), Some(TokenKind::At)) {
            return false;
        }
        if !matches!(kind(self.pos + 1), Some(TokenKind::Ident(n)) if n.eq_ignore_ascii_case("cfg")) {
            return false;
        }
        if !matches!(kind(self.pos + 2), Some(TokenKind::LParen)) {
            return false;
        }
        let mut depth = 0usize;
        let mut i = self.pos + 2;
        while let Some(k) = kind(i) {
            match k {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(kind(i + 1), Some(TokenKind::Kw(Keyword::Import)));
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Parse one `import …;` declaration. Always advances past the `;`
    /// (or to EOF) so the caller can keep going regardless of shape
    /// errors inside the spec.
    ///
    /// Grammar (§A.2.1):
    /// ```text
    /// import-spec  = qualified-name ( '.' '*' )? ( 'as' identifier )?
    ///              | qualified-name '.' '{' import-item ( ',' import-item )* '}'
    /// import-item  = identifier ( 'as' identifier )?
    /// ```
    fn parse_import_decl(&mut self) -> ImportDecl {
        let start = self.peek_span();
        self.advance(); // 'import'
        let spec = self.parse_import_spec();
        self.expect(&TokenKind::Semicolon, "';' after import declaration");
        let end = self.last_consumed_span();
        ImportDecl { cfg: None, spec, span: start.join(end) }
    }

    /// Parse one `import-spec`. Returns an [`ImportSpec`] either way —
    /// on shape errors we synthesize an empty path so the caller can
    /// keep walking and the diagnostics already explain the problem.
    ///
    /// Walks the dotted path one segment at a time so we can branch on
    /// `.*` (wildcard), `.{...}` (grouped), or `.ident` (continue) at
    /// each step without needing arbitrary lookahead.
    fn parse_import_spec(&mut self) -> ImportSpec {
        let start = self.peek_span();
        let Some(first) = self.parse_ident() else {
            // No first identifier — recover by skipping to `;`. The
            // parse_ident call already emitted E0200.
            self.recover_to_import_terminator();
            return ImportSpec::Path {
                name: QualifiedName { segments: Vec::new(), span: Span::DUMMY },
                wildcard: false,
                alias: None,
            };
        };
        let mut segments = vec![first];

        // Walk dotted continuations. At each `.` decide whether we hit
        // `*` (wildcard, end of path), `{` (group, switch to Items
        // mode), or another identifier (extend the path).
        let mut wildcard = false;
        loop {
            if !self.at(&TokenKind::Dot) {
                break;
            }
            self.advance(); // '.'
            if self.at(&TokenKind::Star) {
                self.advance();
                wildcard = true;
                break;
            }
            if self.at(&TokenKind::LBrace) {
                // Grouped form. The prefix is everything we've gathered
                // so far; hand off to the items parser.
                let prefix = QualifiedName {
                    segments,
                    span: start.join(self.last_consumed_span()),
                };
                return self.parse_import_items(prefix);
            }
            // A segment after the first is a member-name position (§A.2.1,
            // ERRATA E78), so a keyword there is a module name, not a
            // statement: `import rust.x.record;` parses.
            match self.parse_member_name() {
                Some(ident) => segments.push(ident),
                None => {
                    // `import foo.;` or `import foo.123;`: parse_member_name
                    // fell through to parse_ident, which emitted E0200.
                    // Recover and return what we have.
                    self.recover_to_import_terminator();
                    let path = QualifiedName {
                        segments,
                        span: start.join(self.last_consumed_span()),
                    };
                    return ImportSpec::Path { name: path, wildcard: false, alias: None };
                }
            }
        }

        // Path complete. Optional `as Alias`. Per the AST contract, an
        // `as` clause on a wildcard import is a shape error — the
        // wildcard imports many names, no single name to rename.
        let alias = if self.eat_kw(Keyword::As) {
            let parsed = self.parse_ident();
            if wildcard {
                self.diagnostics.push(
                    Diagnostic::error(
                        code::Code::E0200_UnexpectedToken,
                        "`as` rename is not allowed on a wildcard import",
                    )
                    .with_span(self.last_consumed_span()),
                );
            }
            parsed
        } else {
            None
        };

        let path = QualifiedName {
            segments,
            span: start.join(self.last_consumed_span()),
        };
        ImportSpec::Path { name: path, wildcard, alias }
    }

    /// Parse a `{ item ( ',' item )* }` group. We're positioned on the
    /// `{`. Empty groups (`{}`) and trailing commas (`{Foo,}`) are
    /// rejected — both diverge from §A.2.1's `item ( ',' item )*` form.
    fn parse_import_items(&mut self, prefix: QualifiedName) -> ImportSpec {
        self.advance(); // '{'
        let mut items: Vec<ImportItem> = Vec::new();

        // Empty group is a shape error.
        if self.at(&TokenKind::RBrace) {
            self.advance();
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0200_UnexpectedToken,
                    "grouped import must list at least one item",
                )
                .with_span(self.last_consumed_span()),
            );
            return ImportSpec::Items { prefix, items };
        }

        loop {
            // Each item is `member-name ( 'as' ident )?`. The name is what the
            // prefix package declares, so a keyword spelling is a name here
            // for the same reason it is in a dotted path (§A.2.1). The ALIAS
            // is an ordinary identifier: it becomes a Jux binding, and a
            // binding named after a keyword could not be referred to.
            let Some(name) = self.parse_member_name() else {
                // Recovery: consume up to `}` or `;`.
                self.recover_to_group_terminator();
                break;
            };
            let alias = if self.eat_kw(Keyword::As) {
                self.parse_ident()
            } else {
                None
            };
            items.push(ImportItem { name, alias });

            // Comma → expect another item. Closing brace → done.
            if self.eat(&TokenKind::Comma) {
                if self.at(&TokenKind::RBrace) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            code::Code::E0200_UnexpectedToken,
                            "trailing comma in grouped import",
                        )
                        .with_span(self.last_consumed_span()),
                    );
                    self.advance(); // consume '}'
                    break;
                }
                continue;
            }
            self.expect(&TokenKind::RBrace, "',' or '}' in grouped import");
            break;
        }

        ImportSpec::Items { prefix, items }
    }

    /// Skip ahead until we find `;` or EOF. Used when an import's spec
    /// blew up before we could parse the trailing `;`. Stops *before*
    /// the `;` so the caller's `expect(Semicolon, ...)` finishes the
    /// recovery.
    fn recover_to_import_terminator(&mut self) {
        while !matches!(self.peek(), TokenKind::Semicolon | TokenKind::Eof) {
            self.advance();
        }
    }

    /// Skip ahead until we find `}`, `;`, or EOF. Used when an item
    /// inside a grouped import is malformed.
    fn recover_to_group_terminator(&mut self) {
        loop {
            match self.peek() {
                TokenKind::RBrace => {
                    self.advance();
                    return;
                }
                TokenKind::Semicolon | TokenKind::Eof => return,
                _ => self.advance(),
            }
        }
    }

    // ------------------------------------------------------------------
    // Top-level declarations (§A.2.2)
    //
    //   top-level-decl       = annotation* visibility? top-level-decl-body
    //   top-level-decl-body  = type-decl | function-decl | const-decl | type-alias
    //
    // Milestone 1 supports only function-decl. Other body kinds emit a
    // diagnostic and let recovery skip them.
    // ------------------------------------------------------------------

    /// Parse one top-level declaration, returning `None` on unrecoverable
    /// parse failure (caller does the recovery).
    pub(crate) fn parse_top_level_decl(&mut self) -> Option<TopLevelDecl> {
        // Per grammar §A.2.2 every top-level decl is prefixed by an
        // (optional) annotation list, then a visibility modifier,
        // then the decl body. We consume both prefixes here and
        // thread the captured annotations into whichever decl
        // dispatch arm fires.
        let mut annotations = self.block_annotations.clone();
        annotations.extend(self.parse_annotations());
        let visibility = self.parse_visibility();

        // `@extern(lib = "…") unsafe native { … }` — a foreign-function block
        // (Layout-ABI §L.7). Recognized by the `@extern` annotation followed by
        // the block keywords `unsafe native` (or a bare `native`); the latter is
        // tolerated and diagnosed (the spec requires `unsafe`). This must be
        // checked before the class/fn dispatch since `unsafe`/`native` are also
        // ordinary function modifiers.
        let has_extern_anno = annotations
            .iter()
            .any(|a| a.name.segments.last().is_some_and(|s| s.text.eq_ignore_ascii_case("extern")));
        let at_native_block = self.at_kw(Keyword::Native)
            || (self.at_kw(Keyword::Unsafe)
                && matches!(
                    self.tokens.get(self.pos + 1).map(|t| &t.kind),
                    Some(TokenKind::Kw(Keyword::Native)),
                ));
        if has_extern_anno && at_native_block {
            return self
                .parse_extern_native_block(annotations)
                .map(TopLevelDecl::ExternBlock);
        }

        // `ref int f() { … }` -- a `ref` RETURN type. §M.13.2 defers returns
        // to a later phase, so say that once and read the declaration as if
        // the `ref` were not there: everything after it is ordinary, and one
        // clear line beats the cascade the `ref` token caused on its own.
        if self.at_kw(Keyword::Ref) {
            let span = self.peek_span();
            self.advance();
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0523_RefReturnType,
                    "a `ref` return type is not supported yet (§M.13.2) -- return the value, or \
                     take a `ref` parameter and write through it",
                )
                .with_span(span),
            );
        }
        // `annotation Name { … }` -- a user-defined annotation type (§A.2).
        if self.at_kw(Keyword::Annotation) {
            return self
                .parse_annotation_decl(annotations, visibility)
                .map(TopLevelDecl::Annotation);
        }
        // `const NAME …;` is a top-level constant. `const class X` is the
        // one exception: `const` on a type declaration means `final`
        // (JUX-LANG-V1 §7.3.1), so a `const` that a type keyword follows is
        // left for the modifier loop below.
        if self.at_kw(Keyword::Const) && !looks_like_class_modifier_chain(self) && self.eat_kw(Keyword::Const) {
            let decl =
                self.parse_const_decl(annotations, visibility, /*used_final=*/ false)?;
            return Some(TopLevelDecl::Const(decl));
        }
        // `final` is overloaded — it modifies a class (`final class
        // X`) AND introduces a top-level constant (`final int X =
        // 5;`). Disambiguate by peeking past `final`: if `class`
        // appears (possibly after `abstract`/`sealed`) it's the
        // class modifier path; otherwise it's a const decl.
        if self.at_kw(Keyword::Final) && !looks_like_class_modifier_chain(self) {
            self.advance(); // eat `final`
            let decl =
                self.parse_const_decl(annotations, visibility, /*used_final=*/ true)?;
            return Some(TopLevelDecl::Const(decl));
        }
        // Top-level dispatch: `class` → class decl, `enum` → enum decl,
        // anything else routes to `parse_fn_decl`. Use `at_kw` (not
        // `at(&TokenKind::Kw(...))`) — the latter relies on
        // `mem::discriminant`, which doesn't distinguish keywords inside
        // the `Kw(_)` variant.
        //
        // `abstract` / `final` / `sealed` and `class` can appear in
        // any order at top-level. We eat any prefix combination and
        // propagate to `parse_class_decl`. `final` and `sealed` are
        // mutually exclusive (a class can't be both — final means
        // no subclasses, sealed means a restricted set); we report
        // that as E0200 below.
        let mut is_abstract_top = false;
        let mut is_final_top = false;
        let mut is_sealed_top = false;
        loop {
            if self.eat_kw(Keyword::Abstract) {
                is_abstract_top = true;
            } else if self.eat_kw(Keyword::Final) || self.eat_kw(Keyword::Const) {
                // `const class` is `final class` spelled another way (§7.3.1).
                is_final_top = true;
            } else if self.eat_kw(Keyword::Sealed) {
                is_sealed_top = true;
            } else {
                break;
            }
        }
        if is_final_top && is_sealed_top {
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0200_UnexpectedToken,
                    "`final` and `sealed` are mutually exclusive on the same class",
                )
                .with_span(self.peek_span()),
            );
        }
        if is_abstract_top && is_final_top {
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0200_UnexpectedToken,
                    "`abstract` and `final` cannot be combined -- abstract classes need subclasses",
                )
                .with_span(self.peek_span()),
            );
        }
        if self.at_kw(Keyword::Class) {
            let class_decl = self.parse_class_decl(
                annotations,
                visibility,
                is_abstract_top,
                is_final_top,
                is_sealed_top,
            )?;
            return Some(TopLevelDecl::Class(class_decl));
        }
        if is_sealed_top && !is_abstract_top && !is_final_top && self.at_kw(Keyword::Interface) {
            let interface_decl = self.parse_interface_decl(annotations, visibility, true)?;
            return Some(TopLevelDecl::Interface(interface_decl));
        }
        // A record is implicitly final and an enum implicitly sealed (§7.6,
        // §7.7.6), so the modifier that says so again is accepted as written:
        // `final record` (and `const record`), `sealed enum` (and `final
        // enum`). The one that contradicts it is an error.
        if (is_abstract_top || is_final_top || is_sealed_top)
            && (self.at_kw(Keyword::Record) || self.at_kw(Keyword::Enum))
        {
            let is_record = self.at_kw(Keyword::Record);
            let contradiction = if is_abstract_top {
                Some(format!("{} cannot be `abstract`: it is a complete type with a fixed shape", if is_record { "a record" } else { "an enum" }))
            } else if is_record && is_sealed_top {
                Some("a record cannot be `sealed`: it is already final, so nothing extends it; use a `sealed interface` that records implement".to_string())
            } else {
                None
            };
            if let Some(message) = contradiction {
                self.diagnostics.push(
                    Diagnostic::error(code::Code::E0200_UnexpectedToken, message).with_span(self.peek_span()),
                );
            }
            if is_record {
                let record_decl = self.parse_record_decl(annotations, visibility)?;
                return Some(TopLevelDecl::Record(record_decl));
            }
            let enum_decl = self.parse_enum_decl(annotations, visibility)?;
            return Some(TopLevelDecl::Enum(enum_decl));
        }
        if is_abstract_top || is_final_top || is_sealed_top {
            // A class modifier was consumed but no `class` followed —
            // surface the diagnostic now so the user gets a clear
            // error rather than a downstream "expected return type"
            // shape.
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0200_UnexpectedToken,
                    "`abstract` / `final` / `sealed` modifiers are only valid on `class` declarations",
                )
                .with_span(self.peek_span()),
            );
            return None;
        }
        if self.at_kw(Keyword::Struct) {
            // Grammar §A.2.5 `struct-decl`. Phase 1 represents a struct as an
            // implicitly-`final` `ClassDecl` flagged `is_struct` (see
            // `parse_struct_decl`), so it shares the class machinery through
            // resolve / tycheck / the symbol table while keeping its origin.
            let struct_decl = self.parse_struct_decl(annotations, visibility)?;
            return Some(TopLevelDecl::Class(struct_decl));
        }
        if self.at_kw(Keyword::Enum) {
            let enum_decl = self.parse_enum_decl(annotations, visibility)?;
            return Some(TopLevelDecl::Enum(enum_decl));
        }
        if self.at_kw(Keyword::Record) {
            let record_decl = self.parse_record_decl(annotations, visibility)?;
            return Some(TopLevelDecl::Record(record_decl));
        }
        if self.at_kw(Keyword::Interface) {
            let interface_decl = self.parse_interface_decl(annotations, visibility, false)?;
            return Some(TopLevelDecl::Interface(interface_decl));
        }
        if self.at_kw(Keyword::Type) {
            let alias = self.parse_type_alias_decl(annotations, visibility)?;
            return Some(TopLevelDecl::TypeAlias(alias));
        }
        // `int n = 3;` / `String name;` is a variable, not a function: decline,
        // so the unit loop retries it as a top-level statement (§E.1.1 script
        // mode, where it is a local of the synthetic `main`). Read as a
        // function it produced a cascade about a missing `(`. The diagnostic
        // below only survives if the statement parse fails too, as it does for
        // `public int n = 3;`.
        if self.top_level_looks_like_variable() {
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0200_UnexpectedToken,
                    "a top-level variable must be a constant: write `const` (or `final`) before its type, \
                     or make it a `static` field of a class",
                )
                .with_span(self.peek_span()),
            );
            return None;
        }
        // `Vec3 operator*(double k, Vec3 v) { ... }`: a free-function
        // operator (LANG-V1 §7.14). It is an ordinary function under the
        // operator's function name, so overloading, calls and emission need
        // nothing new; the checker resolves `k * v` to it.
        if self.top_level_is_free_operator() {
            let op = self.parse_operator_decl(visibility)?;
            let Some(name) = op.kind.free_function_name() else {
                self.diagnostics.push(
                    Diagnostic::error(
                        code::Code::E0200_UnexpectedToken,
                        "only an arithmetic or bitwise operator (`+ - * / % & | ^ << >>`) can be declared as a free function; declare this one on its type (§7.14)",
                    )
                    .with_span(op.span),
                );
                return None;
            };
            if op.params.len() != 2 || op.is_deleted || op.body.is_none() {
                self.diagnostics.push(
                    Diagnostic::error(
                        code::Code::E0200_UnexpectedToken,
                        "a free-function operator takes its two operands as parameters, left then right, and has a body: `R operator*(A left, B right) { ... }` (§7.14)",
                    )
                    .with_span(op.span),
                );
                return None;
            }
            return Some(TopLevelDecl::Function(juxc_ast::FnDecl {
                annotations,
                visibility: op.visibility,
                modifiers: Vec::new(),
                return_type: op.return_type,
                name: juxc_ast::Ident { text: name.to_string(), span: op.span },
                generic_params: Vec::new(),
                params: op.params,
                throws: Vec::new(),
                wheres: Vec::new(),
                body: op.body,
                is_property: false,
                is_c_variadic: false,
                span: op.span,
            }));
        }
        let fn_decl = self.parse_fn_decl(annotations, visibility)?;
        Some(TopLevelDecl::Function(fn_decl))
    }

    /// Whether the declaration at the cursor is `Type name = ...;` or
    /// `Type name;` rather than a function: an `=` or `;` comes before any `(`
    /// or `{`, outside generic brackets.
    /// True when the declaration ahead is a free-function operator: the
    /// `operator` keyword comes before the first `(`, `{` or `;`
    /// (`Vec3 operator*(...)`). Non-consuming.
    fn top_level_is_free_operator(&self) -> bool {
        let mut i = self.pos;
        while let Some(t) = self.tokens.get(i) {
            match &t.kind {
                TokenKind::Kw(Keyword::Operator) => return true,
                TokenKind::LParen | TokenKind::LBrace | TokenKind::Semicolon | TokenKind::Eof => return false,
                _ => i += 1,
            }
        }
        false
    }

    fn top_level_looks_like_variable(&self) -> bool {
        let mut depth = 0usize;
        for tok in &self.tokens[self.pos..] {
            match &tok.kind {
                TokenKind::Lt | TokenKind::LBracket => depth += 1,
                TokenKind::Gt | TokenKind::RBracket => depth = depth.saturating_sub(1),
                TokenKind::LParen | TokenKind::LBrace => return false,
                TokenKind::Eq | TokenKind::Semicolon if depth == 0 => return true,
                TokenKind::Eof => return false,
                _ => {}
            }
        }
        false
    }

    /// True when the cursor sits on a keyword that can ONLY start a
    /// statement (never a declaration) — the cheap script-mode
    /// dispatch (§E.1.1). `if`/`for`/`while`/… have no top-level-decl
    /// reading, so no speculation is needed for them.
    fn at_script_stmt_keyword(&self) -> bool {
        self.at_kw(Keyword::Var)
            || self.at_kw(Keyword::If)
            || self.at_kw(Keyword::While)
            || self.at_kw(Keyword::Do)
            || self.at_kw(Keyword::For)
            || self.at_kw(Keyword::Switch)
            || self.at_kw(Keyword::Try)
            || self.at_kw(Keyword::Throw)
            || self.at_kw(Keyword::Return)
            || self.at_kw(Keyword::Break)
            || self.at_kw(Keyword::Continue)
            // `unsafe { ... }` is a statement, but `unsafe void f()` and
            // `unsafe public void f()` declare an unsafe function
            // (Layout-ABI L.5, `unsafe-fn = 'unsafe' function-decl`).
            || (self.at_kw(Keyword::Unsafe)
                && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::LBrace)))
    }

    /// After both the declaration AND statement parses failed at the
    /// same position, step past the offending token so the outer
    /// loop's forward-progress guard doesn't have to.
    fn advance_past_decl_failure(&mut self) {
        self.advance();
    }

    /// Per §A.2.2 `visibility = 'public' | 'internal' | 'protected' | 'private'`.
    /// Absence means package-private.
    pub(crate) fn parse_visibility(&mut self) -> Visibility {
        // `unsafe public void f()`: Layout-ABI L.5 writes `unsafe` in front of
        // the whole function declaration, visibility included, while every
        // other modifier follows the visibility. The `unsafe` is taken here and
        // handed to the modifier loop that comes next
        // ([`Self::parse_fn_modifiers`]), which reads the rest in the usual
        // order.
        self.leading_unsafe = false;
        let visibility_follows_unsafe = self.at_kw(Keyword::Unsafe)
            && matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Kw(
                    Keyword::Public | Keyword::Internal | Keyword::Protected | Keyword::Private
                ))
            );
        if visibility_follows_unsafe {
            self.advance();
            self.leading_unsafe = true;
        }
        if self.eat_kw(Keyword::Public) {
            Visibility::Public
        } else if self.eat_kw(Keyword::Internal) {
            Visibility::Internal
        } else if self.eat_kw(Keyword::Protected) {
            Visibility::Protected
        } else if self.eat_kw(Keyword::Private) {
            Visibility::Private
        } else {
            Visibility::Package
        }
    }

    // ------------------------------------------------------------------
    // Error recovery
    // ------------------------------------------------------------------

    /// Skip tokens until we hit something that plausibly starts a new
    /// top-level declaration (a visibility modifier, a type-decl keyword,
    /// `import`, `package`, or EOF). This is the recovery anchor for a
    /// failed `parse_top_level_decl`.
    /// True at `@ qualified-name {`: a block-form annotation (grammar
    /// A.2.3). The form takes no arguments, so `@export(name = "f")` never
    /// matches, and neither does an annotation followed by a declaration.
    fn at_annotation_block(&self) -> bool {
        let kind = |k: usize| self.tokens.get(self.pos + k).map(|t| &t.kind);
        if !matches!(kind(0), Some(TokenKind::At)) || !matches!(kind(1), Some(TokenKind::Ident(_))) {
            return false;
        }
        let mut k = 2;
        while matches!(kind(k), Some(TokenKind::Dot)) && matches!(kind(k + 1), Some(TokenKind::Ident(_))) {
            k += 2;
        }
        matches!(kind(k), Some(TokenKind::LBrace))
    }

    /// `'@' qualified-name '{' top-level-decl* '}'` (grammar A.2.3): the
    /// annotation applies to every declaration inside the braces, which do
    /// not open a scope. The declarations come back as ordinary top-level
    /// items, each with the annotation ahead of its own list, so every later
    /// phase sees exactly what the one-at-a-time spelling would give it.
    /// Blocks nest, outermost annotation first.
    fn parse_annotation_block(&mut self) -> Vec<TopLevelDecl> {
        let start = self.peek_span();
        self.advance(); // `@`
        let name = self.parse_qualified_name();
        let annotation = juxc_ast::Annotation { name, args: Vec::new(), span: start.join(self.last_consumed_span()) };
        self.expect(&TokenKind::LBrace, "'{' to open the annotation block");
        self.block_annotations.push(annotation);
        let mut items = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let before = self.pos;
            if self.at_annotation_block() {
                items.extend(self.parse_annotation_block());
                continue;
            }
            match self.parse_top_level_decl() {
                Some(item) => items.push(item),
                None => {
                    // Only declarations belong here. Skip to the next thing
                    // that can start one, or to the closing brace.
                    self.pos = before.max(self.pos);
                    self.advance();
                    while !self.at_eof()
                        && !self.at(&TokenKind::RBrace)
                        && !self.at(&TokenKind::At)
                        && !matches!(
                            self.peek(),
                            TokenKind::Kw(
                                Keyword::Public
                                    | Keyword::Internal
                                    | Keyword::Protected
                                    | Keyword::Private
                                    | Keyword::Class
                                    | Keyword::Interface
                                    | Keyword::Struct
                                    | Keyword::Record
                                    | Keyword::Enum
                            )
                        )
                    {
                        self.advance();
                    }
                }
            }
        }
        self.expect(&TokenKind::RBrace, "'}' to close the annotation block");
        self.block_annotations.pop();
        items
    }

    pub(crate) fn recover_to_top_level(&mut self) {
        while !self.at_eof() {
            match self.peek() {
                TokenKind::Kw(
                    Keyword::Public
                    | Keyword::Internal
                    | Keyword::Protected
                    | Keyword::Private
                    | Keyword::Class
                    | Keyword::Interface
                    | Keyword::Struct
                    | Keyword::Record
                    | Keyword::Enum
                    | Keyword::Annotation
                    | Keyword::Import
                    | Keyword::Package,
                ) => return,
                _ => self.advance(),
            }
        }
    }
}

/// True iff the current token is `final` AND that `final` is acting
/// as a class modifier rather than a constant introducer. We look
/// past any combination of `final`/`abstract`/`sealed` and check
/// whether `class` eventually follows.
///
/// Examples (cursor on the leading `final`):
/// - `final class Foo {}`                  → true
/// - `final abstract class Foo {}` (illegal but lookahead-true) → true
/// - `final int X = 5;`                    → false (const decl)
/// - `final Animal x = new Dog();`         → false (const decl)
/// Recursively flatten nested-type declarations into a top-level
/// list. Used by the compilation-unit post-pass so the resolver,
/// symbol table, and backend treat them like any other top-level
/// type. Nested types DECLARED on the class are also recursively
/// flattened (a nested class can itself contain nested classes).
/// The original `nested_types` list is drained out of the parent
/// ClassDecl so it ends up empty after this pass.
fn collect_nested_flat(item: TopLevelDecl, out: &mut Vec<TopLevelDecl>) {
    match item {
        TopLevelDecl::Class(mut class_decl) => {
            let nested = std::mem::take(&mut class_decl.nested_types);
            let owner = class_decl.name.text.clone();
            out.push(TopLevelDecl::Class(class_decl));
            for mut n in nested {
                // Owner-qualify the lifted name (§M.9.1 namespacing):
                // `Config` inside `HttpServer` lifts as
                // `HttpServer__Config` — a plain identifier, so the
                // whole downstream pipeline (symbol table, backend
                // struct emission) handles it like any other class.
                // Tycheck resolves both access forms onto it: the
                // qualified `HttpServer.Config` (owner-prefix
                // rewrite) and bare `Config` from inside the owner
                // (enclosing-class fallback). Recursion qualifies
                // deeper levels (`A__B__C`).
                match &mut n {
                    TopLevelDecl::Class(c) => {
                        c.name.text = format!("{owner}__{}", c.name.text);
                    }
                    TopLevelDecl::Record(r) => {
                        r.name.text = format!("{owner}__{}", r.name.text);
                    }
                    TopLevelDecl::Enum(e) => {
                        e.name.text = format!("{owner}__{}", e.name.text);
                    }
                    TopLevelDecl::Interface(i) => {
                        i.name.text = format!("{owner}__{}", i.name.text);
                    }
                    _ => {}
                }
                collect_nested_flat(n, out);
            }
        }
        other => out.push(other),
    }
}

fn looks_like_class_modifier_chain<'a>(parser: &crate::Parser<'a>) -> bool {
    let mut i = parser.pos;
    loop {
        match parser.tokens.get(i).map(|t| &t.kind) {
            Some(TokenKind::Kw(Keyword::Final))
            | Some(TokenKind::Kw(Keyword::Abstract))
            | Some(TokenKind::Kw(Keyword::Sealed))
            | Some(TokenKind::Kw(Keyword::Const)) => i += 1,
            // A type keyword after the modifiers: `final class`, `const
            // class`, `final record`, `sealed enum`, and `final interface`
            // (which the modifier check then rejects with a clear message).
            Some(TokenKind::Kw(
                Keyword::Class | Keyword::Record | Keyword::Enum | Keyword::Interface,
            )) => return true,
            _ => return false,
        }
    }
}
