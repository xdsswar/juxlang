//! Anonymous inline structures in the parser (`juxc_ast::anon`).
//!
//! - Type position: `{ int x, String name }`, with the usual `?`, `[]` and
//!   `*` suffixes. Becomes a reference to the generated struct.
//! - Value, full form: `{ int x = 1, var name = "a", bool on }`. Becomes
//!   `new <S>(x: 1, name: "a")`; `on` takes its type's default through the
//!   generated constructor.
//! - Value, contextual form: `{ x: 1, name: "a" }`. Becomes a `new` of the
//!   type the context expects: here when a typed local declares it, else a
//!   placeholder the driver resolves (`juxc_ast::anon::CONTEXTUAL`).
//!
//! A `{` that is none of these keeps its old meaning (a block in statement
//! position, an array initializer after an array type).

use juxc_ast::{anon, ArrayDim, ArrayShape, Expr, Ident, Literal, TypeRef};
use juxc_diagnostics::{code, Diagnostic};
use juxc_lex::{Keyword, TokenKind};
use juxc_source::Span;

use crate::Parser;

impl Parser<'_> {
    fn kind_at(&self, i: usize) -> Option<&TokenKind> {
        self.tokens.get(i).map(|t| &t.kind)
    }

    /// Run `f` as lookahead: whatever it reads and reports is undone.
    fn lookahead<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let (pos, gt, diags, anon_len) = (self.pos, self.pending_gt, self.diagnostics.len(), self.anon_decls.len());
        let out = f(self);
        self.pos = pos;
        self.pending_gt = gt;
        self.diagnostics.truncate(diags);
        self.anon_decls.truncate(anon_len);
        self.anon_names.retain(|n| self.anon_decls.iter().any(|d| &d.name.text == n));
        out
    }

    /// `{ Type name` then `,`, `=` or `}`: the start of an anonymous struct
    /// (a type, or a value in full form). Lookahead only.
    fn at_typed_field_list(&mut self) -> bool {
        if !self.at(&TokenKind::LBrace) {
            return false;
        }
        self.lookahead(|p| {
            p.advance();
            p.parse_type_ref()?;
            if !matches!(p.peek(), TokenKind::Ident(_)) {
                return None;
            }
            p.advance();
            matches!(p.peek(), TokenKind::Comma | TokenKind::Eq | TokenKind::RBrace).then_some(())
        })
        .is_some()
    }

    /// At an anonymous struct value: `{ name:`, `{ var name`, `{ Type name`.
    pub(crate) fn at_anon_value(&mut self) -> bool {
        if !self.at(&TokenKind::LBrace) {
            return false;
        }
        let (a, b) = (self.kind_at(self.pos + 1), self.kind_at(self.pos + 2));
        if matches!(a, Some(TokenKind::Ident(_))) && matches!(b, Some(TokenKind::Colon)) {
            return true;
        }
        if matches!(a, Some(TokenKind::Kw(Keyword::Var))) {
            return true;
        }
        self.at_typed_field_list()
    }

    /// At `{ Type name, ... } local` in statement position: a local whose
    /// type is an anonymous struct. Lookahead only.
    pub(crate) fn at_anon_typed_local(&mut self) -> bool {
        if !self.at(&TokenKind::LBrace) {
            return false;
        }
        self.lookahead(|p| {
            p.parse_type_ref()?;
            if !matches!(p.peek(), TokenKind::Ident(_)) {
                return None;
            }
            p.advance();
            matches!(p.peek(), TokenKind::Semicolon | TokenKind::Eq | TokenKind::Comma).then_some(())
        })
        .is_some()
    }

    fn anon_error(&mut self, span: Span, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic::error(code::Code::E0205_AnonymousStruct, msg).with_span(span));
    }

    /// The generated struct for these fields, declared once per file (the
    /// driver keeps one per program). `None` after reporting why not.
    fn anon_struct(&mut self, fields: Vec<(Ident, TypeRef)>, span: Span) -> Option<String> {
        if fields.is_empty() {
            self.anon_error(span, "an anonymous struct needs at least one field -- `{}` is an empty block");
            return None;
        }
        for (i, (f, _)) in fields.iter().enumerate() {
            if fields[..i].iter().any(|(g, _)| g.text == f.text) {
                self.anon_error(f.span, format!("duplicate field `{}` in an anonymous struct", f.text));
                return None;
            }
        }
        let shape: Vec<(&str, &TypeRef)> = fields.iter().map(|(n, t)| (n.text.as_str(), t)).collect();
        let name = match anon::name_of(&shape) {
            Ok(n) => n,
            Err(what) => {
                self.anon_error(span, format!("an anonymous struct field cannot have {what} as its type yet"));
                return None;
            }
        };
        if !self.anon_names.contains(&name) {
            self.anon_names.insert(name.clone());
            self.anon_decls.push(anon::declaration(&name, &fields, span));
        }
        Some(name)
    }

    /// `{ Type name, ... }` in a type position, with its suffixes.
    pub(crate) fn parse_anon_type(&mut self) -> Option<TypeRef> {
        let start = self.peek_span();
        self.expect(&TokenKind::LBrace, "'{' to open an anonymous struct type");
        let mut fields = Vec::new();
        while !self.at(&TokenKind::RBrace) {
            let ty = self.parse_type_ref()?;
            let name = self.expect_ident("a field name")?;
            if self.at(&TokenKind::Eq) {
                self.anon_error(
                    self.peek_span(),
                    "a field of an anonymous struct type has no initial value -- give the value where the struct is built",
                );
                return None;
            }
            fields.push((name, ty));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RBrace, "'}' to close an anonymous struct type");
        let span = start.join(self.last_consumed_span());
        let name = self.anon_struct(fields, span)?;
        let mut t = anon::named_type(&name, span);
        // The same suffixes any type takes.
        let mut dims = Vec::new();
        let mut elem_nullable = false;
        loop {
            if self.eat(&TokenKind::Question) {
                if dims.is_empty() {
                    elem_nullable = true;
                } else {
                    t.nullable = true;
                }
                continue;
            }
            if self.eat(&TokenKind::LBracket) {
                let dim = if self.eat(&TokenKind::RBracket) {
                    ArrayDim::Dynamic
                } else {
                    let size = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket, "']' to close array size");
                    ArrayDim::Fixed(Box::new(size))
                };
                dims.push(dim);
                continue;
            }
            break;
        }
        if dims.is_empty() {
            t.nullable |= elem_nullable;
        } else {
            t.array_shape = Some(ArrayShape { dims, elem_nullable });
        }
        while self.eat(&TokenKind::Star) {
            t.ptr_depth = t.ptr_depth.saturating_add(1);
        }
        t.span = start.join(self.last_consumed_span());
        Some(t)
    }

    /// An anonymous struct value. `expected` is the type a typed local
    /// declares, which a contextual `{ x: 1 }` takes.
    pub(crate) fn parse_anon_value(&mut self, expected: Option<&TypeRef>) -> Option<Expr> {
        let pos = self.pos;
        if let Some(e) = self.parse_anon_value_inner(expected) {
            return Some(e);
        }
        // Reported already: step over the whole value, so what follows it
        // parses as written, and stand a `false` in for it. A file with a
        // syntax error is not checked, so the stand-in is never seen.
        self.pos = pos;
        self.skip_balanced_braces();
        Some(Expr::Literal(Literal::Bool(false)))
    }

    fn parse_anon_value_inner(&mut self, expected: Option<&TypeRef>) -> Option<Expr> {
        let start = self.peek_span();
        let contextual = matches!(self.kind_at(self.pos + 1), Some(TokenKind::Ident(_)))
            && matches!(self.kind_at(self.pos + 2), Some(TokenKind::Colon));
        self.expect(&TokenKind::LBrace, "'{'");
        if contextual {
            let (mut args, mut names): (Vec<Expr>, Vec<Option<Ident>>) = (Vec::new(), Vec::new());
            while !self.at(&TokenKind::RBrace) {
                let name = self.expect_ident("a field name")?;
                self.expect(&TokenKind::Colon, "':' after the field name");
                let value = self.parse_expr()?;
                if names.iter().flatten().any(|n: &Ident| n.text == name.text) {
                    self.anon_error(name.span, format!("field `{}` is given twice", name.text));
                }
                names.push(Some(name));
                args.push(value);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RBrace, "'}' to close the struct value");
            let span = start.join(self.last_consumed_span());
            let mut e = anon::new_object(anon::CONTEXTUAL, args, names, span);
            if let (Some(t), Expr::NewObject(n)) = (expected, &mut e) {
                if t.array_shape.is_none() && t.fn_shape.is_none() && t.ptr_depth == 0 {
                    n.class_name = t.name.clone();
                    n.generic_args = t.generic_args.iter().filter_map(|g| match g {
                        juxc_ast::GenericArg::Type(t) => Some(t.clone()),
                        _ => None,
                    }).collect();
                }
            }
            return Some(e);
        }
        // Full form: every field declares its type, or `var` with a value.
        let mut fields: Vec<(Ident, TypeRef)> = Vec::new();
        let (mut args, mut names): (Vec<Expr>, Vec<Option<Ident>>) = (Vec::new(), Vec::new());
        while !self.at(&TokenKind::RBrace) {
            let (name, ty, init) = if self.at_kw(Keyword::Var) {
                self.advance();
                let name = self.expect_ident("a field name")?;
                if !self.eat(&TokenKind::Eq) {
                    self.anon_error(name.span, format!("`var {}` needs a value to take its type from", name.text));
                    return None;
                }
                let value = self.parse_expr()?;
                let Some(ty) = literal_type(&value) else {
                    self.anon_error(
                        value.span(),
                        format!("the type of `{}` cannot be read from this value -- write the field's type", name.text),
                    );
                    return None;
                };
                (name, ty, Some(value))
            } else {
                let ty = self.parse_type_ref()?;
                let name = self.expect_ident("a field name")?;
                let init = if self.eat(&TokenKind::Eq) { Some(self.parse_expr()?) } else { None };
                (name, ty, init)
            };
            match init {
                Some(v) => {
                    names.push(Some(name.clone()));
                    args.push(v);
                }
                None if anon::default_value(&ty, name.span).is_none() => {
                    self.anon_error(
                        name.span,
                        format!("field `{}` needs a value: its type has no default", name.text),
                    );
                    return None;
                }
                None => {}
            }
            fields.push((name, ty));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RBrace, "'}' to close the anonymous struct");
        let span = start.join(self.last_consumed_span());
        let name = self.anon_struct(fields, span)?;
        Some(anon::new_object(&name, args, names, span))
    }

    fn expect_ident(&mut self, what: &str) -> Option<Ident> {
        match self.peek().clone() {
            TokenKind::Ident(text) => {
                let span = self.peek_span();
                self.advance();
                Some(Ident { text: text.to_string(), span })
            }
            _ => {
                self.expect(&TokenKind::Ident(String::new()), what);
                None
            }
        }
    }
}

/// The type a `var` field takes from its value, when the value alone says
/// it: a literal, a `new`, a cast, another anonymous struct.
fn literal_type(e: &Expr) -> Option<TypeRef> {
    let span = e.span();
    let named = |n: &str| Some(anon::named_type(n, span));
    match e {
        Expr::Literal(Literal::Int(i)) => named(match i.kind {
            None => "int",
            Some(juxc_ast::IntKind::Byte) => "byte",
            Some(juxc_ast::IntKind::UByte) => "ubyte",
            Some(juxc_ast::IntKind::Short) => "short",
            Some(juxc_ast::IntKind::UShort) => "ushort",
            Some(juxc_ast::IntKind::UInt) => "uint",
            Some(juxc_ast::IntKind::Long) => "long",
            Some(juxc_ast::IntKind::ULong) => "ulong",
        }),
        Expr::Literal(Literal::Float(f)) => named(if f.kind.is_some() { "float" } else { "double" }),
        Expr::Literal(Literal::String(_)) | Expr::InterpString(_) => named("String"),
        Expr::Literal(Literal::Bool(_)) => named("bool"),
        Expr::Literal(Literal::Char(_)) => named("char"),
        Expr::NewObject(n) if n.class_name.segments.first().map(|s| s.text.as_str()) != Some(anon::CONTEXTUAL) => {
            let mut t = anon::named_type("", span);
            t.name = n.class_name.clone();
            t.generic_args = n.generic_args.iter().cloned().map(juxc_ast::GenericArg::Type).collect();
            Some(t)
        }
        Expr::Cast(c) => Some(c.ty.clone()),
        Expr::Unary(u) if matches!(u.op, juxc_ast::UnaryOp::Neg) => literal_type(&u.operand),
        _ => None,
    }
}
