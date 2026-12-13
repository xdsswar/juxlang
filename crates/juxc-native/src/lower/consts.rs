//! Top-level `const` (and its `final` synonym): every constant is folded to
//! its value at compile time, once, by Jux's rules. A use is then one
//! immediate load or a string datum, and inside `print` the value is merged
//! into the literal text, so a constant costs nothing at run time.
//!
//! Folding follows the language exactly: an unsuffixed literal takes the
//! type its context wants (`int` otherwise); `+ - *` and unary `-` must stay
//! in range; `/` and `%` truncate toward zero and reject a zero divisor;
//! `<<` and the `+% -% *% <<% >>%` family wrap at the type's width; `>>` is
//! arithmetic on signed types; casts truncate or extend the bit pattern.

use super::{wider, JTy, Lowerer, Skip, R};
use juxc_ast::{BinaryOp, ConstDecl, Expr, InterpSegment, IntKind, Literal, UnaryOp};
use juxc_source::Span;

/// A folded constant value. Integers are held exactly; their type says how
/// they are stored.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum CVal {
    Int(i128),
    Bool(bool),
    Char(u32),
    Str(String),
}

impl CVal {
    /// The value as `print` writes it.
    pub(super) fn render(&self) -> String {
        match self {
            CVal::Int(v) => v.to_string(),
            CVal::Bool(b) => b.to_string(),
            CVal::Char(c) => char::from_u32(*c).map(String::from).unwrap_or_default(),
            CVal::Str(s) => s.clone(),
        }
    }

    /// The 64-bit register image of a scalar (the LIR value invariant:
    /// narrow values are already in range, so the bits are the value).
    pub(super) fn bits(&self) -> i64 {
        match self {
            CVal::Int(v) => *v as i64,
            CVal::Bool(b) => *b as i64,
            CVal::Char(c) => *c as i64,
            CVal::Str(_) => 0,
        }
    }
}

/// Where a constant is in folding: not started, in progress (a cycle if it
/// is reached again), or done.
pub(super) enum ConstState<'a> {
    Pending(&'a ConstDecl),
    Folding,
    Done(CVal, JTy),
    Failed,
}

pub(super) fn fits(v: i128, t: JTy) -> bool {
    let bits = t.bits() as u32;
    if t.is_signed() {
        let lim = 1i128 << (bits - 1);
        (-lim..lim).contains(&v)
    } else {
        (0..(1i128 << bits)).contains(&v)
    }
}

/// `v` reduced to `t`'s width, as the machine would hold it.
fn wrap(v: i128, t: JTy) -> i128 {
    let bits = t.bits() as u32;
    let low = v & ((1i128 << bits) - 1);
    if t.is_signed() && low >= 1i128 << (bits - 1) {
        low - (1i128 << bits)
    } else {
        low
    }
}

fn is_untyped_literal(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Literal::Int(i)) if i.kind.is_none())
}

impl<'s> Lowerer<'s> {
    /// The value and type of the constant `name`, folding it on first use.
    /// `None` when there is no such constant; `Err` when it could not be
    /// folded (already reported).
    pub(super) fn constant(&mut self, name: &str) -> Option<R<(CVal, JTy)>> {
        let state = self.consts.get_mut(name)?;
        match std::mem::replace(state, ConstState::Folding) {
            ConstState::Done(v, t) => {
                *state = ConstState::Done(v.clone(), t);
                Some(Ok((v, t)))
            }
            ConstState::Failed => {
                *state = ConstState::Failed;
                Some(Err(Skip))
            }
            ConstState::Folding => {
                *state = ConstState::Failed;
                Some(self.fold_error(Span::DUMMY, &format!("the constant `{name}` is defined in terms of itself")))
            }
            ConstState::Pending(d) => {
                let res = self.fold_decl(d);
                let state = self.consts.get_mut(name).expect("constant still present");
                *state = match &res {
                    Ok((v, t)) => ConstState::Done(v.clone(), *t),
                    Err(_) => ConstState::Failed,
                };
                Some(res)
            }
        }
    }

    fn fold_decl(&mut self, d: &ConstDecl) -> R<(CVal, JTy)> {
        let declared = match &d.ty {
            Some(t) => Some(self.ty(t)?),
            None => None,
        };
        let (v, t) = self.fold(&d.value, declared)?;
        match declared {
            None => Ok((v, t)),
            Some(want) => self.convert(v, t, want, d.value.span()).map(|v| (v, want)),
        }
    }

    /// An implicit conversion to the declared type: integer widening (an
    /// untyped literal was already folded at `want`), or the same type.
    fn convert(&mut self, v: CVal, from: JTy, to: JTy, span: Span) -> R<CVal> {
        if from == to {
            return Ok(v);
        }
        match v {
            CVal::Int(x) if from.is_int() && to.is_int() && fits(x, to) => Ok(CVal::Int(x)),
            _ => self.fold_error(span, &format!("a `{}` value where `{}` is declared", from.name(), to.name())),
        }
    }

    fn fold_error<T>(&mut self, span: Span, what: &str) -> R<T> {
        self.unsupported(span, &format!("this constant: {what}"));
        Err(Skip)
    }

    fn range_error<T>(&mut self, span: Span, t: JTy) -> R<T> {
        self.fold_error(span, &format!("its value is outside the range of `{}`", t.name()))
    }

    /// Fold `e`; an unsuffixed integer literal takes `want` when it is an
    /// integer type, `int` otherwise.
    pub(super) fn fold(&mut self, e: &Expr, want: Option<JTy>) -> R<(CVal, JTy)> {
        let span = e.span();
        Ok(match e {
            Expr::Literal(Literal::Int(i)) => {
                let t = match i.kind {
                    None => want.filter(|w| w.is_int()).unwrap_or(JTy::Int),
                    Some(IntKind::Byte) => JTy::I8,
                    Some(IntKind::UByte) => JTy::U8,
                    Some(IntKind::Short) => JTy::I16,
                    Some(IntKind::UShort) => JTy::U16,
                    Some(IntKind::UInt) => JTy::UInt,
                    Some(IntKind::Long) => JTy::I64,
                    Some(IntKind::ULong) => JTy::U64,
                };
                // A `uL` literal keeps its bits in the `i64` (see the parser).
                let v = if i.kind == Some(IntKind::ULong) { i.value as u64 as i128 } else { i.value as i128 };
                if !fits(v, t) {
                    return self.range_error(span, t);
                }
                (CVal::Int(v), t)
            }
            Expr::Literal(Literal::Bool(b)) => (CVal::Bool(*b), JTy::Bool),
            Expr::Literal(Literal::Char(c)) => (CVal::Char(*c as u32), JTy::Char),
            Expr::Literal(Literal::String(s)) => (CVal::Str(s.clone()), JTy::Str),
            Expr::InterpString(i) => {
                let mut s = String::new();
                for seg in &i.segments {
                    match seg {
                        InterpSegment::Literal(l) => s.push_str(l),
                        InterpSegment::Bare(id) => match self.constant(&id.text) {
                            Some(r) => s.push_str(&r?.0.render()),
                            None => return self.fold_error(id.span, &format!("`{}` is not a constant", id.text)),
                        },
                        InterpSegment::Expr(x) => s.push_str(&self.fold(x, None)?.0.render()),
                    }
                }
                (CVal::Str(s), JTy::Str)
            }
            Expr::Path(p) if p.segments.len() == 1 => match self.constant(&p.segments[0].text) {
                Some(r) => r?,
                None => return self.fold_error(span, &format!("`{}` is not a constant", p.segments[0].text)),
            },
            Expr::Unary(u) => {
                let (v, t) = self.fold(&u.operand, want)?;
                match (u.op, v) {
                    (UnaryOp::Neg, CVal::Int(x)) if t.is_signed() => {
                        if !fits(-x, t) {
                            return self.range_error(span, t);
                        }
                        (CVal::Int(-x), t)
                    }
                    (UnaryOp::BitNot, CVal::Int(x)) => (CVal::Int(wrap(!x, t)), t),
                    (UnaryOp::Not, CVal::Bool(b)) => (CVal::Bool(!b), JTy::Bool),
                    _ => return self.fold_error(span, "this operator"),
                }
            }
            Expr::Ternary(c) => {
                let (cond, _) = self.fold(&c.condition, Some(JTy::Bool))?;
                let CVal::Bool(cond) = cond else { return self.fold_error(span, "a condition that is not `bool`") };
                self.fold(if cond { &c.then_branch } else { &c.else_branch }, want)?
            }
            Expr::Cast(c) => {
                let to = self.ty(&c.ty)?;
                let (v, from) = self.fold(&c.value, Some(if to.is_int() { to } else { JTy::Int }))?;
                match (v, to) {
                    (v, to) if from == to => (v, to),
                    (CVal::Int(x), JTy::Char) if from == JTy::U8 => (CVal::Char(x as u32), to),
                    (CVal::Int(x), to) if to.is_int() => (CVal::Int(wrap(x, to)), to),
                    (CVal::Char(x), to) if to.is_int() => (CVal::Int(wrap(x as i128, to)), to),
                    (CVal::Bool(b), to) if to.is_int() => (CVal::Int(b as i128), to),
                    _ => return self.fold_error(span, &format!("casting `{}` to `{}`", from.name(), to.name())),
                }
            }
            Expr::Binary(b) => return self.fold_binary(b, want),
            _ => return self.fold_error(span, "its value is not a constant expression the native backend folds"),
        })
    }

    fn fold_binary(&mut self, b: &juxc_ast::BinaryExpr, want: Option<JTy>) -> R<(CVal, JTy)> {
        use BinaryOp as B;
        let span = b.span;
        if matches!(b.op, B::And | B::Or) {
            let (l, _) = self.fold(&b.left, Some(JTy::Bool))?;
            let (r, _) = self.fold(&b.right, Some(JTy::Bool))?;
            return match (l, r) {
                (CVal::Bool(l), CVal::Bool(r)) => Ok((CVal::Bool(if b.op == B::And { l && r } else { l || r }), JTy::Bool)),
                _ => self.fold_error(span, "`&&` or `||` on values that are not `bool`"),
            };
        }
        let shift = matches!(b.op, B::Shl | B::Shr | B::WrapShl | B::WrapShr);
        let comparison = matches!(b.op, B::Eq | B::NotEq | B::Lt | B::Le | B::Gt | B::Ge);
        let want = if comparison { None } else { want };
        // An untyped literal takes the type of the other side.
        let ((l, lt), (r, rt)) = if shift {
            let l = self.fold(&b.left, want)?;
            (l, self.fold(&b.right, None)?)
        } else if is_untyped_literal(&b.left) && !is_untyped_literal(&b.right) {
            let r = self.fold(&b.right, want)?;
            (self.fold(&b.left, Some(r.1))?, r)
        } else {
            let l = self.fold(&b.left, want)?;
            let r = self.fold(&b.right, Some(l.1))?;
            (l, r)
        };
        if b.op == B::Add && (lt == JTy::Str || rt == JTy::Str) {
            return Ok((CVal::Str(l.render() + &r.render()), JTy::Str));
        }
        if comparison {
            let ord = match (&l, &r) {
                (CVal::Int(x), CVal::Int(y)) => x.cmp(y),
                (CVal::Char(x), CVal::Char(y)) => x.cmp(y),
                (CVal::Bool(x), CVal::Bool(y)) if matches!(b.op, B::Eq | B::NotEq) => x.cmp(y),
                (CVal::Str(x), CVal::Str(y)) if matches!(b.op, B::Eq | B::NotEq) => x.cmp(y),
                _ => return self.fold_error(span, "comparing these values"),
            };
            use std::cmp::Ordering::*;
            let v = match b.op {
                B::Eq => ord == Equal,
                B::NotEq => ord != Equal,
                B::Lt => ord == Less,
                B::Le => ord != Greater,
                B::Gt => ord == Greater,
                _ => ord != Less,
            };
            return Ok((CVal::Bool(v), JTy::Bool));
        }
        if let (CVal::Bool(x), CVal::Bool(y)) = (&l, &r) {
            let v = match b.op {
                B::BitAnd => x & y,
                B::BitOr => x | y,
                B::BitXor => x ^ y,
                _ => return self.fold_error(span, "this operator on `bool`"),
            };
            return Ok((CVal::Bool(v), JTy::Bool));
        }
        let (CVal::Int(x), CVal::Int(y)) = (l, r) else {
            return self.fold_error(span, "this operator on these values");
        };
        if !(lt.is_int() && rt.is_int()) {
            return self.fold_error(span, "this operator on these values");
        }
        let t = if shift { lt } else { wider(lt, rt) };
        let checked = |cx: &mut Self, v: i128| if fits(v, t) { Ok(CVal::Int(v)) } else { cx.range_error(span, t) };
        let v = match b.op {
            B::Add => checked(self, x + y)?,
            B::Sub => checked(self, x - y)?,
            B::Mul => checked(self, x * y)?,
            B::WrapAdd => CVal::Int(wrap(x + y, t)),
            B::WrapSub => CVal::Int(wrap(x - y, t)),
            B::WrapMul => CVal::Int(wrap(x * y, t)),
            B::Div | B::Rem => {
                if y == 0 {
                    return self.fold_error(span, "it divides by zero");
                }
                checked(self, if b.op == B::Div { x / y } else { x % y })?
            }
            B::BitAnd => CVal::Int(x & y),
            B::BitOr => CVal::Int(x | y),
            B::BitXor => CVal::Int(x ^ y),
            B::Shl | B::Shr | B::WrapShl | B::WrapShr => {
                let bits = t.bits() as i128;
                let n = if matches!(b.op, B::WrapShl | B::WrapShr) {
                    y & (bits - 1)
                } else if (0..bits).contains(&y) {
                    y
                } else {
                    return self.fold_error(span, &format!("it shifts a `{}` by {y}", t.name()));
                };
                if matches!(b.op, B::Shl | B::WrapShl) {
                    CVal::Int(wrap(x << n, t))
                } else {
                    CVal::Int(x >> n)
                }
            }
            _ => return self.fold_error(span, "this operator"),
        };
        Ok((v, t))
    }
}
