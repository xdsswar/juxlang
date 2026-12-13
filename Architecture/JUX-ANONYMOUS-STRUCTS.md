# Jux Anonymous Structs

**Status:** implemented on branch `native-compiler`, in the front end, so
both the default build and `--backend native` compile them. Example:
`examples/native/anon.jux`. These are the user's "Anonymous Inline
Structures" request, written in Jux syntax: Java-style signatures, `var`,
`String`, no `fn` and no `->`.

## 1. What it is

A struct written where it is used, with no name. Its **shape is its type**:
the field names, their types and their order. Two `{ int x, int y }` written
anywhere in a program, in any package, are the same type.

```jux
{ int min, int max } bounds(int a, int b) {
    if (a < b) {
        return { min: a, max: b };
    }
    return { min: b, max: a };
}

void main() {
    var p = { int x = 3, int y = 4 };
    print(p);                       // { x: 3, y: 4 }
    var b = bounds(9, 2);
    print(b.min);                   // 2
}
```

An anonymous struct is a `struct` in every respect (`JUX-LANG-V1` §7):
- It is a value, and assignment, passing and returning copy it.
- Its fields are public and can be written.
- `==` compares field by field.
- In memory it has C layout, with fields in declaration order at natural
  alignment.

## 2. As a type

`{ Type name, Type name, ... }` goes anywhere a type does:
- locals and fields;
- parameters and results;
- type arguments;
- the target of a `type` alias.

It takes the usual suffixes (`{ int x }?`, `{ int x }[]`, `{ int x }*`).

```jux
type Point = { int x, int y };

class Shape {
    Point corner;
    { int w, int h } size;
}

int sum({ int x, int y } p) { return p.x + p.y; }
```

A field of a struct type has no initial value. The value is written where
the struct is built, so `{ int x = 1 }` in a type position is `E0205`.

Field types are limited for now. A field cannot be a function type, a
wildcard, or an array whose size is not a literal (`E0205`).

## 3. As a value, full form

Every field is written with its type, and optionally a value:

```jux
var origin = { int x, int y };                       // { x: 0, y: 0 }
var p      = { int x = 3, int y = 4 };
var tag    = { var name = "jux", var version = 2, bool stable };
var shape  = { int id = 1, { int x, int y } at = { x: 7, y: 8 } };
```

- A field left without a value takes its type's default:
  - `0` for the integer types;
  - `0.0` for the floating types;
  - `false`, `'\0'` or `""` for `bool`, `char` and `String`;
  - `null` for a nullable type;
  - the default value of an anonymous struct.

  A type with no default needs a value (`E0205`).
- A `var` field takes its type from its value, when the value alone says
  it: a literal, `new T(...)`, a cast, or another anonymous struct.
  Otherwise write the type (`E0205`). This is syntactic on purpose: the
  type of the field is part of the struct's name, and is decided before
  names are resolved.

## 4. As a value, by field names

`{ name: value, ... }` builds a value of the type its place expects:

```jux
{ int x, int y } q = { x: 5, y: 6 };
print(sum({ x: 10, y: 20 }));
q = { x: q.y, y: q.x };
Size s = { w: 2, h: 3 };                 // a record
var box = new Box({ x: 1, y: 2 }, { w: 7, h: 8 });
```

It works for any struct or record, not only anonymous ones. The place that
says the type can be:
- a local declared with a type;
- an assignment's target, including a field or an array element;
- a `return` (the function's result type);
- a field's initializer;
- a parameter of the function, method or constructor called;
- a field of an enclosing struct value;
- either branch of a `?:` in one of these places.

Where nothing says the type (`var q = { a: 1 };`, `print({ a: 1 })`), the
error is `E0306`: give the place a type or write the struct in full form.

A field the type does not have is the checker's `E0448`, reported as
"`{ int x, int y }` has no field `z`".

## 5. Statements

A local of an anonymous struct type starts its statement with `{`. The
parser tells it from a block by its shape: `{ Type name ...}` followed by a
name and then `;`, `=` or `,`. Everything else that starts with `{` is a
block, as before.

```jux
{ int x, int y } t = { int x = 1, int y = 2 };
```

The usual definite-assignment rule applies (`E0601`). A local declared with
no value must be assigned before it is read, as with any struct.

## 6. Printing

An anonymous struct prints as its shape: `{ x: 1, y: 2 }`. Nested values
print the same way: `{ id: 1, at: { x: 7, y: 8 } }`. A named struct or
record inside one prints as usual: `Size(w: 7, h: 8)`.

## 7. How it is compiled

Everything happens in the front end, so both ways of building a program get
the same types.

1. **Naming** (`juxc_ast::anon`). The parser turns each anonymous struct
   type into a reference to a struct whose name encodes the whole shape:
   - `{ int x, String name }` becomes `__JuxAnon_Fx_Tint_Fname_TString`;
   - `_F` starts a field name and `_T` its type;
   - `_U` escapes an underscore;
   - further markers encode dots, generics, arrays, nullability and
     pointers.

   The encoding is injective, so equal shapes get equal names and different
   shapes get different names. The decoder turns a name back into
   `{ int x, String name }` for messages.
2. **Declaration**. The parser declares that struct once per file:
   - it is a public struct with public fields;
   - it has one constructor whose parameters default to the fields'
     default values;
   - fields with no default come first, since defaulted parameters are last
     in Jux and every value passes its fields by name.

   Every expression the declaration generates carries its field's span.
   The checker keys its plans by span, so the value's own span must stay
   with the `new` the value becomes.
3. **Values**. `{ int x = 1, int y }` becomes `new __JuxAnon…(x: 1)`.
   `{ x: 1, y: 2 }` becomes a `new` with named arguments and a placeholder
   class (`__JuxAnonContextual`). A typed local fills in the class directly.
4. **Driver pass** (`juxc-driver/src/anon_structs.rs`), after parsing and
   before names are resolved:
   - It moves every declaration into one generated unit of package
     `jux.anon` (source `jux.anon/Anon.jux`), one per shape, and adds
     `import jux.anon.*;` to each file that uses one. The same shape is
     then the same type in every package.
   - It gives each placeholder `new` the type its place expects, read from
     the program text (§4). If none is found, it reports `E0306`.
   - It rewrites the generated names in every message as the shape they
     encode, the native backend's included.
5. From there on an anonymous struct is an ordinary struct:
   - the checker checks it;
   - named arguments expand into positional ones;
   - each backend lowers it like any struct.

   Each backend prints it as its shape.

## 8. Diagnostics

| Code | When |
|---|---|
| `E0205` | An anonymous struct written wrongly. The cases are: no fields (`{}` is an empty block); a field named twice; a field with a value in a type position; `var` with no value, or with a value whose type is not readable from it alone; a field whose type has no default left without a value; a field type an anonymous struct cannot hold yet. |
| `E0306` | A struct value written by field names where nothing says its type. |
| `E0448` | A field the type does not have (the checker's unknown-named-argument error, worded for fields). |
| `E0410` | A value of the wrong type, as for any struct: "expected String, found { int x }". |

A parse error inside a struct value skips the whole `{ ... }`, so what
follows parses as written.

## 9. Not part of this

The request also covered the following. They are left out, or are already
available another way:
- **Destructuring** of anonymous structs into locals.
- **Hashing** and use as map keys. These come with the hashing protocol for
  structs in general.
- **Read-only** anonymous structs. A `final` local keeps the binding, as
  for any struct.
- **Collections**. `List<{ int x, int y }>` works where generics work. The
  native build compiles generics in a later step.
