//! Phase 2 — parser.
//!
//! Hand-written recursive-descent parser. Conforms to the syntactic grammar
//! in `JUX-GRAMMAR-ADDENDUM.md` §A.2.
//!
//! ## Approach
//!
//! Per the grammar addendum's *Implementation Notes*: "The grammar is suitable
//! for either a hand-written recursive-descent parser (the recommended Phase 1
//! approach…) or an LALR(1) generator." We pick the hand-written form —
//! easier diagnostics, easier error recovery, no generator dependency.
//!
//! ## Coverage in this revision
//!
//! Milestone-1 subset. Enough to parse `examples/hello.jux` into a real AST:
//!
//! - `compilation-unit` with `top-level-decl*` (skips package/import for now).
//! - `function-decl` with visibility, `void` return, empty parameter list,
//!   block body.
//! - Statements: `expression-stmt`, `return` stmt.
//! - Expressions: literals (string, int, bool, null), identifier paths, and
//!   postfix call (`callee(args…)`).
//!
//! Productions not yet implemented (`class-decl`, `if-stmt`, binary ops, etc.)
//! cause the parser to emit `E0200_UnexpectedToken` and resume at the next
//! statement or top-level boundary. They're added incrementally as the
//! milestones grow.
//!
//! ## Error recovery
//!
//! Per the grammar addendum: on a parse error inside a declaration or
//! statement, recover at the next `;`, `}`, or top-level keyword. This
//! produces a small number of cascading errors per genuine fault instead
//! of fail-fast.
//!
//! ## Module layout
//!
//! The parser is split across action-focused module files. `lib.rs` holds
//! the `Parser` struct definition, its constructor, the cursor/matching
//! primitives that everything else builds on, and the public `parse`
//! entry point. Each sibling module owns an `impl Parser<'a>` block
//! containing the methods for one grammar area.

use juxc_ast::{CompilationUnit, Ident};
use juxc_diagnostics::{code, Diagnostic};
use juxc_lex::{Keyword, Token, TokenKind};
use juxc_source::Span;

mod anon;
mod compilation;
mod decls;
mod exprs;
mod generics;
mod interpolation;
mod literals;
mod patterns;
mod stmts;
mod types;

#[cfg(test)]
mod tests;

/// Output of [`parse`].
///
/// `ast` is always populated — even on errors, the parser returns a
/// possibly-degraded tree so downstream phases can keep running and produce
/// additional diagnostics. `diagnostics` lists everything that went wrong.
pub struct ParseResult {
    /// Parsed compilation unit. Possibly partial if `diagnostics` is non-empty.
    pub ast: CompilationUnit,
    /// Syntax diagnostics emitted during parsing (E0200_… codes).
    pub diagnostics: Vec<Diagnostic>,
}

/// Parse a token stream into an AST. The token slice must end with an
/// [`TokenKind::Eof`] token (the lexer guarantees this).
pub fn parse(tokens: &[Token]) -> ParseResult {
    parse_with_array_aliases(tokens, &std::collections::HashMap::new())
}

/// The array-type aliases a file declares at its top level
/// (`type Bytes = ubyte[];`), by name: the shape a bare `{a, b}` initializer
/// under that name needs. The driver gathers them from every file of a
/// build first, so an alias declared in one file serves a `{...}` written in
/// another (B13).
pub fn array_aliases_in(tokens: &[Token]) -> std::collections::HashMap<String, juxc_ast::TypeRef> {
    let mut p = Parser::new(tokens);
    p.scan_array_aliases()
}

/// [`parse`], with array aliases declared in the build's OTHER files visible
/// to a bare `{...}` initializer. This file's own aliases win on a name both
/// declare.
pub fn parse_with_array_aliases(
    tokens: &[Token],
    workspace_aliases: &std::collections::HashMap<String, juxc_ast::TypeRef>,
) -> ParseResult {
    let mut p = Parser::new(tokens);
    let mut own = p.scan_array_aliases();
    for (name, target) in workspace_aliases {
        own.entry(name.clone()).or_insert_with(|| target.clone());
    }
    p.array_aliases = Some(own);
    let mut ast = p.parse_compilation_unit();
    // Desugar C#-style properties (JUX-MISSING-DEFS §M.7) into backing
    // fields + getter / setter methods so every downstream phase
    // (resolve, tycheck, backend) reuses the existing field / method
    // machinery. The original `PropertyDecl` list stays on each class
    // for tycheck access-control and backend setter routing.
    juxc_ast::desugar_properties(&mut ast);
    // A sealed type with no `permits` clause permits its own file's
    // subtypes (Grammar §A.2.5).
    juxc_ast::infer_sealed_permits(&mut ast);
    ParseResult { ast, diagnostics: one_syntax_error_per_token(p.diagnostics) }
}

/// Parse a **foreign declaration stub** (`.jux.d`) token stream. Identical to
/// [`parse`] except member declaration names may be keyword-spelled (a Rust
/// `default()`/`match()` method is surfaced verbatim — see [`Parser::parse_decl_name`]).
/// The driver routes stub sources here (via `juxc_driver::stubs::is_stub_path`)
/// so user `.jux` files keep rejecting keyword declaration names.
pub fn parse_foreign(tokens: &[Token]) -> ParseResult {
    let mut p = Parser::new(tokens);
    p.foreign_mode = true;
    let mut ast = p.parse_compilation_unit();
    juxc_ast::desugar_properties(&mut ast);
    // A sealed type with no `permits` clause permits its own file's
    // subtypes (Grammar §A.2.5).
    juxc_ast::infer_sealed_permits(&mut ast);
    ParseResult { ast, diagnostics: one_syntax_error_per_token(p.diagnostics) }
}

/// Keep the first syntax error (`E0200`) reported at any one token and drop
/// the rest. A member that fails at one token otherwise says so once per
/// production that gave up there (`expected identifier` then `expected ')'
/// to close parameter list`, both at the same `{`), which reads as two
/// problems where there is one (LEAKS L22).
fn one_syntax_error_per_token(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = std::collections::HashSet::new();
    diagnostics
        .into_iter()
        .filter(|d| {
            d.code != code::Code::E0200_UnexpectedToken
                || d.primary_span.map_or(true, |s| seen.insert((s.file, s.start)))
        })
        .collect()
}

// ============================================================================
// Parser state
// ============================================================================

/// Internal parser state. Holds the immutable token slice, a moving cursor,
/// and an accumulator for diagnostics. Not exposed publicly.
///
/// Fields are `pub(crate)` so the sibling action modules (`compilation`,
/// `decls`, `stmts`, `exprs`, …) can read and write the cursor and
/// emit diagnostics. The struct itself stays private — outside the
/// crate the only entry point is the free [`parse`] fn.
/// Maximum recursive-descent nesting depth for expressions, statements and
/// types before the parser reports [`code::Code::E0201_NestingTooDeep`].
///
/// Chosen well above anything hand-written -- real code rarely passes a depth
/// of 20 -- and well below the point where the default 8 MB main-thread stack
/// runs out. Each level costs a few hundred bytes across the
/// `parse_expr` -> ... -> `parse_primary` chain, so 256 leaves multiple orders
/// of magnitude of headroom.
///
/// Public because it is part of the contract with anyone embedding the front
/// end: the parser bounds its own recursion here, but this many levels of
/// frames still needs far more stack than a thread gets by default. Run the
/// front end on a large stack -- `juxc_driver::big_stack` does exactly that for
/// the compiler, the project tool and the language server.
pub const MAX_NESTING: u32 = 256;

pub(crate) struct Parser<'a> {
    /// Token stream from the lexer, EOF-terminated.
    pub(crate) tokens: &'a [Token],
    /// Index of the *next* token to be consumed. Indexes into `tokens`.
    pub(crate) pos: usize,
    /// Leftover closing `>`s from a split `>>` token. The lexer glues adjacent
    /// `>` into a single `GtGt`, but in **type position** a `>>` closes two
    /// nested generic lists (`List<List<int>>`). When a generic-close consumes a
    /// `GtGt`, it advances past the token and parks the *second* `>` here for the
    /// enclosing generic list to consume. Always drained back to 0 within a
    /// balanced generic close; only ever touched by the generic-close helpers
    /// ([`Self::close_generic_angle`]), so ordinary `>>`-shift parsing is
    /// unaffected. See `parse_generic_args` / `parse_generic_params`.
    pub(crate) pending_gt: u8,
    /// Diagnostics emitted along the way, in source order.
    pub(crate) diagnostics: Vec<Diagnostic>,
    /// Extra statements queued by a single `parse_stmt` call that
    /// desugars one source statement into several — currently only
    /// tuple destructuring (`var (q, r) = e;` → temp decl + one
    /// `var` per element). `parse_block` drains this after every
    /// statement so the extras land in source order at the same
    /// scope level.
    pub(crate) pending_stmts: Vec<juxc_ast::Stmt>,
    /// Annotations of the enclosing block-form annotations (`@export { … }`,
    /// grammar A.2.3), outermost first. Every top-level declaration parsed
    /// inside the braces carries them ahead of its own.
    pub(crate) block_annotations: Vec<juxc_ast::Annotation>,
    /// Monotonic counter for `__jux_tup{N}` destructuring temps —
    /// unique per compilation unit so nested/sibling destructures
    /// never collide.
    pub(crate) tuple_tmp_counter: u32,
    /// True when parsing a foreign declaration stub (`.jux.d`). In this mode a
    /// keyword-spelled token is accepted as a member declaration name (so a Rust
    /// `default()` / `match()` method can be surfaced verbatim) via
    /// [`Self::parse_decl_name`]. User `.jux` files keep `foreign_mode == false`
    /// and reject keyword names at parse, as before.
    pub(crate) foreign_mode: bool,
    /// Anonymous structs this file uses, declared at the end of the file
    /// (`juxc_ast::anon`), and their names.
    pub(crate) anon_decls: Vec<juxc_ast::ClassDecl>,
    pub(crate) anon_names: std::collections::HashSet<String>,
    /// Current recursive-descent nesting depth, guarded by
    /// [`Self::enter_nesting`] / [`Self::leave_nesting`]. See [`MAX_NESTING`].
    pub(crate) depth: u32,
    /// Set once the depth limit has been reported, so a single over-deep file
    /// yields one E0201 instead of one per nested construct on the way out.
    pub(crate) depth_reported: bool,
    /// Set while the type after `as` is parsed. There a `*` followed by the
    /// start of an operand is multiplication (`n as long * 2`), not a pointer
    /// marker; a `*` followed by anything else (`(n as int*) + 1`, `p as T*;`)
    /// is still a pointer (Layout-ABI §L.6.2).
    pub(crate) in_as_type: bool,
    /// Token index of the `->` that ends the switch arm whose `when` guard is
    /// being parsed. A guard is an ordinary expression, so without this
    /// `case 1 when ready -> "go"` read `ready -> "go"` as a lambda. That one
    /// arrow is never a lambda's; a lambda nested inside the guard
    /// (`when xs.any(x -> x > 0)`) has its own arrow and still parses.
    pub(crate) switch_arm_arrow: Option<usize>,
    /// Set when the declaration being parsed was written `unsafe public ...`
    /// (Layout-ABI L.5): the visibility parser consumed that `unsafe` and the
    /// modifier loop records it.
    pub(crate) leading_unsafe: bool,
    /// This file's aliases of ARRAY types (`type Bytes = ubyte[];`), name to
    /// the aliased type, collected on first use by [`Self::array_alias`]. A
    /// bare `{1, 2, 3}` initializer needs the array shape of the declared
    /// type, and under an alias the shape is in the alias's declaration.
    pub(crate) array_aliases: Option<std::collections::HashMap<String, juxc_ast::TypeRef>>,
    /// Keywords this file used as a parameter or local-variable name, each
    /// already reported once as `E0204` (§A.1.3). A later read of the name is
    /// taken as a name rather than as the keyword, so one mistake is one
    /// diagnostic instead of a cascade through every statement that uses it.
    pub(crate) keyword_bindings: std::collections::HashSet<String>,
}

impl<'a> Parser<'a> {
    /// Build a parser over the given token slice.
    pub(crate) fn new(tokens: &'a [Token]) -> Self {
        Self {
            tokens,
            pos: 0,
            pending_gt: 0,
            in_as_type: false,
            switch_arm_arrow: None,
            leading_unsafe: false,
            diagnostics: Vec::new(),
            pending_stmts: Vec::new(),
            block_annotations: Vec::new(),
            tuple_tmp_counter: 0,
            foreign_mode: false,
            anon_decls: Vec::new(),
            anon_names: std::collections::HashSet::new(),
            depth: 0,
            depth_reported: false,
            array_aliases: None,
            keyword_bindings: std::collections::HashSet::new(),
        }
    }

    /// The array type `name` aliases, when this file declares
    /// `type name = T[];` (at the top level, not generic). The whole file is
    /// scanned once, so an alias declared below its use is found too. An
    /// alias from another file is not visible here; the initializer then gets
    /// the "write the array type" diagnostic.
    pub(crate) fn array_alias(&mut self, name: &str) -> Option<juxc_ast::TypeRef> {
        if self.array_aliases.is_none() {
            self.array_aliases = Some(self.scan_array_aliases());
        }
        self.array_aliases.as_ref().and_then(|m| m.get(name).cloned())
    }

    /// Every non-generic top-level `type Name = T[];` in this file.
    pub(crate) fn scan_array_aliases(&mut self) -> std::collections::HashMap<String, juxc_ast::TypeRef> {
        let mut found = std::collections::HashMap::new();
        let mut depth = 0usize;
        for (i, tok) in self.tokens.iter().enumerate() {
            match &tok.kind {
                TokenKind::LBrace => depth += 1,
                TokenKind::RBrace => depth = depth.saturating_sub(1),
                TokenKind::Kw(Keyword::Type) if depth == 0 => {
                    // A throwaway parser positioned on the declaration;
                    // its diagnostics are the real parse's to report.
                    let mut probe = Parser::new(self.tokens);
                    probe.pos = i;
                    if let Some(alias) = probe.parse_type_alias_decl(Vec::new(), juxc_ast::Visibility::Package) {
                        if alias.generic_params.is_empty() && alias.target.array_shape.is_some() {
                            found.insert(alias.name.text, alias.target);
                        }
                    }
                }
                _ => {}
            }
        }
        found
    }

    /// Take one unit of nesting budget, or report E0201 and refuse.
    ///
    /// Recursive descent turns source nesting directly into compiler stack
    /// depth. Unbounded, a file of ten thousand nested parentheses overflows
    /// the stack and the process aborts with no diagnostic -- a crash, not an
    /// error. Callers that recurse ([`Self::parse_expr`], [`Self::parse_stmt`],
    /// [`Self::parse_type_ref`]) take budget here and give it back with
    /// [`Self::leave_nesting`]; on refusal they return `None`, which unwinds
    /// through the normal parse-failure path.
    ///
    /// Only the first refusal is reported. Once the limit is hit, every
    /// enclosing level would report the same thing on the way out, and one
    /// clear error beats thousands of identical ones.
    pub(crate) fn enter_nesting(&mut self) -> bool {
        if self.depth >= MAX_NESTING {
            if !self.depth_reported {
                self.depth_reported = true;
                let span = self.peek_span();
                self.diagnostics.push(
                    Diagnostic::error(
                        code::Code::E0201_NestingTooDeep,
                        format!(
                            "expression, type or block nested more than {MAX_NESTING} levels deep",
                        ),
                    )
                    .with_span(span),
                );
            }
            return false;
        }
        self.depth += 1;
        true
    }

    /// Give back one unit of nesting budget taken by [`Self::enter_nesting`].
    pub(crate) fn leave_nesting(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    // ------------------------------------------------------------------
    // Generic-angle closing — `>` token splitting
    // ------------------------------------------------------------------

    /// True when a generic-argument/parameter list is positioned at its closing
    /// `>` — either a parked split-`>` ([`Self::pending_gt`]), a real `Gt`, or
    /// the first `>` of a `GtGt`. Used to decide "close now vs. expect another
    /// comma-separated entry".
    pub(crate) fn at_generic_close(&self) -> bool {
        self.pending_gt > 0 || matches!(self.peek(), TokenKind::Gt | TokenKind::GtGt)
    }

    /// Consume one closing `>` of a generic list, transparently splitting a
    /// `>>` (`GtGt`) token: the first `>` closes the current list and the second
    /// is parked in [`Self::pending_gt`] for the enclosing list. Emits
    /// `E0200` via `expected` when no `>` is available. Returns whether a `>`
    /// was consumed.
    pub(crate) fn close_generic_angle(&mut self, expected: &str) -> bool {
        if self.pending_gt > 0 {
            self.pending_gt -= 1;
            return true;
        }
        match self.peek() {
            TokenKind::Gt => {
                self.advance();
                true
            }
            TokenKind::GtGt => {
                // Consume the glued `>>` and park its second `>`.
                self.advance();
                self.pending_gt += 1;
                true
            }
            _ => {
                self.diagnostics.push(
                    Diagnostic::error(
                        code::Code::E0200_UnexpectedToken,
                        format!("expected {expected}"),
                    )
                    .with_span(self.peek_span()),
                );
                false
            }
        }
    }

    // ------------------------------------------------------------------
    // Cursor primitives
    //
    // These are the only places that touch `self.pos` and `self.tokens`
    // directly — everything else builds on top.
    // ------------------------------------------------------------------

    /// The kind of the current token (the one about to be consumed).
    /// Always returns `&TokenKind::Eof` past end of input, never panics.
    pub(crate) fn peek(&self) -> &TokenKind {
        // The lexer guarantees an Eof at the end, but be defensive in case
        // we're handed a malformed stream.
        self.tokens.get(self.pos).map(|t| &t.kind).unwrap_or(&TokenKind::Eof)
    }

    /// Whether the next tokens are `operator <name> (` for one of the NAMED
    /// operators (§O.2.7): `hash` or `string`. A bare `operator (` is a Rust
    /// member literally called `operator` and is left to the member path.
    pub(crate) fn at_named_operator_call(&self) -> bool {
        let kind = |n: usize| self.tokens.get(self.pos + n).map(|t| &t.kind);
        matches!(kind(0), Some(TokenKind::Kw(juxc_lex::Keyword::Operator)))
            && matches!(kind(1), Some(TokenKind::Ident(name)) if name == "hash" || name == "string")
            && matches!(kind(2), Some(TokenKind::LParen))
    }

    /// Span of the current token. Useful for diagnostics anchored at the
    /// failure site.
    pub(crate) fn peek_span(&self) -> Span {
        self.tokens.get(self.pos).map(|t| t.span).unwrap_or(Span::DUMMY)
    }

    /// Span of the most recently consumed token. Useful when a parsing rule
    /// needs to anchor a closing span (e.g. a function decl's `}`).
    pub(crate) fn last_consumed_span(&self) -> Span {
        if self.pos == 0 { Span::DUMMY }
        else { self.tokens[self.pos - 1].span }
    }

    /// The modifier token just consumed plus the whitespace after it, up to
    /// the next token: the text a "remove this modifier" quick fix deletes.
    /// Call it right after eating the modifier.
    pub(crate) fn consumed_modifier_span(&self) -> Span {
        let kw = self.last_consumed_span();
        let next = self.peek_span();
        if next.start >= kw.end && next.file == kw.file {
            Span::in_file(kw.start, next.start, kw.file)
        } else {
            kw
        }
    }

    /// True once we're at end of file.
    pub(crate) fn at_eof(&self) -> bool {
        matches!(self.peek(), TokenKind::Eof)
    }

    /// Advance the cursor by one token, unless already at EOF.
    pub(crate) fn advance(&mut self) {
        if !self.at_eof() {
            self.pos += 1;
        }
    }

    // ------------------------------------------------------------------
    // Matching helpers — keyword / punctuation
    // ------------------------------------------------------------------

    /// Is the current token the keyword `kw`?
    pub(crate) fn at_kw(&self, kw: Keyword) -> bool {
        matches!(self.peek(), TokenKind::Kw(k) if *k == kw)
    }

    /// Consume the keyword `kw` if it's current. Returns whether anything
    /// was consumed.
    pub(crate) fn eat_kw(&mut self, kw: Keyword) -> bool {
        if self.at_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Consume `kw` or emit `E0200_UnexpectedToken` with `expected` as
    /// the human description. Returns whether anything was consumed.
    pub(crate) fn expect_kw(&mut self, kw: Keyword, expected: &str) -> bool {
        if self.eat_kw(kw) {
            true
        } else {
            self.diagnostics.push(
                Diagnostic::error(code::Code::E0200_UnexpectedToken, expected)
                    .with_span(self.peek_span()),
            );
            false
        }
    }

    /// Is the current token of the same enum-discriminant as `kind`?
    /// Used for **payload-less** token kinds (punctuation, EOF). For
    /// payload-carrying kinds (`Ident`, `Str`, …) match directly on
    /// `self.peek()` rather than using this.
    pub(crate) fn at(&self, kind: &TokenKind) -> bool {
        std::mem::discriminant(self.peek()) == std::mem::discriminant(kind)
    }

    /// Consume a payload-less token if it matches. Returns whether anything
    /// was consumed.
    pub(crate) fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.at(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Consume `kind` or emit `E0200_UnexpectedToken` with `expected` as
    /// the human description ("`)` to close argument list"). Returns
    /// whether the token was actually consumed — callers may want to know
    /// so they can adjust recovery.
    /// Report a keyword the language reserves and the spec documents but this
    /// phase does not implement, naming both the construct and where it is
    /// written down.
    ///
    /// Every caller pairs this with a recovery that consumes the construct, so
    /// the user gets ONE error about the real problem instead of a run of
    /// errors about whatever the parser tripped over next.
    pub(crate) fn reserved_not_implemented(
        &mut self,
        span: juxc_source::Span,
        what: &str,
        specified_in: &str,
    ) {
        self.diagnostics.push(
            Diagnostic::error(
                code::Code::E0203_ReservedNotImplemented,
                format!("{what} is not implemented yet ({specified_in}) -- rewrite without it"),
            )
            .with_span(span),
        );
    }

    pub(crate) fn expect(&mut self, kind: &TokenKind, expected: &str) -> bool {
        if self.eat(kind) {
            true
        } else {
            let span = self.peek_span();
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0200_UnexpectedToken,
                    format!("expected {expected}"),
                )
                .with_span(span),
            );
            false
        }
    }

    // ------------------------------------------------------------------
    // Names and identifiers
    // ------------------------------------------------------------------

    /// Consume one identifier token and produce an [`Ident`]. Emits
    /// `E0200_UnexpectedToken` and returns `None` if the current token
    /// isn't an identifier.
    pub(crate) fn parse_ident(&mut self) -> Option<Ident> {
        let span = self.peek_span();
        if let TokenKind::Ident(text) = self.peek() {
            let text = text.clone();
            self.advance();
            Some(Ident { text, span })
        } else {
            self.diagnostics.push(
                Diagnostic::error(code::Code::E0200_UnexpectedToken, "expected identifier")
                    .with_span(span),
            );
            None
        }
    }

    /// Consume a **member name** — an identifier OR a keyword used as one.
    ///
    /// After a `.` / `?.` (and in a few other member positions) the grammar is
    /// unambiguous: whatever follows names a field or method, never a statement.
    /// So a token that is a reserved keyword in *statement* position (`default`,
    /// `type`, `match`, `loop`, `box`, …) is just a plain member name here. This
    /// is what lets Jux call Rust APIs whose members collide with Jux keywords
    /// (`WindowOptions.default()`); the keyword-ness is purely contextual. Falls
    /// back to [`Self::parse_ident`] (and its diagnostic) for anything else.
    pub(crate) fn parse_member_name(&mut self) -> Option<Ident> {
        if let TokenKind::Kw(kw) = self.peek() {
            let span = self.peek_span();
            let text = kw.as_str().to_string();
            self.advance();
            return Some(Ident { text, span });
        }
        // The three literal constants (§A.2.9) lex as their own token kinds, so
        // they are not covered by the keyword arm above -- but a name position
        // cannot hold a literal either, so the same reasoning applies. Rust has
        // methods called `null` (`std::process::Stdio::null`), and without this
        // the generated `rust.std` stub failed to parse at that one line and
        // took EVERY declaration after it down with it.
        let literal_name = match self.peek() {
            TokenKind::Null => Some("null"),
            TokenKind::Bool(true) => Some("true"),
            TokenKind::Bool(false) => Some("false"),
            _ => None,
        };
        if let Some(text) = literal_name {
            let span = self.peek_span();
            self.advance();
            return Some(Ident {
                text: text.to_string(),
                span,
            });
        }
        self.parse_ident()
    }

    /// Consume a **declaration name** for a member (method / field / parameter /
    /// record component / foreign signature).
    ///
    /// A keyword-spelled token is accepted as the name. Every caller is a name
    /// position that follows a type or return type, so the grammar is
    /// unambiguous: a keyword there can only be the declared name, never a
    /// statement. Accepting it lets the RESOLVER diagnose a name uniformly:
    /// a Rust reserved word (`move`, `type`, `match`, `box`, `self`, …) gets the
    /// clean `E0305` "rename it", and a non-reserved keyword (`default`, …)
    /// becomes a valid member name (it lowers to legal Rust). Previously
    /// keyword-TOKEN names (`move`/`type`/`match`/`loop`) died here at parse with
    /// a terse `E0200` while plain-identifier names that happen to be Rust
    /// keywords (`box`/`self`) sailed through to the resolver — an inconsistency.
    /// (`foreign_mode` already relied on this acceptance for Rust stub members.)
    pub(crate) fn parse_decl_name(&mut self) -> Option<Ident> {
        self.parse_member_name()
    }

    /// Consume the name of a **parameter or local variable**. A keyword there
    /// is refused with one `E0204` (§A.1.3 reserves every Jux keyword) and then
    /// taken as the name, so the declaration and each later read of it parse
    /// instead of cascading into unrelated errors: `int f(int type) { return
    /// type; }` used to report a bare `return` and an expected expression.
    /// A foreign stub keeps its Rust names (`foreign_mode`), as before.
    pub(crate) fn parse_binding_name(&mut self, what: &str) -> Option<Ident> {
        if let TokenKind::Kw(kw) = self.peek() {
            if !self.foreign_mode {
                let span = self.peek_span();
                let text = kw.as_str().to_string();
                self.advance();
                self.report_keyword_binding(&text, span, what);
                return Some(Ident { text, span });
            }
        }
        self.parse_decl_name()
    }

    /// `E0204` for a keyword written as the name of a binding, once per name.
    pub(crate) fn report_keyword_binding(&mut self, text: &str, span: juxc_source::Span, what: &str) {
        self.keyword_bindings.insert(text.to_string());
        self.diagnostics.push(
            Diagnostic::error(
                code::Code::E0204_KeywordAsBindingName,
                format!("`{text}` is a Jux keyword, so it cannot name a {what}"),
            )
            .with_span(span)
            .with_help(format!("rename it, for example `{text}Value` or `{text}_` (§A.1.3)")),
        );
    }

    /// A keyword this file already reported as a binding name (`E0204`), which
    /// an expression reads as that name. Keywords that start an expression of
    /// their own keep that meaning.
    pub(crate) fn at_keyword_binding(&self) -> bool {
        match self.peek() {
            TokenKind::Kw(kw) => {
                !matches!(
                    kw,
                    Keyword::This
                        | Keyword::Super
                        | Keyword::New
                        | Keyword::Switch
                        | Keyword::Sizeof
                        | Keyword::Typeof
                        | Keyword::Await
                        | Keyword::Move
                        | Keyword::Throw
                        | Keyword::Try
                        | Keyword::If
                        | Keyword::Async
                        | Keyword::Unsafe
                ) && self.keyword_bindings.contains(kw.as_str())
            }
            _ => false,
        }
    }
}
