//! `+ -` and `* /` are left-associative (SPARQL 1.1 §17.3): `10 - 2 + 1 - 3`
//! is `((10 - 2) + 1) - 3`. spargebra 0.3.5 recursed on the right and parsed it
//! as `10 - (2 + (1 - 3))`, so a chain of these operators gave a wrong number
//! with no error. The fix is in `vendor/spargebra` (the rules of spargebra
//! 0.4.8). This test fails if a dependency update brings the old parser back.

use rete_core::{eval_query, QueryOutput, Rete};

const DATA: &str = "\
<http://ex/s> <http://ex/first> \"100\"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://ex/s> <http://ex/last> \"400\"^^<http://www.w3.org/2001/XMLSchema#integer> .
<http://ex/s> <http://ex/count> \"32\"^^<http://www.w3.org/2001/XMLSchema#integer> .
";

fn open() -> Rete {
    let quads = rete_core::ingest::parse_statements(DATA, "nt").unwrap();
    let (image, _) = rete_core::ingest::assemble_dataset(quads, &[]);
    Rete::open(&image).unwrap()
}

/// The number that `expr` binds, read from the lexical form of its literal.
fn value(rete: &Rete, expr: &str) -> f64 {
    let q = format!(
        "SELECT ?v WHERE {{ <http://ex/s> <http://ex/first> ?first ; <http://ex/last> ?last ; \
         <http://ex/count> ?n . BIND(({expr}) AS ?v) }}"
    );
    let rows = match eval_query(rete, &q).unwrap() {
        QueryOutput::Select(_, rows) => rows,
        other => panic!("expected a SELECT result, got {other:?}"),
    };
    assert_eq!(rows.len(), 1, "{expr}: {rows:?}");
    let lit = rows[0]
        .get("v")
        .unwrap_or_else(|| panic!("{expr}: unbound"));
    let lex = lit.trim_start_matches('"').split('"').next().unwrap();
    lex.parse()
        .unwrap_or_else(|_| panic!("{expr}: not a number: {lit}"))
}

#[test]
fn a_chain_of_plus_and_minus_is_evaluated_from_the_left() {
    let r = open();
    for (expr, want) in [
        ("10 - 2 + 1 - 3", 6.0),
        ("10 - 2 - 3", 5.0),
        ("1 - 1 + 1", 1.0),
        ("1 + 2 * 3 - 4", 3.0),
        ("2 * 3 + 4 * 5 - 6 / 2", 23.0),
        // The shape of the coverage query `sequences.rq`.
        ("?last - ?first + 1 - ?n", 269.0),
    ] {
        assert_eq!(value(&r, expr), want, "{expr}");
    }
}

#[test]
fn a_chain_of_times_and_divide_is_evaluated_from_the_left() {
    let r = open();
    for (expr, want) in [
        ("8 / 2 * 2", 8.0),
        ("8 / 2 / 2", 2.0),
        ("12 / ?n * 8", 3.0),
        ("-8 / 2 * 2", -8.0),
    ] {
        assert_eq!(value(&r, expr), want, "{expr}");
    }
}

#[test]
fn explicit_parentheses_still_group() {
    let r = open();
    for (expr, want) in [
        ("10 - (2 + (1 - 3))", 10.0),
        ("8 / (2 * 2)", 2.0),
        ("((?last - ?first) + 1) - ?n", 269.0),
        ("?last - (?first + 1 - ?n)", 331.0),
    ] {
        assert_eq!(value(&r, expr), want, "{expr}");
    }
}
