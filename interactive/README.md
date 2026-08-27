# DDIR

An intermediate representation of differential dataflow suitable for interpretation.

## Background

Differential dataflow is a framework that supports declarative computation over continually changing data.
One of its primary irritants is its compile times, due to an over-indulgence in monomorphization.
This project looks at isolating an interpretable core, which lays the groundwork for experimentation in different concrete syntaxes, optimization, and back-ends.

## An example: reachability

This program repeatedly follows `edges` from a set of `roots`:

```ddp
let raw(src, dst ;) = input 0;
let edges(src ; dst) = raw | key(src ; dst);
let roots(node ;) = input 1;

reach: {
    let step(node ;) = reachable as reached
        | join(edges as edge, (edge.dst ;));
    var reachable(node ;) = roots + step | distinct;
}

export "result" = reach::reachable | arrange | inspect(reachable);
```

`reachable` is a feedback variable. It begins empty and is synchronously
updated until the equations in `reach` reach a fixed point.

## The `.ddp` language

`.ddp` is the pipe-oriented concrete syntax for DDIR. A collection contains
differential updates to `(key ; value)` pairs. Keys and values are tuples;
their update times and integer multiplicities are maintained by the runtime
and do not appear in ordinary DDP expressions.

### Relations and field names

A binding may declare names for the fields on both sides of the semicolon:

```ddp
let raw(src, dst, weight ;) = input 0;
let edges(src ; dst, weight) = raw | key(src ; dst, weight);
let nodes(node ;) = edges | map(src ;) + edges | map(dst ;);
```

The general shape is `let relation(key_fields ; value_fields) = expression;`.
Either field list may be empty. `var` declarations use the same syntax.
Names are compile-time surface information: they are resolved to tuple paths
during parsing and do not add columns or change the IR. All relation headers
are collected before expression bodies are parsed, so forward and recursive
references are independent of statement order.

Bare projected fields retain their names. Use a declaration header or an
intermediate `| as (key_fields ; value_fields)` when a projection computes or
renames fields:

```ddp
let shifted(row, col ; code) = cells
    | map(row, col + 1 ; code)
    | as (row, col ; code);
```

Nested tuple patterns are allowed, and `_` leaves a field unnamed. Field names
must be unique within a relation shape.

### Collection expressions

Sources are `input N`, `import "name"`, a local relation name, or a child-scope
reference such as `reach::reachable`. Parentheses group collection expressions.

The main operators are:

| Syntax | Meaning |
|---|---|
| `rows \| map(keys ; values)` | Project each row to a new key and value. `key` is an alias for `map`. |
| `rows \| filter(condition)` | Retain rows whose scalar condition is nonzero. |
| `left \| join(right, (keys ; values))` | Equijoin the collections on their complete current keys, then project the matching pair. |
| `rows \| min` | Keep the least value for each key. |
| `rows \| distinct` | Keep one occurrence of each key and replace its value with `()`. |
| `rows \| count` | Emit the positive net multiplicity for each key as the value field `count`. |
| `rows \| collect` | Gather each key's values, including multiplicity, into the list-valued field `values`. |
| `rows \| flatmap(list_term)` | Emit one row per list item, with value fields `position` and `item`. |
| `rows \| arrange` | Request an indexed representation; the logical collection is unchanged. |
| `rows \| inspect(label)` | Print updates under `label` and pass the collection through. |

`a + b` concatenates differential updates. `a - b` concatenates `a` with
negated updates from `b`; it is multiset subtraction, not set difference.

A join sees the common key plus both values. Relation aliases make the origin
of fields explicit and are required when an unqualified name is ambiguous:

```ddp
let paths(src ; dst) = (edges | map(dst ; src)) as first
    | join(edges as second, (first.src ; second.dst));
```

Aliases are local to the expression and likewise disappear during parsing.

### Scalars

Scalar expressions can refer to fields by name, or by `alias.field` inside a
join. They support integer literals, `+`, `-`, `*`, comparisons, `&&`, unary
negation, indexing (`value[0]`), and these principal forms:

```ddp
if(condition, then_value, else_value)
tuple(a, b)
list(a, b)
fold(values, 0, (sum, item) => sum + item[0])
```

Other builtins include `or`, `not`, `len`, `proj`, `hash`, `inject`/`variant`,
and `istag`. Algebraic values can be given constructors and pattern matched:

```ddp
con Pair(2) = 0;
let sums(id ; sum) = pairs
    | map(id ; case pair { Pair(left, right) => left + right, _ => 0 });
```

The legacy positional spellings remain accepted: linear operators expose `$0`
as the key and `$1` as the value; joins additionally expose the right value as
`$2`. Legacy fold bodies use `^0` for the item and `^1` for the accumulator.

### Bindings, scopes, and recursion

`let name = expression;` gives a collection expression a reusable name.
`var name = expression;` defines feedback within its nearest scope. A nested
scope is written `name: { ... }`, and an enclosing scope reads one of its
bindings as `name::binding`.

All `var`s in a scope start as empty collections and update synchronously from
the previous iteration until the scope reaches a fixed point. References
between scopes are resolved at their least common ancestor; an outer scope sees
a child binding only after the child has converged. Root outputs use:

```ddp
export "result-name" = expression;
```

The less common `enter_at(term)` and `lift_iter` operators manipulate iterative
timestamps directly. Their detailed contracts live in the pipe parser and
lowering documentation; most programs should not need them.

## Design goals

The IR is meant to be amenable to reasoning and manipulation, and has some properties that support this.

1.  **Declarative**: the statement order does not affect the semantics.
2.  **Functional**: each value is determined from a pure function of its inputs.
3.  **Unambiguous**: the name-to-value map is fixed within each iteration.
4.  **Equational**: all statement equalities within a scope hold outside the scope.

The language is meant to be referentially transparent, and support equational substitution.
I don't know much about designing languages, so I may have gotten this wrong.

## Architecture

The architecture is fairly standard, and where it isn't it probably should become more standard.
The flow moves through four steps:

1. The `parse/` directory contains any number of concrete syntax parsers.
2. The `lower/` directory contains lowering from the AST to the IR.
3. The `ir/` directory is the IR itself, with optimizations.
4. The `examples/` directory contains back-ends that execute programs.

The `examples/programs/` directory contains example programs, intentionally simple at the moment.
You can run any of them with one of the example harnesses, for example
```
cargo run --release --example ddir_vec -- ./examples/programs/reach.ddp 2 100 200 1 100
```

More generally, you can run
```
cargo run --release --example ddir_vec -- <program> <arity> <range> <count> <batch> [<rounds>]
```
where
* `<program>` is a path to your program file,
* `<arity>` is the number of columns expected by your program,
* `<range>` is the range of values from zero for each column,
* `<count>` is the number of records the harness will maintain,
* `<batch>` is the number of records the harness will change in each round,
* `<rounds>` is the number of rounds the harness will perform.

You can leave off the rounds, or any suffix really, to watch it just run for a while.

## Formatting `.ddp` programs

`ddp_fmt` is a syntax-aware formatter for the pipe concrete language. It
preserves comments and blank-line groupings, breaks long assignments and
pipelines at a default width of 100 columns, and is idempotent.

```console
# Print one formatted file.
cargo run -p interactive --example ddp_fmt -- examples/programs/reach.ddp

# Rewrite files in place.
cargo run -p interactive --example ddp_fmt -- --write examples/programs/*.ddp

# Suitable for CI; exits nonzero and lists files that would change.
cargo run -p interactive --example ddp_fmt -- --check examples/programs/*.ddp

# Standard input is accepted when no file is supplied.
cargo run -p interactive --example ddp_fmt -- --width 80 < program.ddp
```

## Status

This is a research project, primarily for personal learning at this point.
Various bits of what is written above are not yet entirely true.
I would not recommend relying on any of this yet.
