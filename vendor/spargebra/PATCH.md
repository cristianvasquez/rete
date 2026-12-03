# spargebra 0.3.5, patched for rete

A copy of [spargebra](https://crates.io/crates/spargebra) 0.3.5 (MIT OR Apache-2.0, by Thomas Pellissier Tanon), selected with `[patch.crates-io]` in the root `Cargo.toml`.

The only change is in `src/parser.rs`: the rules `AdditiveExpression` and `MultiplicativeExpression` are left-associative, as SPARQL 1.1 §17.3 requires. spargebra 0.3.5 parsed `10 - 2 + 1 - 3` as `10 - (2 + (1 - 3))` and `8 / 2 * 2` as `8 / (2 * 2)`. The new rules are the rules of spargebra 0.4.8, which has the fix upstream.

Remove this copy when rete moves to spargebra 0.4.8 or later.
