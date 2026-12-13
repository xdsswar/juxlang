//! Anonymous inline structures (`Architecture/JUX-ANONYMOUS-STRUCTS.md`):
//! `{ int x, int y }` in a type position, `{ int x = 1, var y = "a" }` and
//! the contextual `{ x: 1, y: 2 }` as values.
//!
//! An anonymous struct is an ordinary struct the compiler declares itself.
//! Its name **encodes its shape** (field names and field types, in order),
//! so two anonymous structs with the same shape are the same type wherever
//! they are written, and different shapes never share a name: identity is
//! structural without any table to keep in sync. The encoding is
//! injective and reversible ([`decode`]), so diagnostics show
//! `{ int x, int y }` rather than the generated name.
//!
//! The generated struct has every field public and one constructor taking
//! every field as a parameter defaulted to its type's default value, so
//! `{ int x = 1, int y }` is `new <S>(x: 1)` and `{ y: 2, x: 1 }` is
//! `new <S>(y: 2, x: 1)`: the existing named-argument and default-filling
//! pass does the rest. Nothing downstream knows anonymous structs exist.
//!
//! **Encoding.** `__JuxAnon` then, per field, `_F` <name> `_T` <type>.
//! Inside names an underscore is written `_U`. A type is its dotted name
//! (`_D` between segments), generic arguments `_L` a `_C` b `_G`, then for
//! an array `_E` (nullable elements) and one `_A` (dynamic) or `_K<n>`
//! (fixed) per dimension, `_N` when nullable, one `_P` per pointer level.

use crate::{
    ArrayDim, Block, ClassDecl, ConstructorDecl, Expr, FieldDecl, FieldExpr, FloatKind, FloatLit, GenericArg, Ident,
    IntLit, IntRadix, Literal, NewObjectExpr, Param, QualifiedName, Stmt, TypeRef, Visibility,
};
use juxc_source::Span;

/// The prefix of every anonymous struct's generated name.
pub const PREFIX: &str = "__JuxAnon";

/// The placeholder type of a contextual literal `{ x: 1, y: 2 }` until the
/// driver gives it the type its context expects.
/// The package every anonymous struct of a program is declared in, once
/// per shape, so the same shape is one type in every package. A file that
/// uses one imports `jux.anon.*`.
pub const PACKAGE: &str = "jux.anon";

/// Where the generated unit of [`PACKAGE`] says it comes from.
pub const SOURCE_PATH: &str = "jux.anon/Anon.jux";

pub const CONTEXTUAL: &str = "__JuxAnonContextual";

/// True for a generated anonymous struct name.
pub fn is_anon(name: &str) -> bool {
    name.starts_with(PREFIX) && name != CONTEXTUAL
}

fn esc(out: &mut String, ident: &str) {
    for c in ident.chars() {
        if c == '_' {
            out.push_str("_U");
        } else {
            out.push(c);
        }
    }
}

fn encode_type(out: &mut String, t: &TypeRef) -> Result<(), &'static str> {
    if t.fn_shape.is_some() {
        return Err("function types");
    }
    for (i, seg) in t.name.segments.iter().enumerate() {
        if i > 0 {
            out.push_str("_D");
        }
        esc(out, &seg.text);
    }
    if !t.generic_args.is_empty() {
        out.push_str("_L");
        for (i, g) in t.generic_args.iter().enumerate() {
            if i > 0 {
                out.push_str("_C");
            }
            match g {
                GenericArg::Type(t) => encode_type(out, t)?,
                GenericArg::Wildcard(_) => return Err("wildcard type arguments"),
            }
        }
        out.push_str("_G");
    }
    if let Some(shape) = &t.array_shape {
        if shape.elem_nullable {
            out.push_str("_E");
        }
        for d in &shape.dims {
            match d {
                ArrayDim::Dynamic => out.push_str("_A"),
                ArrayDim::Fixed(e) => match &**e {
                    Expr::Literal(Literal::Int(i)) if i.value >= 0 => {
                        out.push_str("_K");
                        out.push_str(&i.value.to_string());
                    }
                    _ => return Err("array sizes that are not a number"),
                },
            }
        }
    }
    if t.nullable {
        out.push_str("_N");
    }
    for _ in 0..t.ptr_depth {
        out.push_str("_P");
    }
    Ok(())
}

/// The generated name of the anonymous struct with these fields, or what
/// field type cannot be part of one.
pub fn name_of(fields: &[(&str, &TypeRef)]) -> Result<String, &'static str> {
    let mut out = String::from(PREFIX);
    for (name, ty) in fields {
        out.push_str("_F");
        esc(&mut out, name);
        out.push_str("_T");
        encode_type(&mut out, ty)?;
    }
    Ok(out)
}

/// Reads an encoded name back.
struct Dec<'a> {
    s: &'a [u8],
    at: usize,
}

impl Dec<'_> {
    fn peek_tag(&self) -> Option<u8> {
        (self.s.get(self.at) == Some(&b'_')).then(|| self.s.get(self.at + 1).copied()).flatten()
    }

    /// An identifier up to the next tag other than `_U`.
    fn ident(&mut self) -> String {
        let mut out = String::new();
        while let Some(&c) = self.s.get(self.at) {
            if c == b'_' {
                if self.peek_tag() == Some(b'U') {
                    out.push('_');
                    self.at += 2;
                    continue;
                }
                break;
            }
            out.push(c as char);
            self.at += 1;
        }
        out
    }

    fn ty(&mut self) -> Option<String> {
        let mut name = self.ident();
        while self.peek_tag() == Some(b'D') {
            self.at += 2;
            name.push('.');
            name.push_str(&self.ident());
        }
        let mut out = match decode(&name) {
            Some(shape) => shape,
            None => name,
        };
        if self.peek_tag() == Some(b'L') {
            self.at += 2;
            let mut args = vec![self.ty()?];
            while self.peek_tag() == Some(b'C') {
                self.at += 2;
                args.push(self.ty()?);
            }
            if self.peek_tag() != Some(b'G') {
                return None;
            }
            self.at += 2;
            out = format!("{out}<{}>", args.join(", "));
        }
        if self.peek_tag() == Some(b'E') {
            self.at += 2;
            out.push('?');
        }
        loop {
            match self.peek_tag() {
                Some(b'A') => {
                    self.at += 2;
                    out.push_str("[]");
                }
                Some(b'K') => {
                    self.at += 2;
                    let start = self.at;
                    while self.s.get(self.at).is_some_and(u8::is_ascii_digit) {
                        self.at += 1;
                    }
                    out.push_str(&format!("[{}]", std::str::from_utf8(&self.s[start..self.at]).ok()?));
                }
                _ => break,
            }
        }
        if self.peek_tag() == Some(b'N') {
            self.at += 2;
            out.push('?');
        }
        while self.peek_tag() == Some(b'P') {
            self.at += 2;
            out.push('*');
        }
        Some(out)
    }
}

/// `{ int x, int y }` for a generated name; `None` for any other name.
pub fn decode(name: &str) -> Option<String> {
    if !is_anon(name) {
        return None;
    }
    let mut d = Dec { s: name.as_bytes(), at: PREFIX.len() };
    let mut fields = Vec::new();
    while d.at < d.s.len() {
        if d.peek_tag() != Some(b'F') {
            return None;
        }
        d.at += 2;
        let fname = d.ident();
        if d.peek_tag() != Some(b'T') {
            return None;
        }
        d.at += 2;
        let ty = d.ty()?;
        fields.push(format!("{ty} {fname}"));
    }
    Some(format!("{{ {} }}", fields.join(", ")))
}

/// Every generated name in `text` replaced by the shape it stands for, for
/// messages written to the programmer.
pub fn humanize(text: &str) -> String {
    if !text.contains(PREFIX) {
        return text.to_string();
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(PREFIX) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(tail.len());
        let name = &tail[..end];
        out.push_str(&decode(name).unwrap_or_else(|| name.to_string()));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn ident(text: &str, span: Span) -> Ident {
    Ident { text: text.to_string(), span }
}

/// A type named `name`.
pub fn named_type(name: &str, span: Span) -> TypeRef {
    TypeRef {
        name: QualifiedName { segments: vec![ident(name, span)], span },
        generic_args: Vec::new(),
        nullable: false,
        array_shape: None,
        fn_shape: None,
        ptr_depth: 0,
        span,
    }
}

const INTEGERS: &[&str] = &[
    "byte", "ubyte", "short", "ushort", "int", "uint", "long", "ulong", "i8", "u8", "i16", "u16", "i32", "u32", "i64",
    "u64",
];

/// The value a field of type `t` holds when nothing initializes it, if the
/// type has one: zero, `false`, `'\0'`, the empty string, `null` for a
/// nullable type, field-wise defaults for another anonymous struct.
pub fn default_value(t: &TypeRef, span: Span) -> Option<Expr> {
    if t.nullable {
        return Some(Expr::Literal(Literal::Null));
    }
    if t.array_shape.is_some() || t.fn_shape.is_some() || t.ptr_depth > 0 || !t.generic_args.is_empty() {
        return None;
    }
    if t.name.segments.len() != 1 {
        return None;
    }
    let name = t.name.segments[0].text.as_str();
    Some(match name {
        n if INTEGERS.contains(&n) => {
            Expr::Literal(Literal::Int(IntLit { value: 0, kind: None, radix: IntRadix::Decimal, digit_width: 1 }))
        }
        "float" | "f32" => Expr::Literal(Literal::Float(FloatLit { value: 0.0, kind: Some(FloatKind::Float) })),
        "double" | "f64" => Expr::Literal(Literal::Float(FloatLit { value: 0.0, kind: None })),
        "bool" | "boolean" => Expr::Literal(Literal::Bool(false)),
        "char" => Expr::Literal(Literal::Char('\0')),
        "String" => Expr::Literal(Literal::String(String::new())),
        n if is_anon(n) => new_object(n, Vec::new(), Vec::new(), span),
        _ => return None,
    })
}

/// `new <name>(args)` with the given argument labels.
pub fn new_object(name: &str, args: Vec<Expr>, arg_names: Vec<Option<Ident>>, span: Span) -> Expr {
    Expr::NewObject(NewObjectExpr {
        class_name: QualifiedName { segments: vec![ident(name, span)], span },
        generic_args: Vec::new(),
        args,
        arg_names,
        anonymous_body: None,
        eval_order: Vec::new(),
        span,
    })
}

/// The struct an anonymous struct type stands for.
pub fn declaration(name: &str, fields: &[(Ident, TypeRef)], span: Span) -> ClassDecl {
    let field_decls = fields
        .iter()
        .map(|(n, t)| FieldDecl {
            annotations: Vec::new(),
            visibility: Visibility::Public,
            is_static: false,
            is_final: false,
            final_kw: Default::default(),
            final_span: None,
            is_weak: false,
            is_ref: false,
            ty: Some(t.clone()),
            name: n.clone(),
            default: None,
            origin_property: None,
            span,
        })
        .collect();
    // Fields whose type has no default come first: a defaulted parameter
    // is last in Jux, and every value of an anonymous struct passes its
    // fields by name, so the order is never seen.
    let mut ordered: Vec<&(Ident, TypeRef)> = fields.iter().collect();
    ordered.sort_by_key(|(_, t)| default_value(t, Span::DUMMY).is_some());
    let params = ordered
        .into_iter()
        .map(|(n, t)| Param {
            annotations: Vec::new(),
            name: n.clone(),
            ty: t.clone(),
            is_final: false,
            final_kw: Default::default(),
            final_span: None,
            is_ref: false,
            is_mut_ref: false,
            // Each generated expression carries its field's span: the
            // checker keys its plans by span, and the struct value's own span
            // belongs to the `new` the value becomes.
            default: default_value(t, n.span),
            is_varargs: false,
            is_out: false,
            is_shared_ref: false,
            is_weak: false,
            span,
        })
        .collect();
    let body = fields
        .iter()
        .map(|(n, _)| {
            Stmt::Assign(crate::AssignStmt {
                target: Expr::Field(FieldExpr {
                    object: Box::new(Expr::This(n.span)),
                    field: n.clone(),
                    safe: false,
                    span: n.span,
                }),
                op: None,
                value: Expr::Path(QualifiedName { segments: vec![n.clone()], span: n.span }),
                span: n.span,
            })
        })
        .collect();
    ClassDecl {
        annotations: Vec::new(),
        visibility: Visibility::Public,
        is_abstract: false,
        is_final: true,
        is_sealed: false,
        is_struct: true,
        permits: Vec::new(),
        name: ident(name, span),
        generic_params: Vec::new(),
        extends: None,
        implements: Vec::new(),
        fields: field_decls,
        constructors: vec![ConstructorDecl {
            annotations: Vec::new(),
            visibility: Visibility::Public,
            params,
            throws: Vec::new(),
            body: Block { statements: body, span },
            span,
        }],
        methods: Vec::new(),
        operators: Vec::new(),
        properties: Vec::new(),
        nested_types: Vec::new(),
        init_blocks: Vec::new(),
        static_init_blocks: Vec::new(),
        drop_blocks: Vec::new(),
        span,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(name: &str) -> TypeRef {
        named_type(name, Span::DUMMY)
    }

    #[test]
    fn names_encode_shape_and_decode_back() {
        let a = name_of(&[("x", &ty("int")), ("my_y", &ty("String"))]).unwrap();
        assert_eq!(a, "__JuxAnon_Fx_Tint_Fmy_Uy_TString");
        assert_eq!(decode(&a).unwrap(), "{ int x, String my_y }");
        // Same shape, same name; order and names matter.
        assert_eq!(a, name_of(&[("x", &ty("int")), ("my_y", &ty("String"))]).unwrap());
        assert_ne!(a, name_of(&[("my_y", &ty("String")), ("x", &ty("int"))]).unwrap());
        // Nested and decorated types.
        let mut list = ty("List");
        list.generic_args.push(GenericArg::Type(ty(&a)));
        list.nullable = true;
        let b = name_of(&[("items", &list)]).unwrap();
        assert_eq!(decode(&b).unwrap(), "{ List<{ int x, String my_y }>? items }");
        assert_eq!(humanize(&format!("expected `{b}`, found `int`")), "expected `{ List<{ int x, String my_y }>? items }`, found `int`");
    }
}
