//! Expression parsing — the precedence cascade plus free helpers.
//!
//! Split out from `lib.rs` during the action-focused module
//! reorganization. Behavior is identical to the original methods.

use juxc_ast::{
    BinaryExpr, BinaryOp, CallExpr, CastExpr, Expr, FieldExpr, Ident, IndexExpr,
    InterpStringExpr, Literal, NewArrayExpr, NewObjectExpr, QualifiedName,
    RangeExpr, SizeOfExpr, TypeRef, UnaryExpr, UnaryOp,
};
use juxc_diagnostics::{code, Diagnostic};
use juxc_lex::{Keyword, TokenKind};
use juxc_source::Span;

use crate::literals::{
    parse_float_literal_text, parse_int_literal_signed, parse_int_literal_text,
    process_string_escapes,
};
use crate::Parser;

impl<'a> Parser<'a> {
    // ------------------------------------------------------------------
    // Expressions (§A.2.9)
    //
    // The full grammar is a layered precedence cascade. We start with the
    // smallest layer that hello.jux needs: primary expressions plus a
    // postfix-call chain. Binary operators, assignment, and the conditional
    // are added one precedence level at a time as features need them.
    // ------------------------------------------------------------------

    /// Parse any expression. Enters the precedence cascade.
    ///
    /// Layers (loosest binding first), per §A.2.9 / §A.4:
    ///
    ///  1. logical-or    — `||` (short-circuit)
    ///  2. logical-and   — `&&` (short-circuit)
    ///  3. bit-or        — `|`
    ///  4. bit-xor       — `^`
    ///  5. bit-and       — `&`
    ///  6. equality      — `==`, `!=`
    ///  7. comparison    — `<`, `<=`, `>`, `>=`
    ///  8. range         — `..`, `..=`
    ///  9. shift         — `<<`, `>>`
    /// 10. additive      — `+`, `-`
    /// 11. multiplicative — `*`, `/`, `%`
    /// 12. unary         — prefix `-`, `!`, `~`
    /// 13. postfix       — call, member access
    /// 14. primary       — literals, paths, parenthesized
    ///
    /// Per §A.4, bitwise ops `&`/`|`/`^` are **looser than equality** in
    /// Jux (Java/Python-style precedence). This is the opposite of Rust's
    /// ordering; the emitted Rust gets parens at lowering time to preserve
    /// the Jux tree shape.
    ///
    /// Layers not yet implemented (assignment-as-expression, conditional
    /// `? :`, elvis `?:`, three-way `<=>`, type-test `=>` / `in`, cast
    /// `as`) drop straight through to the next implemented layer and
    /// land as features need them.
    /// Parse one expression.
    ///
    /// Guards the recursion depth (E0201) and delegates to
    /// [`Self::parse_expr_inner`]. See [`crate::MAX_NESTING`].
    pub(crate) fn parse_expr(&mut self) -> Option<Expr> {
        if !self.enter_nesting() {
            return None;
        }
        let out = self.parse_expr_inner();
        self.leave_nesting();
        out
    }

    pub(crate) fn parse_expr_inner(&mut self) -> Option<Expr> {
        // Lambda forms — checked before the operator-precedence
        // chain because they bind looser than any binary op and
        // can be heralded by either `identifier ->` or `(…) ->`.
        // The lookahead in `looks_like_lambda_head` peeks past
        // matched parens and the optional `async` keyword to
        // decide; non-lambda parens fall through to `parse_primary`.
        if self.looks_like_lambda_head() {
            return self.parse_lambda();
        }
        self.parse_ternary()
    }

    /// Ternary (conditional) layer per §A.4 level 2 — the
    /// looser-than-everything-binary form `cond ? then : else`.
    /// Right-associative: `a ? b : c ? d : e` parses as
    /// `a ? b : (c ? d : e)`. Both branches recurse into
    /// `parse_ternary` so a nested ternary on the right-hand
    /// side stacks correctly. The condition itself parses at
    /// elvis precedence (level 3) since `?` here is the
    /// ternary marker, not the postfix-error-prop operator.
    pub(crate) fn parse_ternary(&mut self) -> Option<Expr> {
        let cond = self.parse_elvis()?;
        if !matches!(self.peek(), TokenKind::Question) {
            return Some(cond);
        }
        self.advance(); // '?'
        let then_branch = self.parse_expr()?;
        self.expect(&TokenKind::Colon, "':' in ternary expression");
        let else_branch = self.parse_ternary()?;
        let span = expr_span(&cond).join(expr_span(&else_branch));
        Some(Expr::Ternary(juxc_ast::TernaryExpr {
            condition: Box::new(cond),
            then_branch: Box::new(then_branch),
            else_branch: Box::new(else_branch),
            span,
        }))
    }

    /// Elvis (null-coalescing) layer per §A.4 level 3 — sits just
    /// below the ternary and just above logical-or. Right-
    /// associative: `a ?: b ?: c` parses as `a ?: (b ?: c)`. Both
    /// sides are full elvis-expressions, so a fallback that's
    /// itself a chain just nests one level deeper.
    ///
    /// Two spellings are accepted as aliases per
    /// `JUX-GRAMMAR-ADDENDUM.md` §A.1.6: `?:` (Kotlin/Groovy) and
    /// `??` (C#/JavaScript). Both produce the same `Expr::Elvis`
    /// AST node — the only difference is the surface syntax the
    /// user chose. Diagnostic spans cover the actual operator
    /// token, so an error report still names the spelling typed.
    pub(crate) fn parse_elvis(&mut self) -> Option<Expr> {
        let left = self.parse_logic_or()?;
        if matches!(
            self.peek(),
            TokenKind::QuestionColon | TokenKind::QuestionQuestion,
        ) {
            let op_span = self.peek_span();
            self.advance(); // '?:' or '??'
            // `x ?: throw E` (§T.6.2): the fallback may throw instead of
            // supplying a value. `throw` is an expression here and nowhere
            // else; the exception is everything that follows it.
            let fallback = if self.at_kw(Keyword::Throw) {
                let throw_span = self.peek_span();
                self.advance(); // `throw`
                let thrown = self.parse_elvis()?;
                let span = throw_span.join(self.last_consumed_span());
                Expr::Throw(Box::new(thrown), span)
            } else {
                // Right-associative: recurse into `parse_elvis` for the
                // fallback so chains stack the right way.
                self.parse_elvis()?
            };
            // The OPERATOR's span is part of it. Several expression kinds --
            // a literal above all -- carry no span, so joining only the two
            // operands gave `name ?? "x"` the same span as `name` alone, and
            // the two then collided in the span-keyed type map: the elvis read
            // back as its own nullable operand.
            let span = expr_span(&left).join(op_span).join(expr_span(&fallback));
            return Some(Expr::Elvis(juxc_ast::ElvisExpr {
                value: Box::new(left),
                fallback: Box::new(fallback),
                span,
            }));
        }
        Some(left)
    }

    /// Logical-OR layer: left-associative short-circuit `||` per §A.4
    /// level 4. Loosest binary operator currently modeled.
    pub(crate) fn parse_logic_or(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_logic_and()?;
        while matches!(self.peek(), TokenKind::OrOr) {
            self.advance();
            let right = self.parse_logic_and()?;
            left = make_binary(BinaryOp::Or, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Logical-AND layer: left-associative short-circuit `&&` per §A.4
    /// level 5. Tighter than `||`, looser than `|`.
    pub(crate) fn parse_logic_and(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_typetest()?;
        while matches!(self.peek(), TokenKind::AndAnd) {
            self.advance();
            let right = self.parse_typetest()?;
            left = make_binary(BinaryOp::And, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Type-test layer (§T.1.4) — `value => Type [binder]`. **Non-associative**
    /// and binds tighter than `&&`/`||` (so `x => Dog && y` parses as
    /// `(x => Dog) && y`), looser than the bitwise operators. The RHS is a
    /// *type* (parsed via [`Self::parse_type_ref`]) followed by an optional
    /// smart-cast binder identifier (`x => Dog d`). Yields [`Expr::TypeTest`].
    pub(crate) fn parse_typetest(&mut self) -> Option<Expr> {
        let value = self.parse_bit_or()?;
        if !matches!(self.peek(), TokenKind::FatArrow) {
            return Some(value);
        }
        self.advance(); // '=>'
        let ty = self.parse_type_ref()?;
        // Optional binder — a bare identifier right after the type
        // (`x => Dog d`). A following `&&`, `)`, etc. ends the test.
        let binder = if matches!(self.peek(), TokenKind::Ident(_)) {
            self.parse_ident()
        } else {
            None
        };
        let end = binder.as_ref().map(|b| b.span).unwrap_or(ty.span);
        let span = expr_span(&value).join(end);
        Some(Expr::TypeTest(juxc_ast::TypeTestExpr {
            value: Box::new(value),
            ty,
            binder,
            span,
        }))
    }

    /// Bitwise-OR layer: left-associative `|` per §A.4 level 6.
    pub(crate) fn parse_bit_or(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_bit_xor()?;
        while matches!(self.peek(), TokenKind::Pipe) {
            self.advance();
            let right = self.parse_bit_xor()?;
            left = make_binary(BinaryOp::BitOr, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Bitwise-XOR layer: left-associative `^` per §A.4 level 7.
    pub(crate) fn parse_bit_xor(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_bit_and()?;
        while matches!(self.peek(), TokenKind::Caret) {
            self.advance();
            let right = self.parse_bit_and()?;
            left = make_binary(BinaryOp::BitXor, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Bitwise-AND layer: left-associative `&` per §A.4 level 8.
    pub(crate) fn parse_bit_and(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_equality()?;
        while matches!(self.peek(), TokenKind::Amp) {
            self.advance();
            let right = self.parse_equality()?;
            left = make_binary(BinaryOp::BitAnd, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Equality layer: left-associative `==` and `!=`. Per §A.4 also
    /// includes `===` / `!==`, but those are reference-identity operators
    /// we don't model yet.
    pub(crate) fn parse_equality(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_comparison()?;
        while let Some(op) = self.peek_eq_op() {
            self.advance();
            let right = self.parse_comparison()?;
            left = make_binary(op, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Comparison layer: left-associative `<`, `<=`, `>`, `>=`. Per §A.4
    /// these are *non-chaining* at the type-checker level — `a < b < c`
    /// parses but should be rejected later. We accept it here and let a
    /// future tycheck pass complain. Operand is [`Self::parse_range`].
    pub(crate) fn parse_comparison(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_three_way()?;
        while let Some(op) = self.peek_cmp_op() {
            self.advance();
            let right = self.parse_three_way()?;
            left = make_binary(op, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Three-way layer (§A.4 level 11): `a <=> b`, non-chaining —
    /// grammar `three-way = type-test ('<=>' type-test)?`. Sits
    /// between the comparison family and ranges so `a <=> b > 0`
    /// reads as `(a <=> b) > 0`.
    pub(crate) fn parse_three_way(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let left = self.parse_range()?;
        if matches!(self.peek(), TokenKind::Spaceship) {
            self.advance();
            let right = self.parse_range()?;
            return Some(make_binary(BinaryOp::Cmp, left, right, start.join(self.last_consumed_span())));
        }
        Some(left)
    }

    /// Range layer: `a .. b` (exclusive) and `a ..= b` (inclusive) per
    /// §A.2.9 level 13. **Non-associative** — chaining `a..b..c` is a
    /// spec error (today we just stop after the first `..` and let
    /// downstream layers complain about the leftover token).
    ///
    /// Open ranges (`a..`, `..b`, `..=b`) are pattern-only per the spec
    /// and aren't accepted here. `step` is deferred.
    pub(crate) fn parse_range(&mut self) -> Option<Expr> {
        let left = self.parse_shift()?;
        let inclusive = match self.peek() {
            TokenKind::DotDot   => false,
            TokenKind::DotDotEq => true,
            _ => return Some(left),
        };
        self.advance(); // `..` or `..=`
        let right = self.parse_shift()?;
        // Contextual `step` modifier (§M.6.3): binds to the range it
        // follows, looser than the bound expressions themselves.
        let step = if matches!(self.peek(), TokenKind::Ident(s) if s == "step") {
            self.advance(); // 'step'
            self.parse_shift().map(Box::new)
        } else {
            None
        };
        let span = expr_span(&left).join(self.last_consumed_span());
        Some(Expr::Range(RangeExpr {
            start: Box::new(left),
            end: Box::new(right),
            step,
            inclusive,
            span,
        }))
    }

    /// Shift layer: left-associative `<<` and `>>` per §A.4 level 14.
    /// Operand is [`Self::parse_additive`] — additive binds tighter.
    pub(crate) fn parse_shift(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_additive()?;
        while let Some(op) = self.peek_shift_op() {
            self.advance();
            let right = self.parse_additive()?;
            left = make_binary(op, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// If the current token is a shift operator, return its [`BinaryOp`].
    pub(crate) fn peek_shift_op(&self) -> Option<BinaryOp> {
        match self.peek() {
            TokenKind::LtLt => Some(BinaryOp::Shl),
            TokenKind::GtGt => Some(BinaryOp::Shr),
            // Wrapping shifts (§S.2.1) share the shift level.
            TokenKind::LtLtPercent => Some(BinaryOp::WrapShl),
            TokenKind::GtGtPercent => Some(BinaryOp::WrapShr),
            _ => None,
        }
    }

    /// Additive layer: left-associative `+` and `-`.
    pub(crate) fn parse_additive(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_multiplicative()?;
        while let Some(op) = self.peek_add_op() {
            self.advance();
            let right = self.parse_multiplicative()?;
            left = make_binary(op, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// Multiplicative layer: left-associative `*`, `/`, `%`. Operand is
    /// [`Self::parse_as`] — `as` casts bind tighter than multiplicative.
    pub(crate) fn parse_multiplicative(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let mut left = self.parse_as()?;
        while let Some(op) = self.peek_mul_op() {
            self.advance();
            let right = self.parse_as()?;
            left = make_binary(op, left, right, start.join(self.last_consumed_span()));
        }
        Some(left)
    }

    /// `as` cast layer per §A.4 level 17 / §A.5.
    ///
    /// `e as T` is left-associative — `x as int as long` parses as
    /// `(x as int) as long`. Operand is [`Self::parse_unary`] (unary
    /// binds tighter).
    ///
    /// The `as` keyword is recognized via [`Keyword::As`]; the source
    /// representation `as` is a reserved keyword per §3.2.
    pub(crate) fn parse_as(&mut self) -> Option<Expr> {
        let mut expr = self.parse_unary()?;
        while self.at_kw(Keyword::As) {
            self.advance(); // consume `as`
            let saved = std::mem::replace(&mut self.in_as_type, true);
            let ty = self.parse_type_ref();
            self.in_as_type = saved;
            let ty = ty?;
            let span = expr_span(&expr).join(ty.span);
            expr = Expr::Cast(CastExpr {
                value: Box::new(expr),
                ty,
                span,
            });
        }
        Some(expr)
    }

    /// Unary layer: prefix `-`, `!`, `~`, and the C-style cast form
    /// `(T) expr` per §A.4 level 18 / §A.5.
    ///
    /// Right-associative: `--x` parses as `-(-x)`, `!!flag` as
    /// `!(!flag)`. This is implemented by recursing into
    /// `parse_unary` for the operand rather than dropping straight
    /// to postfix.
    ///
    /// **C-style cast disambiguation** (§A.5): when the cursor is at
    /// `(`, we use [`Self::looks_like_c_style_cast`] to peek past
    /// the closing `)` and check whether the parens contain a valid
    /// type AND the next token can start a unary expression. If
    /// both, `(T) expr` lowers to the same `Expr::Cast` shape as the
    /// postfix `expr as T` form — semantics are identical per the
    /// grammar addendum. Otherwise the `(` falls through to
    /// `parse_postfix` → `parse_primary`'s parenthesized-expression
    /// branch.
    ///
    /// The other §A.4-level-18 prefix operators (`+`, `move`, `await`,
    /// `&`, `*`) are not modeled yet.
    pub(crate) fn parse_unary(&mut self) -> Option<Expr> {
        // C-style cast first — looks like `(T) expr` and binds at
        // unary precedence. The lookahead is pure (no token
        // consumption, no diagnostics) so a mis-detection costs
        // nothing.
        if self.at(&TokenKind::LParen) && self.looks_like_c_style_cast() {
            return self.parse_c_style_cast();
        }
        // `await expr` per JUX-ASYNC-ADDENDUM §A.2 — a prefix unary
        // form at precedence level 18 (sibling to `-`, `!`, `~`).
        // The operand is itself parsed at unary precedence so
        // `await !flag` and `await -x` both parse correctly. The
        // tycheck pass is responsible for enforcing that `await`
        // appears only inside an `async` function body; the parser
        // accepts it anywhere and lets later phases flag misuse.
        // `move expr` -- the explicit-transfer operator of JUX-LANG-V1 §6.4
        // (`users.add(move alice);`), which JUX-MISSING-DEFS-ADDENDUM records
        // as deferred. Report it once and parse the operand anyway, so the
        // rest of the expression still checks and the user sees one error
        // rather than a run of "expected expression".
        if matches!(self.peek(), TokenKind::Kw(Keyword::Move)) {
            let span = self.peek_span();
            self.reserved_not_implemented(
                span,
                "the `move` operator",
                "specified in JUX-LANG-V1 §6.4, deferred per JUX-MISSING-DEFS-ADDENDUM",
            );
            self.advance(); // `move`
            return self.parse_unary();
        }
        if matches!(self.peek(), TokenKind::Kw(Keyword::Await)) {
            let start_span = self.peek_span();
            self.advance(); // 'await'
            let operand = self.parse_unary()?;
            let span = start_span.join(self.last_consumed_span());
            return Some(Expr::Await(Box::new(operand), span));
        }
        // **Prefix `++x` / `--x` in EXPRESSION position** (§A `incdec`,
        // value form). This branch is only reached when the inc/dec is
        // nested inside a larger expression — a *statement*-leading
        // `++x;` is intercepted earlier by `parse_stmt` and desugared to
        // `x += 1` with no value (see `stmts.rs`). Here we build the
        // value-yielding [`Expr::IncDec`] node instead. The operand is
        // parsed at unary precedence so `++a.b`, `++arr[i]`, and chains
        // bind correctly; lvalue validation (name/index/field, else
        // E0200) is shared with the statement path via
        // [`Self::make_incdec_expr`].
        if matches!(self.peek(), TokenKind::PlusPlus | TokenKind::MinusMinus) {
            let start_span = self.peek_span();
            let is_inc = matches!(self.peek(), TokenKind::PlusPlus);
            self.advance(); // '++' / '--'
            let operand = self.parse_unary()?;
            let span = start_span.join(self.last_consumed_span());
            return self.make_incdec_expr(operand, is_inc, /*is_prefix=*/ true, span);
        }
        let start_span = self.peek_span();
        let op = match self.peek() {
            TokenKind::Minus => Some(UnaryOp::Neg),
            TokenKind::Bang => Some(UnaryOp::Not),
            TokenKind::Tilde => Some(UnaryOp::BitNot),
            // Prefix `*` / `&` in expression position are the raw-pointer
            // deref / address-of operators (§A.2.9, `unsafe`-only). They're
            // unambiguous here — the binary `*` (multiply) and `&` (bit-and)
            // only appear after an operand, at binary precedence.
            TokenKind::Star => Some(UnaryOp::Deref),
            TokenKind::Amp => Some(UnaryOp::AddrOf),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            // **A minus sign directly on an integer literal folds into it.**
            // `-9223372036854775808` is `i64::MIN`, but the magnitude alone is
            // one past `i64::MAX` -- parsing the digits and negating afterwards
            // cannot express it, and used to yield `0` in silence. Java carves
            // out the same case in §3.10.1. Only a literal that IMMEDIATELY
            // follows the sign folds; `- (1)` and `-x` are ordinary negations.
            // Only the literal that NEEDS folding is folded: if the digits
            // parse on their own, the ordinary `Unary(Neg, literal)` shape is
            // kept, so nothing downstream sees a different tree for `-7`.
            if op == UnaryOp::Neg
                && matches!(self.peek(), TokenKind::Int(t) if parse_int_literal_signed(t, false).is_none())
            {
                if let TokenKind::Int(text) = self.peek().clone() {
                    let lit_span = self.peek_span();
                    self.advance();
                    let span = start_span.join(lit_span);
                    let lit = match parse_int_literal_signed(&text, true) {
                        Some(lit) => lit,
                        None => {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    code::Code::E0202_NumericLiteralOutOfRange,
                                    format!(
                                        "the literal `-{text}` is out of range -- the smallest a 64-bit signed integer literal can be is -9223372036854775808",
                                    ),
                                )
                                .with_span(span),
                            );
                            let mut lit = parse_int_literal_text(&text);
                            lit.value = 0;
                            lit
                        }
                    };
                    return Some(Expr::Literal(Literal::Int(lit)));
                }
            }
            // Right-associative: operand is itself parsed at unary precedence,
            // so a stack of prefix operators chains right-to-left.
            let operand = self.parse_unary()?;
            let span = start_span.join(self.last_consumed_span());
            return Some(Expr::Unary(UnaryExpr {
                op,
                operand: Box::new(operand),
                span,
            }));
        }
        self.parse_postfix()
    }

    /// Peek-only check for the C-style cast shape `( TYPE ) UNARY`.
    /// Walks the token stream without consuming anything or emitting
    /// diagnostics. Returns true exactly when:
    ///
    /// - the cursor is at `(`,
    /// - the tokens after `(` form a valid type-like sequence —
    ///   either a recognized **primitive type name** (`int`,
    ///   `long`, `String`, …) optionally with `<…>`/`?`/`[]`/`[N]`, OR
    ///   any qualified-name carrying an explicit generic/array/nullable
    ///   marker (`Box<int>`, `Foo?`, `Foo[]`),
    /// - the matching `)` closes the type cleanly, AND
    /// - the token after `)` can start a unary expression.
    ///
    /// **Disambiguation against parenthesized expressions** per
    /// `JUX-GRAMMAR-ADDENDUM.md` §A.5: `(int) x` is always a cast;
    /// `(x) y` (where `x` is a plain identifier with no type
    /// markers) is treated as a parenthesized expression so user
    /// code that just groups a name doesn't accidentally trip the
    /// cast path. Once name resolution can answer "is this name a
    /// type?", the bare-ident case can be re-promoted to a cast.
    ///
    /// Conservative on every ambiguity: anything we can't classify
    /// returns false, leaving `(...)` to flow through as a
    /// parenthesized expression. The real parsing still goes through
    /// [`Self::parse_type_ref`] and emits diagnostics there if the
    /// shape turns out to be wrong.
    pub(crate) fn looks_like_c_style_cast(&self) -> bool {
        let mut i = self.pos;
        // Must be at `(`.
        if !matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::LParen)) {
            return false;
        }
        i += 1;
        // Qualified name: Ident ('.' Ident)*. Track the first
        // segment's text so we can decide later whether it's a
        // recognized primitive.
        // `void` is a type only as `void*` (§L.7), so it is let in here and
        // held to having a pointer marker below.
        let first_ident = match self.tokens.get(i).map(|t| &t.kind) {
            Some(TokenKind::Ident(s)) => s.clone(),
            Some(TokenKind::Kw(Keyword::Void)) => "void".to_string(),
            _ => return false,
        };
        i += 1;
        let mut multi_segment = false;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dot)) {
            if !matches!(self.tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Ident(_))) {
                return false;
            }
            multi_segment = true;
            i += 2;
        }
        // Optional generic args — `(Circle<String>) s`. A balanced, type-only
        // `<…>` immediately before the closing `)` cannot be read as a
        // comparison chain (`a < b >` is not an expression), so its presence
        // makes the cast reading unambiguous, exactly like `?` or `[]`.
        let mut has_generic = false;
        if let Some(next) = self.skip_type_args(i) {
            has_generic = true;
            i = next;
        }
        // Optional nullable `?`.
        let mut has_nullable = false;
        if matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Question)) {
            has_nullable = true;
            i += 1;
        }
        // Optional array suffix `[]` or `[N]`.
        let mut has_array = false;
        if matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::LBracket)) {
            i += 1;
            if matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Int(_))) {
                i += 1;
            }
            if !matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::RBracket)) {
                return false;
            }
            has_array = true;
            i += 1;
        }
        // Optional raw-pointer markers, the outermost modifier (`(int*) n`,
        // `(void*) p`, §L.6.2). A `*` right before the `)` cannot be a
        // multiplication, so it makes the cast reading unambiguous.
        let mut has_pointer = false;
        while matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Star)) {
            has_pointer = true;
            i += 1;
        }
        if first_ident == "void" && !has_pointer {
            return false;
        }
        // Closing `)` of the cast.
        if !matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::RParen)) {
            return false;
        }
        i += 1;
        // Token after `)` must be able to start a unary expression.
        let followed_by_unary = matches!(
            self.tokens.get(i).map(|t| &t.kind),
            Some(TokenKind::Ident(_))
                | Some(TokenKind::Int(_))
                | Some(TokenKind::Float(_))
                | Some(TokenKind::Str(_))
                // A char literal starts a unary expression like any other.
                // Without it `(int) 'z'` was not read as a cast at all, and
                // the parenthesized `(int)` then failed as an expression.
                | Some(TokenKind::Char(_))
                | Some(TokenKind::InterpStr(_))
                | Some(TokenKind::RawStr(_))
                | Some(TokenKind::InterpRawStr(_))
                | Some(TokenKind::Bool(_))
                | Some(TokenKind::Null)
                | Some(TokenKind::Minus)
                | Some(TokenKind::Bang)
                | Some(TokenKind::Tilde)
                // `(void*) &n` and `(int) *p` (§L.6.2): the cast grammar takes
                // any unary operand. Only a primitive or marked type reaches a
                // cast with these; a bare `(count) * 2` stays a product below.
                | Some(TokenKind::Amp)
                | Some(TokenKind::Star)
                | Some(TokenKind::LParen)
                | Some(TokenKind::Kw(Keyword::New))
                | Some(TokenKind::Kw(Keyword::This))
                | Some(TokenKind::Kw(Keyword::Sizeof)),
        );
        if !followed_by_unary {
            return false;
        }
        // Final disambiguation: is the inner "type-like enough"
        // that we should treat the parens as a cast? Per the spec:
        //
        // - **Primitive name** (`int`, `String`, …) → always a cast.
        // - **User-named type with markers** (`Foo?`, `Foo[]`,
        //   `pkg.Foo[]`) → also a cast; the markers make the
        //   type-shape unambiguous.
        // - **Bare qualified name** (`Foo`, `pkg.Foo`) without any
        //   markers → could be a paren-expr around a variable
        //   reference; leave it alone until name resolution.
        if is_known_primitive_type_name(&first_ident) {
            return true;
        }
        if has_nullable || has_array || has_generic || multi_segment || has_pointer {
            return true;
        }
        // Bare single-segment name (`(Dog) x`): a reference cast to a class /
        // interface. Treat it as a cast only when the operand begins with an
        // **unambiguous atom** — an identifier, a literal, `this`, `new`, or
        // `sizeof`. We deliberately exclude `(`, `-`, `!`, `~` (already in
        // `followed_by_unary`): `(f)(x)` is a call, `(a) - b` is a
        // subtraction, etc. A bare `(Name) atom` has no other valid reading
        // (juxtaposed expressions aren't legal), so this is unambiguous.
        matches!(
            self.tokens.get(i).map(|t| &t.kind),
            Some(TokenKind::Ident(_))
                | Some(TokenKind::Int(_))
                | Some(TokenKind::Float(_))
                | Some(TokenKind::Str(_))
                // A char literal starts a unary expression like any other.
                // Without it `(int) 'z'` was not read as a cast at all, and
                // the parenthesized `(int)` then failed as an expression.
                | Some(TokenKind::Char(_))
                | Some(TokenKind::InterpStr(_))
                | Some(TokenKind::RawStr(_))
                | Some(TokenKind::InterpRawStr(_))
                | Some(TokenKind::Bool(_))
                | Some(TokenKind::Null)
                | Some(TokenKind::Kw(Keyword::This))
                | Some(TokenKind::Kw(Keyword::New))
                | Some(TokenKind::Kw(Keyword::Sizeof)),
        )
    }

    /// Non-consuming scan of a balanced type-argument list starting at
    /// `tokens[i] == '<'`. Returns the index just past the closing `>`, or
    /// `None` when the list doesn't balance or contains a token that cannot
    /// appear inside a type-arg list — in which case the `<` is the
    /// less-than operator, not the start of type arguments.
    ///
    /// Shared by the two places that must decide that question without
    /// consuming input: the postfix turbofish form (`id<int>(5)`) and the
    /// C-style cast (`(Circle<String>) s`).
    pub(crate) fn skip_type_args(&self, mut i: usize) -> Option<usize> {
        if !matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Lt)) {
            return None;
        }
        i += 1;
        let mut depth: i32 = 1;
        // An empty `<>` is not a valid type-arg list — require at least one
        // type-ish token before the close.
        let mut saw_inner = false;
        while depth > 0 {
            match self.tokens.get(i).map(|t| &t.kind) {
                Some(TokenKind::Lt) => depth += 1,
                Some(TokenKind::Gt) => depth -= 1,
                // A glued `>>` closes two nested lists at once.
                Some(TokenKind::GtGt) => depth -= 2,
                // Tokens that legitimately appear inside a type-arg list:
                // names (`int`, `pkg.Foo`), separators, array markers, the
                // nullable / wildcard `?`, const-generic literal args
                // (`cap<8>`, `flag<true>`), and wildcard bounds
                // (`? extends Shape`, `? super Dog`).
                Some(TokenKind::Ident(_))
                | Some(TokenKind::Int(_))
                | Some(TokenKind::Bool(_))
                | Some(TokenKind::Dot)
                | Some(TokenKind::Comma)
                | Some(TokenKind::LBracket)
                | Some(TokenKind::RBracket)
                | Some(TokenKind::Question)
                | Some(TokenKind::Kw(Keyword::Extends))
                | Some(TokenKind::Kw(Keyword::Super)) => saw_inner = true,
                // A pointer type's `*` (`transmute<int*, uint>(p)`, §L.7.4),
                // only right after a name or another `*`: an expression
                // `a < b * c > (d)` would be a chained comparison, which Jux
                // rejects anyway.
                Some(TokenKind::Star)
                    if matches!(
                        self.tokens.get(i - 1).map(|t| &t.kind),
                        Some(TokenKind::Ident(_)) | Some(TokenKind::Star)
                    ) => {}
                // Anything else (operators, `(`, EOF, …) means this `<` is a
                // comparison, not a type-arg list.
                _ => return None,
            }
            i += 1;
            if depth < 0 {
                return None;
            }
        }
        saw_inner.then_some(i)
    }

    /// Non-consuming lookahead: does the `<` at the cursor begin an
    /// explicit call-site type-argument list, `expr '<' types '>' '('`?
    ///
    /// This is the postfix turbofish form the spec gives for explicit
    /// generic calls (`id<int>(5)`, `obj.pick<String>(x)`). The `<`
    /// is otherwise the less-than operator, so we commit to the
    /// type-arg reading only when the angle list balances cleanly,
    /// contains nothing that *can't* appear in a type list, and is
    /// immediately followed by a call `(`. Same ambiguity tradeoff as
    /// C#: a pathological `a < b > (c)` double-comparison parses as a
    /// generic call — but that shape is type-nonsensical in practice.
    /// Conservative on every uncertainty: returns false so `<` flows
    /// through as a comparison operator.
    pub(crate) fn looks_like_explicit_type_args(&self) -> bool {
        // `i` lands just past the balanced close; an explicit type-arg list is
        // only meaningful when a call `(` follows.
        let Some(i) = self.skip_type_args(self.pos) else {
            return false;
        };
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::LParen))
    }

    /// Real-parse path for the C-style cast form once
    /// [`Self::looks_like_c_style_cast`] has confirmed the shape.
    /// Consumes `(`, parses the type, consumes `)`, parses the
    /// unary operand, and wraps it in `Expr::Cast` — identical to
    /// the `as T` postfix form's AST shape.
    fn parse_c_style_cast(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        self.advance(); // '('
        let ty = self.parse_type_ref()?;
        self.expect(&TokenKind::RParen, "')' to close cast type");
        let operand = self.parse_unary()?;
        let span = start.join(expr_span(&operand));
        Some(Expr::Cast(CastExpr {
            value: Box::new(operand),
            ty,
            span,
        }))
    }

    /// If the current token is an equality operator, return its
    /// [`BinaryOp`]; otherwise `None`. Does **not** advance.
    pub(crate) fn peek_eq_op(&self) -> Option<BinaryOp> {
        match self.peek() {
            TokenKind::EqEq  => Some(BinaryOp::Eq),
            TokenKind::NotEq => Some(BinaryOp::NotEq),
            // Reference identity (§T.1.4) sits at the same precedence
            // level as `==` and is left-associative with it.
            TokenKind::StrictEq    => Some(BinaryOp::RefEq),
            TokenKind::StrictNotEq => Some(BinaryOp::RefNeq),
            _ => None,
        }
    }

    /// If the current token is a comparison operator, return its
    /// [`BinaryOp`]; otherwise `None`. Does **not** advance.
    pub(crate) fn peek_cmp_op(&self) -> Option<BinaryOp> {
        match self.peek() {
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::Le => Some(BinaryOp::Le),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::Ge => Some(BinaryOp::Ge),
            // Containment test `x in xs` (§O.2.4) — same level as the
            // comparisons. `in` is a CONTEXTUAL keyword (lexes as an
            // identifier); two adjacent expressions are never valid,
            // so an `in` identifier in operator position is
            // unambiguous.
            TokenKind::Ident(s) if s == "in" => Some(BinaryOp::In),
            _ => None,
        }
    }

    /// If the current token is an additive operator, return its
    /// [`BinaryOp`]; otherwise `None`. Does **not** advance.
    pub(crate) fn peek_add_op(&self) -> Option<BinaryOp> {
        match self.peek() {
            TokenKind::Plus  => Some(BinaryOp::Add),
            TokenKind::Minus => Some(BinaryOp::Sub),
            // Wrapping forms (§S.2.1) share the additive level.
            TokenKind::PlusPercent  => Some(BinaryOp::WrapAdd),
            TokenKind::MinusPercent => Some(BinaryOp::WrapSub),
            _ => None,
        }
    }

    /// If the current token is a multiplicative operator, return its
    /// [`BinaryOp`]; otherwise `None`. Does **not** advance.
    pub(crate) fn peek_mul_op(&self) -> Option<BinaryOp> {
        match self.peek() {
            TokenKind::Star    => Some(BinaryOp::Mul),
            TokenKind::Slash   => Some(BinaryOp::Div),
            TokenKind::Percent => Some(BinaryOp::Rem),
            // Wrapping mul (§S.2.1) shares the multiplicative level.
            TokenKind::StarPercent => Some(BinaryOp::WrapMul),
            _ => None,
        }
    }

    /// `postfix = primary postfix-op*` per §A.2.9.
    ///
    /// Postfix operators recognized so far:
    /// - `(args)` — call.
    /// - `[index]` — element access (array index, future map lookup).
    ///
    /// Future: `.name`, `?.name`, `?`, `!!`, `::name`, …
    pub(crate) fn parse_postfix(&mut self) -> Option<Expr> {
        // Where the operand starts. A literal carries no span of its own, so
        // `(2.0).nosuch()` built its call span from `Span::DUMMY` and the
        // error was reported at 1:1; the operand's first token stands in.
        let first = self.peek_span();
        let anchor = move |e: &Expr| {
            let s = expr_span(e);
            if s == Span::DUMMY {
                first
            } else {
                s
            }
        };
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek() {
                TokenKind::LParen => {
                    // call: callee(args)
                    self.advance(); // '('
                    let (args, arg_names) = self.parse_arg_list();
                    let end = self.peek_span();
                    self.expect(&TokenKind::RParen, "')' to close argument list");
                    let span = anchor(&expr).join(end);
                    expr = Expr::Call(CallExpr {
                        callee: Box::new(expr),
                        explicit_generic_args: Vec::new(),
                        args,
                        arg_names,
                        eval_order: Vec::new(),
                        span,
                    });
                }
                // Explicit call-site type arguments: `callee<T, …>(args)`
                // (spec postfix turbofish). Only taken when the lookahead
                // confirms a balanced `<…>` immediately followed by `(`,
                // so the `<` operator path is otherwise untouched.
                TokenKind::Lt if self.looks_like_explicit_type_args() => {
                    let explicit_generic_args = self.parse_generic_args_concrete();
                    self.advance(); // '(' — guaranteed present by the lookahead
                    let (args, arg_names) = self.parse_arg_list();
                    let end = self.peek_span();
                    self.expect(&TokenKind::RParen, "')' to close argument list");
                    let span = anchor(&expr).join(end);
                    expr = Expr::Call(CallExpr {
                        callee: Box::new(expr),
                        explicit_generic_args,
                        args,
                        arg_names,
                        eval_order: Vec::new(),
                        span,
                    });
                }
                TokenKind::Question => {
                    // Postfix `?` — error propagation (§X.4.1). The
                    // SAME token starts a ternary (`c ? a : b`), so
                    // commit only when the NEXT token cannot begin an
                    // expression: terminators, closers, member access.
                    // Anything else parses as a ternary downstream.
                    // (Write `(x?) - 1` to force the postfix reading
                    // before an ambiguous operator.)
                    let next = self.tokens.get(self.pos + 1).map(|t| &t.kind);
                    let is_postfix = matches!(
                        next,
                        Some(TokenKind::Semicolon)
                            | Some(TokenKind::RParen)
                            | Some(TokenKind::RBracket)
                            | Some(TokenKind::RBrace)
                            | Some(TokenKind::Comma)
                            | Some(TokenKind::Dot)
                            | Some(TokenKind::QuestionDot)
                            | Some(TokenKind::Eof)
                    );
                    if !is_postfix {
                        break;
                    }
                    let qspan = self.peek_span();
                    self.advance(); // '?'
                    let span = anchor(&expr).join(qspan);
                    expr = Expr::ErrorProp(Box::new(expr), span);
                }
                TokenKind::LBracket => {
                    // index: array[index]
                    self.advance(); // '['
                    let index = self.parse_expr()?;
                    let end = self.peek_span();
                    self.expect(&TokenKind::RBracket, "']' to close index expression");
                    let span = anchor(&expr).join(end);
                    expr = Expr::Index(IndexExpr {
                        array: Box::new(expr),
                        index: Box::new(index),
                        span,
                    });
                }
                TokenKind::Dot => {
                    // field access: object.field (Java-style member access).
                    //
                    // Two forms accepted here:
                    //   - `object.identifier` — the regular Java/C-like
                    //     named-member access.
                    //   - `object.0`, `object.1`, … — tuple-element
                    //     access (per JUX-LANG-V1 tuple addendum). Rust
                    //     uses the same `.0` spelling so the field
                    //     stores the numeric literal text verbatim and
                    //     the backend emits `expr.0` unchanged.
                    self.advance(); // '.'
                    let field = if let TokenKind::Int(_) = self.peek() {
                        // Tuple-element access: store the digit run as
                        // a synthetic Ident whose text is the integer
                        // literal verbatim (e.g. "0", "1"). The backend
                        // re-emits `expr.0` which matches Rust's tuple-
                        // indexing syntax exactly.
                        let span = self.peek_span();
                        let text = match self.peek() {
                            TokenKind::Int(raw) => raw.clone(),
                            _ => unreachable!(),
                        };
                        self.advance(); // consume the int literal
                        juxc_ast::Ident { text, span }
                    } else if self.at_named_operator_call() {
                        // `x.operator hash()` / `x.operator string()` (§O.2.7):
                        // invoking one of a value's named operators directly.
                        // Kept as a member named `operator hash`, which no
                        // identifier can spell, so it can never collide with a
                        // real member -- and a Rust member that is literally
                        // called `operator` (`x.operator()`) still parses as one.
                        let start = self.peek_span();
                        self.advance(); // `operator`
                        let op = self.peek_span();
                        let text = match self.peek() {
                            TokenKind::Ident(name) => format!("operator {name}"),
                            _ => unreachable!("checked by at_named_operator_call"),
                        };
                        self.advance();
                        juxc_ast::Ident { text, span: start.join(op) }
                    } else {
                        // A keyword after `.` is a member name, not a keyword
                        // (`opts.default()`, `v.type()`): member position is
                        // unambiguous, so we accept the keyword spelling here.
                        self.parse_member_name()?
                    };
                    let span = anchor(&expr).join(field.span);
                    expr = Expr::Field(FieldExpr {
                        object: Box::new(expr),
                        field,
                        safe: false,
                        span,
                    });
                }
                TokenKind::BangBang => {
                    // Non-null assertion `expr!!` (§A.4 level 19).
                    // Postfix, so it chains: `a.peer!!.id` asserts
                    // `peer` then reads `.id` off the unwrapped value.
                    let end = self.peek_span();
                    self.advance(); // '!!'
                    let span = anchor(&expr).join(end);
                    expr = Expr::NotNullAssert(Box::new(expr), span);
                }
                TokenKind::QuestionDot => {
                    // Safe-navigation: `object?.field` and `object?.method(args)`.
                    // Same parse shape as `.`, but the resulting
                    // `FieldExpr` carries `safe: true` so the
                    // backend can lower it to
                    // `object.as_ref().map(|x| x.field.clone())`.
                    // Call-form follows by the next loop iteration
                    // picking up the `(` and wrapping in `CallExpr`.
                    self.advance(); // '?.'
                    let field = self.parse_member_name()?;
                    let span = anchor(&expr).join(field.span);
                    expr = Expr::Field(FieldExpr {
                        object: Box::new(expr),
                        field,
                        safe: true,
                        span,
                    });
                }
                TokenKind::ColonColon => {
                    // Method reference: `Receiver::member` per
                    // §A.4 level 20. Only meaningful when the LHS
                    // is a single-segment Path naming a type
                    // (class / record / enum / interface). For
                    // other LHS shapes we still build the
                    // `MethodRefExpr` — the resolver / tycheck
                    // flag the bad name with the normal E0301 /
                    // E0413 diagnostics, so the parser stays
                    // permissive here.
                    self.advance(); // '::'
                    // Constructor reference — `Type::new` (§M.8).
                    // `new` lexes as a keyword, so it needs its own
                    // acceptance ahead of the identifier path.
                    let member = if self.at_kw(Keyword::New) {
                        let span = self.peek_span();
                        self.advance();
                        juxc_ast::Ident { text: "new".to_string(), span }
                    } else {
                        self.parse_ident()?
                    };
                    let receiver = match &expr {
                        Expr::Path(qn) => qn.clone(),
                        // `this::greet`: a bound reference to one of this
                        // object's own methods (Missing-defs §M.8.2).
                        Expr::This(span) => juxc_ast::QualifiedName {
                            segments: vec![juxc_ast::Ident { text: "this".to_string(), span: *span }],
                            span: *span,
                        },
                        _ => {
                            // Synthesize an empty qualified-name
                            // and rely on the diagnostic for the
                            // shape error; expression position
                            // before `::` is supposed to be a
                            // type path.
                            self.diagnostics.push(
                                Diagnostic::error(
                                    code::Code::E0200_UnexpectedToken,
                                    "left-hand side of `::` must be a type name or a variable",
                                )
                                .with_span(expr_span(&expr)),
                            );
                            return Some(expr);
                        }
                    };
                    let span = receiver.span.join(member.span);
                    expr = Expr::MethodRef(juxc_ast::MethodRefExpr {
                        receiver,
                        member,
                        span,
                    });
                }
                // **Postfix `x++` / `x--` in EXPRESSION position** (§A
                // `incdec`, value form). Reached only when the inc/dec is
                // nested in a larger expression: a *statement* `x++;` is
                // handled earlier by `parse_stmt` (desugared to `x += 1`,
                // no value). Wrap whatever postfix chain we just parsed
                // (`x`, `a.b`, `arr[i]`) as the value-yielding
                // [`Expr::IncDec`]. We then `break` — `x++ ++` is not a
                // place, so a second inc/dec would be rejected by the
                // lvalue check anyway, and stopping here keeps the error
                // crisp. `?` returns `None` on a bad place.
                TokenKind::PlusPlus | TokenKind::MinusMinus => {
                    let is_inc = matches!(self.peek(), TokenKind::PlusPlus);
                    let end = self.peek_span();
                    self.advance(); // '++' / '--'
                    let span = anchor(&expr).join(end);
                    expr = self.make_incdec_expr(expr, is_inc, /*is_prefix=*/ false, span)?;
                    break;
                }
                _ => break,
            }
        }
        Some(expr)
    }

    /// Build the value-yielding [`Expr::IncDec`] for an expression-
    /// position `++`/`--` (§A `incdec`, value form).
    ///
    /// The `target` must be an assignable place — a single-segment name,
    /// an array element (`arr[i]`), or a field (`obj.f`). This is the
    /// SAME lvalue rule [`Self::make_incdec`] enforces for the statement
    /// form; anything else is reported as `E0200` and the method returns
    /// `None` (so `?` propagates the parse failure).
    ///
    /// `is_inc` selects `++` vs `--`; `is_prefix` selects the prefix
    /// (`++x`, yields the NEW value) vs postfix (`x++`, yields the OLD
    /// value) form. `span` covers the whole operator+operand source.
    pub(crate) fn make_incdec_expr(
        &mut self,
        target: Expr,
        is_inc: bool,
        is_prefix: bool,
        span: Span,
    ) -> Option<Expr> {
        // Shared lvalue gate: a bare name, an index, or a field. The
        // single-segment restriction matches `make_incdec` — a dotted
        // path (`a.b.c`) reaches us as `Expr::Field`, not `Expr::Path`,
        // so a multi-segment `Path` here would be a namespaced read,
        // which is not an assignable place.
        let is_lvalue = matches!(&target, Expr::Path(qn) if qn.segments.len() == 1)
            || matches!(&target, Expr::Index(_) | Expr::Field(_));
        if !is_lvalue {
            self.diagnostics.push(
                Diagnostic::error(
                    code::Code::E0200_UnexpectedToken,
                    "`++`/`--` requires an assignable place (a name, array element, or field)",
                )
                .with_span(span),
            );
            return None;
        }
        Some(Expr::IncDec(juxc_ast::IncDecExpr {
            target: Box::new(target),
            is_inc,
            is_prefix,
            span,
        }))
    }

    /// `primary = literal | identifier | 'this' | 'super' | …` per §A.2.9.
    /// Milestone-1 coverage: literals (int/string/bool/null) and identifier
    /// paths only.
    pub(crate) fn parse_primary(&mut self) -> Option<Expr> {
        // Clone the kind so we can advance() without borrow-checker grief.
        let span = self.peek_span();
        // A keyword already refused as a binding's name (E0204) reads as that
        // name, so the one mistake is reported once.
        if self.at_keyword_binding() {
            if let TokenKind::Kw(kw) = self.peek().clone() {
                self.advance();
                let ident = Ident { text: kw.as_str().to_string(), span };
                return Some(Expr::Path(QualifiedName { segments: vec![ident], span }));
            }
        }
        match self.peek().clone() {
            TokenKind::Str(text) => {
                self.advance();
                // Decode escape sequences per `JUX-GRAMMAR-ADDENDUM.md`
                // §A.1.5. The lexer handed us the raw bytes between the
                // quotes; we turn `\n`, `\u{…}`, `\xHH`, etc. into real
                // characters here so downstream phases see the literal
                // content rather than its source-form spelling. Invalid
                // escapes fire a diagnostic against the string's span;
                // the offending sequence is dropped from the value so
                // parsing keeps going.
                let (decoded, errs) = process_string_escapes(&text);
                for msg in errs {
                    self.diagnostics.push(
                        Diagnostic::error(code::Code::E0200_UnexpectedToken, msg)
                            .with_span(span),
                    );
                }
                Some(Expr::Literal(Literal::String(decoded)))
            }
            TokenKind::InterpStr(raw) => {
                // Interpolated string per §3.4 — `$"…$name…${expr}…"`.
                //
                // The lexer captured the raw bytes between the quotes;
                // `parse_interp_segments` walks them and produces the
                // segment list. For each `${…}` it recursively lex+parses
                // the contained expression as an ordinary Jux expression.
                self.advance();
                // `span.start` is the interp token's absolute offset; hole
                // expressions rebase against it so their spans stay unique
                // (collision-free `expr_types` keys).
                let segments = self.parse_interp_segments(&raw, true, span.start as usize, span.file);
                Some(Expr::InterpString(InterpStringExpr {
                    segments,
                    span,
                }))
            }
            // `"""…"""` raw string (§3.4): the bytes between the
            // triple quotes are the value VERBATIM — no escape
            // decoding, embedded newlines and backslashes included.
            TokenKind::RawStr(text) => {
                self.advance();
                Some(Expr::Literal(Literal::String(text)))
            }
            // `$"""…"""` raw INTERPOLATED string (§3.4): `$name` /
            // `${expr}` markers still interpolate, but backslashes
            // stay literal (decode_escapes = false).
            TokenKind::InterpRawStr(raw) => {
                self.advance();
                let segments = self.parse_interp_segments(&raw, false, span.start as usize, span.file);
                Some(Expr::InterpString(InterpStringExpr {
                    segments,
                    span,
                }))
            }
            TokenKind::Bool(b) => {
                self.advance();
                Some(Expr::Literal(Literal::Bool(b)))
            }
            TokenKind::Char(raw) => {
                // Character literal `'A'` / `'\n'` / `'\u{263A}'`
                // (§A.1.5). The lexer hands over the raw bytes between
                // the quotes; escapes decode through the same machinery
                // strings use, then we require exactly ONE code point.
                self.advance();
                let (decoded, errors) = process_string_escapes(&raw);
                for msg in errors {
                    self.diagnostics.push(
                        Diagnostic::error(code::Code::E0200_UnexpectedToken, msg)
                            .with_span(span),
                    );
                }
                let mut chars = decoded.chars();
                let ch = chars.next().unwrap_or('\0');
                if chars.next().is_some() {
                    self.diagnostics.push(
                        Diagnostic::error(
                            code::Code::E0200_UnexpectedToken,
                            "character literal must contain exactly one character",
                        )
                        .with_span(span),
                    );
                }
                Some(Expr::Literal(Literal::Char(ch)))
            }
            TokenKind::Null => {
                self.advance();
                Some(Expr::Literal(Literal::Null))
            }
            TokenKind::Int(text) => {
                self.advance();
                let lit = match parse_int_literal_signed(&text, false) {
                    Some(lit) => lit,
                    None => {
                        self.diagnostics.push(
                            Diagnostic::error(
                                code::Code::E0202_NumericLiteralOutOfRange,
                                format!(
                                    "the literal `{text}` is out of range -- the largest a 64-bit signed integer literal can be is 9223372036854775807, and a `uL` literal 18446744073709551615",
                                ),
                            )
                            .with_span(span),
                        );
                        let mut lit = parse_int_literal_text(&text);
                        lit.value = 0;
                        lit
                    }
                };
                Some(Expr::Literal(Literal::Int(lit)))
            }
            TokenKind::Float(text) => {
                self.advance();
                let lit = parse_float_literal_text(&text);
                Some(Expr::Literal(Literal::Float(lit)))
            }
            // `alignof '(' (type | expression) ')'` (Layout-ABI §L.1.5, ERRATA
            // E61): `sizeof`'s twin for alignment. It is a contextual word, not
            // a keyword, so it only takes this meaning directly before `(`.
            TokenKind::Ident(name)
                if name == "alignof" && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::LParen)) =>
            {
                let start = self.peek_span();
                self.advance(); // 'alignof'
                self.expect(&TokenKind::LParen, "'(' after `alignof`");
                let type_operand = self.try_sizeof_type_operand();
                let operand = match &type_operand {
                    Some(t) => Expr::Path(t.name.clone()),
                    None => self.parse_expr()?,
                };
                self.expect(&TokenKind::RParen, "')' to close `alignof`");
                let end = self.last_consumed_span();
                Some(Expr::SizeOf(SizeOfExpr {
                    operand: Box::new(operand),
                    type_operand,
                    is_align: true,
                    span: start.join(end),
                }))
            }
            TokenKind::Ident(_) => {
                // Single identifier. Dotted member access (`a.b.c`) is
                // built up by `parse_postfix` as a chain of `FieldExpr`,
                // not by greedy `.`-consumption here. That keeps the
                // shape of `arr.length` as `Field(Path([arr]), length)`
                // — distinct from a multi-segment qualified name like
                // an import path.
                let ident = self.parse_ident()?;
                let span = ident.span;
                Some(Expr::Path(QualifiedName { segments: vec![ident], span }))
            }
            TokenKind::Kw(Keyword::This) => {
                // `this` — the implicit receiver inside a class
                // constructor or instance method per §7.3. Just a leaf
                // expression here; field access (`this.x`) is built up
                // through the postfix chain (`parse_postfix`).
                let span = self.peek_span();
                self.advance();
                Some(Expr::This(span))
            }
            TokenKind::Kw(Keyword::Super) => {
                // `super` — superclass-qualified call receiver (§6.9.4). A
                // leaf here; the postfix chain builds `super.method(args)`.
                // tycheck rejects a bare `super` (one not followed by a
                // `.method(...)` call).
                let span = self.peek_span();
                self.advance();
                Some(Expr::Super(span))
            }
            TokenKind::Kw(Keyword::If) => {
                // If-expression (§A.2.9): `if (cond) expr else expr`,
                // value form — `else` is MANDATORY (E0260; only the
                // statement form may omit it). Desugars directly to
                // the ternary node (`cond ? a : b`), which carries
                // identical semantics through every later phase.
                // Statement-position `if` never reaches here —
                // `parse_stmt` claims it first — so this arm only
                // fires in genuine expression positions
                // (`var x = if (c) a else b;`).
                self.advance(); // 'if'
                self.expect(&TokenKind::LParen, "'(' after `if` in an if-expression");
                let condition = self.parse_expr()?;
                self.expect(&TokenKind::RParen, "')' after if-expression condition");
                let then_branch = self.parse_expr()?;
                if !self.eat_kw(Keyword::Else) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            code::Code::E0260_IfExprMissingElse,
                            "if-expression needs an `else` branch -- the value form must produce a value on every path",
                        )
                        .with_span(span.join(self.last_consumed_span())),
                    );
                    return Some(then_branch);
                }
                let else_branch = self.parse_expr()?;
                let end = self.last_consumed_span();
                Some(Expr::Ternary(juxc_ast::TernaryExpr {
                    condition: Box::new(condition),
                    then_branch: Box::new(then_branch),
                    else_branch: Box::new(else_branch),
                    span: span.join(end),
                }))
            }
            TokenKind::Kw(Keyword::Try) => {
                // Try-expression (§X.3.1) — only reached in genuine
                // expression positions (statement-position `try` is
                // claimed by `parse_stmt` first). `finally` is
                // rejected: the value form must produce a value on
                // every path, and a finally produces none (§X.3.3).
                let start = self.peek_span();
                self.advance(); // 'try'
                let body = self.parse_block();
                let mut catches = Vec::new();
                while self.at_kw(Keyword::Catch) {
                    let c_start = self.peek_span();
                    self.advance(); // 'catch'
                    self.expect(&TokenKind::LParen, "'(' to start catch parameter");
                    let ty = self.parse_type_ref()?;
                    let mut alt_tys = Vec::new();
                    while self.eat(&TokenKind::Pipe) {
                        alt_tys.push(self.parse_type_ref()?);
                    }
                    let name = self.parse_ident()?;
                    self.expect(&TokenKind::RParen, "')' to close catch parameter");
                    let c_body = self.parse_block();
                    let end = self.last_consumed_span();
                    catches.push(juxc_ast::CatchClause {
                        ty,
                        alt_tys,
                        name,
                        body: c_body,
                        span: c_start.join(end),
                    });
                }
                if catches.is_empty() {
                    self.diagnostics.push(
                        Diagnostic::error(
                            code::Code::E0200_UnexpectedToken,
                            "a try-expression needs at least one `catch` clause",
                        )
                        .with_span(start),
                    );
                }
                if self.at_kw(Keyword::Finally) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            code::Code::E0200_UnexpectedToken,
                            "a try-expression can't have `finally` -- there's no value it could produce; use the statement form",
                        )
                        .with_span(self.peek_span()),
                    );
                    self.advance();
                    let _ = self.parse_block();
                }
                let end = self.last_consumed_span();
                Some(Expr::TryExpr(Box::new(juxc_ast::TryStmt {
                    body,
                    catches,
                    finally: None,
                    span: start.join(end),
                })))
            }
            TokenKind::Kw(Keyword::Switch) => {
                // `switch (expr) { case PATTERN -> body; … }` per
                // §A.2.8. The same expression node serves the
                // expression form (`var y = switch (…) {…}`) and the
                // statement form (`switch (…) { … }`) — the latter
                // appears here too and is wrapped by `Stmt::Expr` in
                // statement-parsing position.
                self.parse_switch_expr().map(Expr::Switch)
            }
            TokenKind::Kw(Keyword::New) => {
                // Three `new …` forms per §A.2.9:
                //
                //   new T(args)       -- class instantiation
                //   new T[size]       -- fixed-size array, zero-initialized
                //   new T[]{a, b, c}  -- array literal, size inferred
                //
                // We discriminate on the token after the type: `(` for
                // a constructor call, `[` for an array form.
                let start = self.peek_span();
                self.advance(); // 'new'
                let element_name = self.parse_qualified_name();
                if element_name.segments.is_empty() {
                    return None;
                }
                // Optional explicit generic-args list — `new Box<int>(42)`.
                // Type position, so `<` is unambiguous. Wildcards
                // (`new Box<? extends T>()`) aren't legal in `new`
                // expressions; `parse_generic_args_concrete` flags
                // them as E0200 and drops them from the result.
                let generic_args = self.parse_generic_args_concrete();

                // Class-instantiation form — `new Foo(args)` or
                // `new Foo<T1,T2>(args)`. Optionally followed by an
                // anonymous-class body `{ method overrides }` per
                // spec §1379. Fields and constructors are rejected
                // inside the body; static members would shadow the
                // synthetic struct's namespace and are skipped.
                if self.at(&TokenKind::LParen) {
                    self.advance(); // '('
                    let (args, arg_names) = self.parse_arg_list();
                    let mut end = self.peek_span();
                    self.expect(&TokenKind::RParen, "')' to close constructor arguments");
                    let mut anonymous_body: Option<juxc_ast::AnonymousBody> = None;
                    if self.at(&TokenKind::LBrace) {
                        let mut methods: Vec<juxc_ast::FnDecl> = Vec::new();
                        let mut init_blocks: Vec<juxc_ast::Block> = Vec::new();
                        self.advance(); // '{'
                        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
                            // Bare `{ … }` at body level → instance
                            // initializer block. Java's only
                            // constructor hook for anonymous classes
                            // (the "double-brace initialization"
                            // pattern). We parse the block as
                            // statements and run them once when the
                            // synthetic instance is constructed.
                            if self.at(&TokenKind::LBrace) {
                                let block = self.parse_block();
                                init_blocks.push(block);
                                continue;
                            }
                            // Otherwise expect a method shape:
                            // `[annotations] [visibility] [modifiers]
                            //  return-type name(params) { body }`.
                            let anns = self.parse_annotations();
                            let vis = self.parse_visibility();
                            if let Some(method) = self.parse_fn_decl(anns, vis) {
                                methods.push(method);
                            } else {
                                // Recovery: skip to the next `;` or `}`
                                // so a malformed entry doesn't loop.
                                while !self.at(&TokenKind::Semicolon)
                                    && !self.at(&TokenKind::RBrace)
                                    && !self.at_eof()
                                {
                                    self.advance();
                                }
                                if self.at(&TokenKind::Semicolon) {
                                    self.advance();
                                }
                            }
                        }
                        end = self.peek_span();
                        self.expect(&TokenKind::RBrace, "'}' to close anonymous-class body");
                        anonymous_body = Some(juxc_ast::AnonymousBody {
                            init_blocks,
                            methods,
                        });
                    }
                    return Some(Expr::NewObject(NewObjectExpr {
                        class_name: element_name,
                        generic_args,
                        args,
                        arg_names,
                        anonymous_body,
                        eval_order: Vec::new(),
                        span: start.join(end),
                    }));
                }

                // Array forms — fall through to the `[ … ]` path.
                // `new T?[n]` allocates an array whose ELEMENTS may be
                // missing, which is how one is built: every slot starts empty.
                let elem_nullable = self.eat(&TokenKind::Question);
                // The element keeps its type arguments: `new Vec<int>[n]` is an
                // array of `Vec<int>`, not of a bare `Vec`.
                let element_type = TypeRef {
                    name: element_name.clone(),
                    generic_args: generic_args.iter().cloned().map(juxc_ast::GenericArg::Type).collect(),
                    nullable: elem_nullable,
                    array_shape: None,
                    fn_shape: None,
                    ptr_depth: 0,
                    span: element_name.span,
                };
                self.expect(&TokenKind::LBracket, "'[' after `new T`");

                // Discriminate between `new T[size]` (size expression
                // inside the brackets) and `new T[]{…}` (empty brackets
                // followed by an initializer block) by peeking past `[`.
                if self.eat(&TokenKind::RBracket) {
                    // `new T[]{a, b, c}` — initializer-list array literal.
                    // More `[]` pairs make it multi-dimensional
                    // (`new double[][] {{1.0, 0.0}, {0.0, 1.0}}`), where each
                    // element is an initializer of its own rather than an
                    // expression. Only the bare `{{…}, {…}}` form used to
                    // parse, so a matrix built in a `return` did not.
                    let mut dims = 1;
                    while self.at(&TokenKind::LBracket)
                        && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::RBracket))
                    {
                        self.advance();
                        self.advance();
                        dims += 1;
                    }
                    // The written type, brackets included, is what the
                    // initializer parser needs: it peels one dimension per
                    // level, so any depth works with no case of its own.
                    let mut array_ty = element_type.clone();
                    array_ty.array_shape = Some(juxc_ast::ArrayShape {
                        dims: vec![juxc_ast::ArrayDim::Dynamic; dims],
                        elem_nullable,
                    });
                    return self.parse_array_initializer_between(
                        &array_ty,
                        TokenKind::LBrace,
                        TokenKind::RBrace,
                    );
                }

                let size = self.parse_expr()?;
                self.expect(&TokenKind::RBracket, "']' to close `new T[size]`");
                // Additional `[size]` suffixes form a multi-dimensional
                // allocation (`new int[3][4]`): outermost-first, with the
                // first size in `size` and the rest in `inner_sizes`. A
                // trailing `[]` (empty) is NOT accepted after a sized
                // dimension here — `new T[3][]` would have no element
                // source, so the construction form requires a size on
                // every dimension.
                let mut inner_sizes: Vec<Box<Expr>> = Vec::new();
                while self.at(&TokenKind::LBracket) {
                    self.advance(); // '['
                    let inner = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket, "']' to close inner `new T[…][size]`");
                    inner_sizes.push(Box::new(inner));
                }
                let end = self.last_consumed_span();
                Some(Expr::NewArray(NewArrayExpr {
                    element_type,
                    size: Box::new(size),
                    inner_sizes,
                    span: start.join(end),
                }))
            }
            TokenKind::Kw(Keyword::Sizeof) => {
                // `sizeof '(' (type | expression) ')'` per §5.9.
                //
                // The operand is parsed as an expression for parser
                // simplicity. The type-vs-value disambiguation in
                // §5.9.3 is purely syntactic and applied at lowering
                // time — see `emit_sizeof` in the backend.
                let start = self.peek_span();
                self.advance(); // 'sizeof'
                self.expect(&TokenKind::LParen, "'(' after `sizeof`");
                let type_operand = self.try_sizeof_type_operand();
                let operand = match &type_operand {
                    Some(t) => Expr::Path(t.name.clone()),
                    None => self.parse_expr()?,
                };
                self.expect(&TokenKind::RParen, "')' to close `sizeof`");
                let end = self.last_consumed_span();
                Some(Expr::SizeOf(SizeOfExpr {
                    operand: Box::new(operand),
                    type_operand,
                    is_align: false,
                    span: start.join(end),
                }))
            }
            TokenKind::Kw(Keyword::Typeof) => {
                // `typeof '(' expression ')'` per §5.9.10 — a
                // compile-time STATIC-type-name query. The operand is
                // type-checked but never evaluated; lowering replaces
                // the whole form with a `String` literal of the Jux
                // type spelling.
                let start = self.peek_span();
                self.advance(); // 'typeof'
                self.expect(&TokenKind::LParen, "'(' after `typeof`");
                let operand = self.parse_expr()?;
                self.expect(&TokenKind::RParen, "')' to close `typeof`");
                let end = self.last_consumed_span();
                Some(Expr::TypeOf(Box::new(operand), start.join(end)))
            }
            TokenKind::LParen => {
                // `( expression )` — explicit grouping per §A.2.9.
                // The parser preserves grouping by *not* wrapping the
                // inner expression in any AST node; the parens only
                // affect the precedence of subsequent operators, which
                // is already captured by the tree shape we've built.
                // (If we ever need to round-trip source faithfully —
                // e.g. for `juxc fmt` — we'll add an `Expr::Paren`
                // wrapper here.)
                let start = self.peek_span();
                self.advance(); // '('
                let inner = self.parse_expr();
                // `(a, b, …)` — tuple literal (§5.3, 2+ elements;
                // a single parenthesized expression is plain
                // grouping). Trailing comma tolerated.
                if self.at(&TokenKind::Comma) {
                    let mut elems = vec![inner?];
                    while self.eat(&TokenKind::Comma) {
                        if self.at(&TokenKind::RParen) {
                            break;
                        }
                        elems.push(self.parse_expr()?);
                    }
                    let end = self.peek_span();
                    self.expect(&TokenKind::RParen, "')' to close tuple literal");
                    // `(e,)`: reserved (§A.4.1). One element is grouping, and
                    // the comma would otherwise be dropped without a word.
                    if elems.len() == 1 {
                        self.diagnostics.push(
                            Diagnostic::error(
                                code::Code::E0213_SingleElementTuple,
                                "single-element tuples are not in Jux v1: remove the trailing comma, or use a record",
                            )
                            .with_span(start.join(end)),
                        );
                        return elems.pop();
                    }
                    return Some(Expr::TupleLit(elems, start.join(end)));
                }
                self.expect(&TokenKind::RParen, "')' to close parenthesized expression");
                inner
            }
            // `regular = { 278, 355 };`, `return { 1, 2 };`, `f({ 1 })`: the
            // brace shorthand is an INITIALIZER, allowed only where a
            // variable or field is declared with its array type (JUX-LANG-V1
            // §5.5, Arrays). Say so, rather than "expected expression" followed by the
            // cascade of LEAKS L22.
            TokenKind::LBrace if self.at_anon_value() => self.parse_anon_value(None),
            TokenKind::LBrace => {
                self.diagnostics.push(
                    Diagnostic::error(
                        code::Code::E0200_UnexpectedToken,
                        "an array initializer `{ ... }` is only allowed where a variable or field is \
                         declared with its type (`int[] xs = { 1, 2 };`); anywhere else write the \
                         array with its type: `new int[] { 1, 2 }`",
                    )
                    .with_span(span),
                );
                None
            }
            _ => {
                self.diagnostics.push(
                    Diagnostic::error(code::Code::E0200_UnexpectedToken, "expected expression")
                        .with_span(span),
                );
                None
            }
        }
    }

    /// A `sizeof` operand that can only be a type (§5.9.4): `void`, or a type
    /// with generic arguments, an array shape or a `?` (`Vec<int>`, `int[]`,
    /// `String?`), none of which reads as an expression. Anything else is
    /// left to the expression parser, which the §5.9.3 rule disambiguates
    /// later. Speculative: on no match nothing is consumed and no diagnostic
    /// is left behind.
    fn try_sizeof_type_operand(&mut self) -> Option<juxc_ast::TypeRef> {
        if matches!(self.peek(), TokenKind::Kw(Keyword::Void))
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::RParen))
        {
            let span = self.peek_span();
            self.advance();
            return Some(juxc_ast::TypeRef {
                name: juxc_ast::QualifiedName {
                    segments: vec![juxc_ast::Ident { text: "void".into(), span }],
                    span,
                },
                generic_args: Vec::new(),
                nullable: false,
                array_shape: None,
                fn_shape: None,
                ptr_depth: 0,
                span,
            });
        }
        if !matches!(self.peek(), TokenKind::Ident(_)) {
            return None;
        }
        let before = self.pos;
        let diagnostics_before = self.diagnostics.len();
        let pending_before = self.pending_gt;
        if let Some(t) = self.parse_type_ref() {
            let only_a_type = !t.generic_args.is_empty() || t.array_shape.is_some() || t.nullable;
            if only_a_type && self.at(&TokenKind::RParen) {
                return Some(t);
            }
        }
        self.pos = before;
        self.diagnostics.truncate(diagnostics_before);
        self.pending_gt = pending_before;
        None
    }

    /// Per §A.2.9 `arg-list = argument ( ',' argument )*`, where
    /// `argument = expression | identifier ':' expression | 'out' expr |
    /// 'move' expr`. Positional and named (`port: 443`) arguments are
    /// supported; `out` / `move` arrive later. Returns the argument
    /// expressions plus a parallel label vector (`None` = positional).
    pub(crate) fn parse_arg_list(&mut self) -> (Vec<Expr>, Vec<Option<Ident>>) {
        let mut args = Vec::new();
        let mut names: Vec<Option<Ident>> = Vec::new();
        if self.at(&TokenKind::RParen) {
            return (args, names);
        }
        loop {
            // Named argument — `identifier ':' expression`. The two-token
            // lookahead keeps every expression that merely STARTS with an
            // identifier (calls, field chains, comparisons ...) on the
            // positional path; only `name ':'` flips to named. (`::` is a
            // distinct ColonColon token, so method refs can't misfire.)
            if matches!(self.peek(), TokenKind::Ident(_))
                && matches!(
                    self.tokens.get(self.pos + 1).map(|t| &t.kind),
                    Some(TokenKind::Colon)
                )
            {
                names.push(self.parse_ident());
                self.advance(); // ':'
            } else {
                names.push(None);
            }
            // `out <place>` argument (§M.4): the contextual `out` keyword before
            // an assignable place. Lowers to `&mut <place>`. The place is parsed
            // at postfix level (variable / field / index), so `out a = b` is a
            // parse error rather than a silent mis-parse. `out` is the keyword
            // only when followed by something that can start a place — a bare
            // arg literally named/spelled `out` (`out,` / `out)`) stays an Ident.
            let is_out_arg = matches!(self.peek(), TokenKind::Ident(s) if s == "out")
                && matches!(
                    self.tokens.get(self.pos + 1).map(|t| &t.kind),
                    Some(TokenKind::Ident(_)) | Some(TokenKind::Kw(Keyword::This))
                );
            let arg = if is_out_arg {
                let s = self.peek_span();
                self.advance(); // `out`
                let Some(place) = self.parse_postfix() else { break };
                Expr::Out(Box::new(place), s.join(self.last_consumed_span()))
            } else {
                let Some(a) = self.parse_expr() else { break };
                a
            };
            args.push(arg);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        // Keep the vectors parallel if the last expression failed to parse.
        names.truncate(args.len());
        (args, names)
    }

    // ------------------------------------------------------------------
    // Lambdas (§A.2.9)
    // ------------------------------------------------------------------

    /// Lookahead — true iff the cursor sits at the start of a
    /// lambda. We accept four shapes:
    ///
    /// - `identifier '->' …`           — single-param, untyped
    /// - `'async' identifier '->' …`   — same with async marker
    /// - `'(' lambda-params? ')' '->' …`
    /// - `'async' '(' lambda-params? ')' '->' …`
    ///
    /// The paren-form scan skips past a balanced `(...)` and then
    /// peeks for `->`. We don't try to peek INTO the params for a
    /// syntactic guarantee — the actual lambda parser is the
    /// authority. The lookahead just decides which top-level
    /// branch fires.
    fn looks_like_lambda_head(&self) -> bool {
        let mut i = self.pos;
        if matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Kw(Keyword::Async))) {
            i += 1;
        }
        match self.tokens.get(i).map(|t| &t.kind) {
            Some(TokenKind::Ident(_)) => {
                matches!(self.tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::Arrow))
                    && self.switch_arm_arrow != Some(i + 1)
            }
            Some(TokenKind::LParen) => {
                // Walk to matched RParen, then check for `->`.
                let mut depth = 1usize;
                let mut j = i + 1;
                while depth > 0 {
                    match self.tokens.get(j).map(|t| &t.kind) {
                        Some(TokenKind::LParen) => depth += 1,
                        Some(TokenKind::RParen) => depth -= 1,
                        Some(TokenKind::Eof) | None => return false,
                        _ => {}
                    }
                    j += 1;
                }
                matches!(self.tokens.get(j).map(|t| &t.kind), Some(TokenKind::Arrow))
                    && self.switch_arm_arrow != Some(j)
            }
            _ => false,
        }
    }

    /// Whether the lambda parameter at the cursor starts with a type: a type
    /// SHAPE (a name, qualified or not, then optional `<...>`, `[]` / `[N]`
    /// dimensions and `?`) followed by the parameter's name. `app.model.Circle
    /// c`, `Vec<int> xs` and `int[] a` are typed; a lone `x` is not.
    fn lambda_param_is_typed(&self) -> bool {
        let kind = |j: usize| self.tokens.get(j).map(|t| &t.kind);
        let mut j = self.pos;
        if !matches!(kind(j), Some(TokenKind::Ident(_))) {
            return false;
        }
        j += 1;
        while matches!(kind(j), Some(TokenKind::Dot)) && matches!(kind(j + 1), Some(TokenKind::Ident(_))) {
            j += 2;
        }
        if matches!(kind(j), Some(TokenKind::Lt)) {
            let mut depth = 0i32;
            loop {
                match kind(j) {
                    Some(TokenKind::Lt) => depth += 1,
                    Some(TokenKind::Gt) => depth -= 1,
                    Some(TokenKind::GtGt) => depth -= 2,
                    Some(TokenKind::Eof) | None | Some(TokenKind::RParen) | Some(TokenKind::Arrow) => {
                        return false
                    }
                    _ => {}
                }
                j += 1;
                if depth <= 0 {
                    break;
                }
            }
        }
        loop {
            match kind(j) {
                Some(TokenKind::Question) => j += 1,
                Some(TokenKind::LBracket) => {
                    while !matches!(kind(j), Some(TokenKind::RBracket) | Some(TokenKind::Eof) | None) {
                        j += 1;
                    }
                    j += 1;
                }
                _ => break,
            }
        }
        matches!(kind(j), Some(TokenKind::Ident(_)))
    }

    /// Parse a lambda assuming the lookahead has confirmed it.
    /// Handles both `x -> …` and `(args) -> …` forms; consumes the
    /// optional `async` prefix.
    fn parse_lambda(&mut self) -> Option<Expr> {
        let start = self.peek_span();
        let is_async = self.eat_kw(Keyword::Async);
        let params = if self.eat(&TokenKind::LParen) {
            let mut out = Vec::new();
            if !self.at(&TokenKind::RParen) {
                loop {
                    // An annotation on a lambda parameter (A.3.1): §A.2.9
                    // spells `lambda-param = type? identifier`, because a
                    // lambda has no declaration a framework could look up.
                    // Read the annotations past and say so once, so the
                    // parameter itself still parses and the lambda survives;
                    // stopping at the `@` cascaded into five unrelated errors.
                    if self.at(&TokenKind::At) {
                        let a_start = self.peek_span();
                        let annotations = self.parse_annotations();
                        if !annotations.is_empty() {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    code::Code::E0470_AnnotationTargetMismatch,
                                    "a lambda parameter takes no annotation (A.3.1)",
                                )
                                .with_span(a_start.join(self.last_consumed_span()))
                                .with_help(
                                    "annotate the parameter of a named function or method \
                                     instead, and pass that function where the lambda went",
                                ),
                            );
                        }
                    }
                    let p_start = self.peek_span();
                    // Optional type prefix. We look two tokens
                    // ahead: `ident ident` (or `ident ('<' or '[')
                    // ... ident`) means typed; lone `ident` is
                    // untyped. The simplest heuristic that's
                    // robust enough for Phase 1: try `parse_type_ref`
                    // and rewind if there isn't a following
                    // identifier. Since rewinding the parser is
                    // fiddly here, peek instead.
                    let typed = self.lambda_param_is_typed();
                    let ty = if typed { self.parse_type_ref() } else { None };
                    let name = self.parse_ident()?;
                    let p_end = self.last_consumed_span();
                    out.push(juxc_ast::LambdaParam {
                        ty,
                        name,
                        span: p_start.join(p_end),
                    });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect(&TokenKind::RParen, "')' to close lambda parameters");
            out
        } else {
            // Single-param untyped form.
            let p_start = self.peek_span();
            let name = self.parse_ident()?;
            let p_end = self.last_consumed_span();
            vec![juxc_ast::LambdaParam { ty: None, name, span: p_start.join(p_end) }]
        };
        self.expect(&TokenKind::Arrow, "'->' in lambda");
        let body = if self.at(&TokenKind::LBrace) {
            juxc_ast::LambdaBody::Block(Box::new(self.parse_block()))
        } else {
            juxc_ast::LambdaBody::Expr(Box::new(self.parse_expr()?))
        };
        let end = self.last_consumed_span();
        Some(Expr::Lambda(juxc_ast::LambdaExpr {
            is_async,
            params,
            body,
            span: start.join(end),
        }))
    }
}

/// Best-effort span of an [`Expr`]. Returns `Span::DUMMY` for literals
/// because the AST's `Literal` variants don't carry their own spans yet.
/// (Refactoring `Expr` to carry a uniform `span` field is a TODO; for
/// now this is fine because literals aren't valid call callees — the
/// only place we use this — in well-formed code.)
pub(crate) fn expr_span(e: &Expr) -> Span {
    match e {
        Expr::Literal(_) => Span::DUMMY,
        Expr::TupleLit(_, s) => *s,
        Expr::TryExpr(t) => t.span,
        Expr::ErrorProp(_, s) => *s,
        Expr::Out(_, s) => *s,
        Expr::TypeOf(_, s) => *s,
        Expr::Path(qn) => qn.span,
        Expr::Call(c) => c.span,
        Expr::Binary(b) => b.span,
        Expr::Unary(u) => u.span,
        Expr::Range(r) => r.span,
        Expr::Cast(c) => c.span,
        Expr::TypeTest(t) => t.span,
        Expr::SizeOf(s) => s.span,
        Expr::NewArray(n) => n.span,
        Expr::NewArrayLit(n) => n.span,
        Expr::Index(i) => i.span,
        Expr::Field(f) => f.span,
        Expr::InterpString(s) => s.span,
        Expr::This(s) => *s,
        Expr::Super(s) => *s,
        Expr::NewObject(n) => n.span,
        Expr::Switch(s) => s.span,
        Expr::Lambda(l) => l.span,
        Expr::Elvis(e) => e.span,
        Expr::MethodRef(m) => m.span,
        Expr::Ternary(t) => t.span,
        Expr::Await(_, s) => *s,
        Expr::NotNullAssert(_, s) => *s,
        Expr::Throw(_, s) => *s,
        Expr::IncDec(i) => i.span,
    }
}

/// Wrap two operands and a [`BinaryOp`] into an `Expr::Binary` spanning
/// `span`, the tokens from the left operand's first to the right operand's
/// last.
///
/// The span is taken from the tokens, not joined from the operands, because a
/// literal operand has no span of its own: `k / 2` and `k / 2 * 1.0` both
/// joined to the same range, collided in the span-keyed `expr_types`, and the
/// `double` product read back as the `int` quotient (it printed `2`).
pub(crate) fn make_binary(op: BinaryOp, left: Expr, right: Expr, span: Span) -> Expr {
    Expr::Binary(BinaryExpr {
        op,
        left: Box::new(left),
        right: Box::new(right),
        span,
    })
}

/// True when `name` is one of Jux's blessed primitive type names per
/// `JUX-LANG-V1.md` §5 — the set that the C-style cast lookahead
/// can recognize without help from name resolution. Covers both the
/// Java-family names (`int`, `long`, `String`, …) and the
/// width-explicit synonyms (`i32`, `u64`, `f64`, …). Reserved words
/// `void` and `Self` are NOT in this set: they aren't legal cast
/// targets in the first place.
pub(crate) fn is_known_primitive_type_name(name: &str) -> bool {
    // Single source of truth lives in `juxc-lex` so the compiler's cast
    // lookahead and the IntelliJ plugin's primitive set can't drift apart.
    juxc_lex::PRIMITIVE_TYPE_NAMES.contains(&name)
}
