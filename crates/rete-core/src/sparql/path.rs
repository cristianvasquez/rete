//! Property-path evaluation (SPEC.md §8): `subject <path> object` as a binary
//! relation over the graph's nodes. Traversal runs on integer node IDs and
//! solutions are emitted as integer slot rows — terms are never resolved here
//! (the engine materializes only at projection). A constant endpoint is pushed
//! down so an unbounded path never enumerates the whole graph.

use crate::bgp::PatternTerm;
use crate::index::GraphIndex;
use crate::row::{Ctx, Row, Val};

use super::{reverse, PathAst, Rep};

/// Per-start-node successor cache keyed by `(predicate-or-negated-set, reversed,
/// start node)`. Only the edges a path actually traverses are read and kept, so
/// it never materializes a predicate's **whole** adjacency — a full predicate
/// scan over a planet-scale graph (e.g. every `geo:asWKT`) buries a 32-bit WASM
/// heap and was the cause of an intermittent `RuntimeError: unreachable`.
pub(super) type AdjCache = std::collections::HashMap<(String, bool, u64), Vec<u64>>;

/// Successor nodes of `start` along a single predicate — a **targeted** routed
/// read of just this node's edges (forward: `start` as subject; reverse: `start`
/// as object), mapped back into the unified node space. Cached per start node.
fn successors(
    ctx: &Ctx,
    index: &GraphIndex,
    cache: &mut AdjCache,
    pred: &str,
    rev: bool,
    start: u64,
) -> Vec<u64> {
    let key = (pred.to_string(), rev, start);
    if let Some(v) = cache.get(&key) {
        return v.clone();
    }
    let dict = ctx.rete.dictionary();
    let succ: Vec<u64> = if let Some(idx64) = ctx
        .rete
        .index64()
        .filter(|_| std::ptr::eq(index, ctx.rete.default_index()))
    {
        match dict.predicate_id_u64(pred) {
            Some(pid) if !rev => match dict.node_as_subject_id_u64(start) {
                Some(sid) => idx64
                    .match_pattern((Some(sid), Some(pid), None))
                    .into_iter()
                    .map(|(_s, _p, o)| dict.object_id_to_node_u64(o))
                    .collect(),
                None => Vec::new(),
            },
            Some(pid) => match dict.node_as_object_id_u64(start) {
                Some(oid) => idx64
                    .match_pattern((None, Some(pid), Some(oid)))
                    .into_iter()
                    .map(|(s, _p, _o)| dict.subject_id_to_node_u64(s))
                    .collect(),
                None => Vec::new(),
            },
            None => Vec::new(),
        }
    } else {
        match dict.predicate_id(pred) {
            // forward: out-edges of `start` (one tile, not the predicate's whole index)
            Some(pid) if !rev => match dict
                .node_as_subject_id_u64(start)
                .and_then(|s| u32::try_from(s).ok())
            {
                Some(sid) => index
                    .match_pattern((Some(sid), Some(pid), None))
                    .into_iter()
                    .map(|(_s, _p, o)| dict.object_id_to_node_u64(o as u64))
                    .collect(),
                None => Vec::new(),
            },
            // reverse: in-edges of `start` (it appears as the object)
            Some(pid) => match dict
                .node_as_object_id_u64(start)
                .and_then(|o| u32::try_from(o).ok())
            {
                Some(oid) => index
                    .match_pattern((None, Some(pid), Some(oid)))
                    .into_iter()
                    .map(|(s, _p, _o)| dict.subject_id_to_node_u64(s as u64))
                    .collect(),
                None => Vec::new(),
            },
            None => Vec::new(),
        }
    };
    cache.insert(key, succ.clone());
    succ
}

/// Successors of `start` over a **negated property set**: any predicate not in
/// `set`, in direction `rev`. The non-excluded adjacency is built once (over
/// every triple) and cached under a synthetic key.
fn negated_successors(
    ctx: &Ctx,
    index: &GraphIndex,
    cache: &mut AdjCache,
    set: &[String],
    rev: bool,
    start: u64,
) -> Vec<u64> {
    let key = (format!("!\u{1}{}", set.join("\u{1}")), rev, start);
    if let Some(v) = cache.get(&key) {
        return v.clone();
    }
    let dict = ctx.rete.dictionary();
    let succ: Vec<u64> = if let Some(idx64) = ctx
        .rete
        .index64()
        .filter(|_| std::ptr::eq(index, ctx.rete.default_index()))
    {
        let excluded: std::collections::HashSet<u64> = set
            .iter()
            .filter_map(|p| dict.predicate_id_u64(p))
            .collect();
        if !rev {
            match dict.node_as_subject_id_u64(start) {
                Some(sid) => idx64
                    .match_pattern((Some(sid), None, None))
                    .into_iter()
                    .filter(|(_s, p, _o)| !excluded.contains(p))
                    .map(|(_s, _p, o)| dict.object_id_to_node_u64(o))
                    .collect(),
                None => Vec::new(),
            }
        } else {
            match dict.node_as_object_id_u64(start) {
                Some(oid) => idx64
                    .match_pattern((None, None, Some(oid)))
                    .into_iter()
                    .filter(|(_s, p, _o)| !excluded.contains(p))
                    .map(|(s, _p, _o)| dict.subject_id_to_node_u64(s))
                    .collect(),
                None => Vec::new(),
            }
        }
    } else {
        let excluded: std::collections::HashSet<u32> =
            set.iter().filter_map(|p| dict.predicate_id(p)).collect();
        // Read only `start`'s own edges (any predicate), then drop the excluded ones —
        // never a scan of every triple in the graph.
        if !rev {
            match dict
                .node_as_subject_id_u64(start)
                .and_then(|s| u32::try_from(s).ok())
            {
                Some(sid) => index
                    .match_pattern((Some(sid), None, None))
                    .into_iter()
                    .filter(|(_s, p, _o)| !excluded.contains(p))
                    .map(|(_s, _p, o)| dict.object_id_to_node_u64(o as u64))
                    .collect(),
                None => Vec::new(),
            }
        } else {
            match dict
                .node_as_object_id_u64(start)
                .and_then(|o| u32::try_from(o).ok())
            {
                Some(oid) => index
                    .match_pattern((None, None, Some(oid)))
                    .into_iter()
                    .filter(|(_s, p, _o)| !excluded.contains(p))
                    .map(|(s, _p, _o)| dict.subject_id_to_node_u64(s as u64))
                    .collect(),
                None => Vec::new(),
            }
        }
    };
    cache.insert(key, succ.clone());
    succ
}

/// Nodes reachable from `start` along `ast` — forward from the start node, so a
/// bound endpoint never triggers a global closure. Integer node space.
fn reach_from(
    ctx: &Ctx,
    index: &GraphIndex,
    ast: &PathAst,
    start: u64,
    cache: &mut AdjCache,
) -> std::collections::BTreeSet<u64> {
    use std::collections::BTreeSet;
    match ast {
        PathAst::Pred(p, rev) => successors(ctx, index, cache, p, *rev, start)
            .into_iter()
            .collect(),
        PathAst::NegatedSet(set, rev) => negated_successors(ctx, index, cache, set, *rev, start)
            .into_iter()
            .collect(),
        PathAst::Alt(a, b) => {
            let mut r = reach_from(ctx, index, a, start, cache);
            r.extend(reach_from(ctx, index, b, start, cache));
            r
        }
        PathAst::Seq(a, b) => {
            let mids = reach_from(ctx, index, a, start, cache);
            let mut out = BTreeSet::new();
            for m in &mids {
                out.extend(reach_from(ctx, index, b, *m, cache));
            }
            out
        }
        PathAst::Rep(inner, rep) => match rep {
            Rep::One => reach_from(ctx, index, inner, start, cache),
            Rep::ZeroOrOne => {
                let mut r = reach_from(ctx, index, inner, start, cache);
                r.insert(start);
                r
            }
            Rep::OneOrMore | Rep::ZeroOrMore => {
                let mut visited = BTreeSet::new();
                let mut stack: Vec<u64> = reach_from(ctx, index, inner, start, cache)
                    .into_iter()
                    .collect();
                while let Some(n) = stack.pop() {
                    if visited.insert(n) {
                        for m in reach_from(ctx, index, inner, n, cache) {
                            if !visited.contains(&m) {
                                stack.push(m);
                            }
                        }
                    }
                }
                if *rep == Rep::ZeroOrMore {
                    visited.insert(start); // zero-length path
                }
                visited
            }
        },
    }
}

/// Nodes reachable from `start` along `ast`, each with the **number of
/// solutions** SPARQL gives that pair — the bag semantics of SPARQL 1.1
/// §18.4.
fn reach_counted(
    ctx: &Ctx,
    index: &GraphIndex,
    ast: &PathAst,
    start: u64,
    cache: &mut AdjCache,
) -> std::collections::BTreeMap<u64, u64> {
    use std::collections::BTreeMap;
    let mut out: BTreeMap<u64, u64> = BTreeMap::new();
    match ast {
        PathAst::Pred(p, rev) => {
            for n in successors(ctx, index, cache, p, *rev, start) {
                *out.entry(n).or_default() += 1;
            }
        }
        PathAst::Alt(a, b) => {
            out = reach_counted(ctx, index, a, start, cache);
            for (n, c) in reach_counted(ctx, index, b, start, cache) {
                *out.entry(n).or_default() += c;
            }
        }
        PathAst::Seq(a, b) => {
            for (m, c) in reach_counted(ctx, index, a, start, cache) {
                for (n, d) in reach_counted(ctx, index, b, m, cache) {
                    *out.entry(n).or_default() += c * d;
                }
            }
        }
        PathAst::Rep(inner, Rep::One) => out = reach_counted(ctx, index, inner, start, cache),
        PathAst::Rep(..) | PathAst::NegatedSet(..) => {
            for n in reach_from(ctx, index, ast, start, cache) {
                out.insert(n, 1);
            }
        }
    }
    out
}

/// Build a solution row binding the subject/object endpoints (consistently for
/// a repeated variable like `?x <path> ?x`).
fn bind_pair(ctx: &Ctx, subj: &PatternTerm, obj: &PatternTerm, a: u64, b: u64) -> Option<Row> {
    let mut row = ctx.slots.empty_row();
    for (term, node) in [(subj, a), (obj, b)] {
        if let PatternTerm::Var(v) = term {
            let slot = ctx.slots.slot(v)?;
            match row[slot] {
                Some(Val::Id(existing)) if existing != node as i64 => return None,
                Some(_) => {}
                None => row[slot] = Some(Val::Id(node as i64)),
            }
        }
    }
    Some(row)
}

/// Can `ast` relate a node to *itself* via a zero-length path (`*`/`?`)? Used so
/// a constant endpoint that isn't even in the graph still yields the identity
/// solution (`:x :p* ?o` ⇒ `?o = :x`, even on an empty dataset).
pub(super) fn matches_zero_length(ast: &PathAst) -> bool {
    match ast {
        PathAst::Rep(_, Rep::ZeroOrMore | Rep::ZeroOrOne) => true,
        PathAst::Rep(inner, Rep::One) => matches_zero_length(inner),
        PathAst::Rep(_, Rep::OneOrMore) => false,
        PathAst::Seq(a, b) => matches_zero_length(a) && matches_zero_length(b),
        PathAst::Alt(a, b) => matches_zero_length(a) || matches_zero_length(b),
        PathAst::Pred(..) | PathAst::NegatedSet(..) => false,
    }
}

/// The zero-length self-solution for a constant `term` not present in the graph:
/// both endpoints must equal `term`. Binds an endpoint variable to the term;
/// a constant other endpoint must match it.
fn bind_self_const(ctx: &Ctx, subj: &PatternTerm, obj: &PatternTerm, term: &str) -> Option<Row> {
    let v = ctx.resolver.canon_term(term);
    let mut row = ctx.slots.empty_row();
    for pt in [subj, obj] {
        match pt {
            PatternTerm::Var(name) => {
                let slot = ctx.slots.slot(name)?;
                match &row[slot] {
                    Some(existing) if *existing != v => return None,
                    _ => row[slot] = Some(v.clone()),
                }
            }
            PatternTerm::Const(c) => {
                if ctx.resolver.canon_term(c) != v {
                    return None;
                }
            }
        }
    }
    Some(row)
}

/// Evaluate a property path to solution rows. Traversal runs on integer node
/// IDs. A constant endpoint is pushed down so unbounded paths don't enumerate
/// the whole graph.
pub(super) fn eval_path(
    ctx: &Ctx,
    index: &GraphIndex,
    subj: &PatternTerm,
    ast: &PathAst,
    obj: &PatternTerm,
) -> Vec<Row> {
    eval_path_cached(ctx, index, subj, ast, obj, &mut AdjCache::new())
}

/// [`eval_path`] with the successor cache given by the caller, so that several
/// evaluations of one path (one for each row of a correlated join) read the
/// edges of a node once.
pub(super) fn eval_path_cached(
    ctx: &Ctx,
    index: &GraphIndex,
    subj: &PatternTerm,
    ast: &PathAst,
    obj: &PatternTerm,
    cache: &mut AdjCache,
) -> Vec<Row> {
    let dict = ctx.rete.dictionary();
    let mut out = Vec::new();

    match (subj, obj) {
        // Bound subject: forward search from its node.
        (PatternTerm::Const(s), _) => {
            let Some(sn) = dict.term_to_node_u64(s) else {
                // Absent from the graph: only a zero-length self-match is possible.
                if matches_zero_length(ast) {
                    if let Some(b) = bind_self_const(ctx, subj, obj, s) {
                        out.push(b);
                    }
                }
                return out;
            };
            let obj_node = match obj {
                PatternTerm::Const(o) => Some(dict.term_to_node_u64(o)),
                _ => None,
            };
            for (e, n) in reach_counted(ctx, index, ast, sn, cache) {
                if let Some(on) = obj_node {
                    if on != Some(e) {
                        continue;
                    }
                }
                if let Some(b) = bind_pair(ctx, subj, obj, sn, e) {
                    push_n(&mut out, b, n);
                }
            }
        }
        // Bound object only: search backward along the reversed path.
        (PatternTerm::Var(_), PatternTerm::Const(o)) => {
            let Some(on) = dict.term_to_node_u64(o) else {
                if matches_zero_length(ast) {
                    if let Some(b) = bind_self_const(ctx, subj, obj, o) {
                        out.push(b);
                    }
                }
                return out;
            };
            let rev = reverse(ast.clone());
            for (s, n) in reach_counted(ctx, index, &rev, on, cache) {
                if let Some(b) = bind_pair(ctx, subj, obj, s, on) {
                    push_n(&mut out, b, n);
                }
            }
        }
        // Both unbound. A path that matches a zero-length path relates every
        // node to itself, so it starts from every node. Any other path starts
        // only from the nodes that can take its first step.
        (PatternTerm::Var(_), PatternTerm::Var(_)) => {
            let starts: Box<dyn Iterator<Item = u64>> =
                match (matches_zero_length(ast), first_steps(ctx, index, ast)) {
                    (false, Some(nodes)) => Box::new(nodes.into_iter()),
                    _ => Box::new(0..dict.node_count_u64()),
                };
            for start in starts {
                // A term only deleted quads used (local edits) is no node.
                if let Ok(s32) = u32::try_from(start) {
                    if ctx.rete.node_is_dead(s32) {
                        continue;
                    }
                }
                for (e, n) in reach_counted(ctx, index, ast, start, cache) {
                    if let Some(b) = bind_pair(ctx, subj, obj, start, e) {
                        push_n(&mut out, b, n);
                    }
                }
            }
        }
    }

    // Sorted for a stable order. Not deduplicated: equal rows are the path's
    // multiplicities (see `reach_counted`), which SPARQL keeps.
    out.sort();
    out
}

/// The nodes from which `ast` can take one or more steps: every start node of
/// a solution of length 1 or more is in this set. `None` when the set is not
/// computed (a negated property set), which means every node.
///
/// A predicate step gives the subjects of its triples (the objects when
/// reversed), from one read of the predicate. With both endpoints unbound,
/// [`eval_path`] searched from every node of the dictionary: `?a <p>+ ?b`
/// took time in proportion to the size of the file, not to the triples of
/// `<p>`. The set can be larger than needed (a start that is in it can reach
/// nothing), never smaller.
fn first_steps(
    ctx: &Ctx,
    index: &GraphIndex,
    ast: &PathAst,
) -> Option<std::collections::BTreeSet<u64>> {
    match ast {
        PathAst::Pred(p, rev) => {
            let dict = ctx.rete.dictionary();
            // The 64-bit index, as in `successors`.
            if let Some(idx64) = ctx
                .rete
                .index64()
                .filter(|_| std::ptr::eq(index, ctx.rete.default_index()))
            {
                let Some(pid) = dict.predicate_id_u64(p) else {
                    return Some(Default::default());
                };
                return Some(
                    idx64
                        .match_pattern((None, Some(pid), None))
                        .into_iter()
                        .map(|(s, _p, o)| {
                            if *rev {
                                dict.object_id_to_node_u64(o)
                            } else {
                                dict.subject_id_to_node_u64(s)
                            }
                        })
                        .collect(),
                );
            }
            let Some(pid) = dict.predicate_id(p) else {
                return Some(Default::default());
            };
            Some(
                index
                    .match_pattern((None, Some(pid), None))
                    .into_iter()
                    .map(|(s, _p, o)| {
                        if *rev {
                            dict.object_id_to_node_u64(o as u64)
                        } else {
                            dict.subject_id_to_node_u64(s as u64)
                        }
                    })
                    .collect(),
            )
        }
        PathAst::NegatedSet(..) => None,
        PathAst::Alt(a, b) => {
            let mut nodes = first_steps(ctx, index, a)?;
            nodes.extend(first_steps(ctx, index, b)?);
            Some(nodes)
        }
        // A step of `a/b` starts in `a`, or in `b` when `a` matches zero steps.
        PathAst::Seq(a, b) => {
            let mut nodes = first_steps(ctx, index, a)?;
            if matches_zero_length(a) {
                nodes.extend(first_steps(ctx, index, b)?);
            }
            Some(nodes)
        }
        PathAst::Rep(inner, _) => first_steps(ctx, index, inner),
    }
}

/// Push `n` copies of `row`.
fn push_n(out: &mut Vec<Row>, row: Row, n: u64) {
    for _ in 1..n {
        out.push(row.clone());
    }
    out.push(row);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictionary::DictionaryBuilder;
    use crate::file::{write_file_v05 as write_file, Rete};
    use crate::index::GraphIndexBuilder;
    use crate::row::Slots;

    fn fixture() -> Rete {
        let triples = [
            ("<A>", "<p>", "<B>"),
            ("<B>", "<p>", "<C>"),
            ("<C>", "<p>", "<A>"),
            ("<A>", "<q>", "<C>"),
            ("<D>", "<r>", "<A>"),
            ("<A>", "<p>", "<object-only>"),
        ];
        let mut builder = DictionaryBuilder::new();
        for (s, p, o) in triples {
            builder.observe(s, p, o);
        }
        let dict = builder.build();
        let mut index = GraphIndexBuilder::new();
        for (s, p, o) in triples {
            index.push(dict.encode(s, p, o).unwrap());
        }
        Rete::open(&write_file(&dict, &index.build(), false, &[], 0)).unwrap()
    }

    fn context(rete: &Rete) -> Ctx<'_> {
        let mut slots = Slots::new();
        slots.add("x");
        slots.add("y");
        Ctx::new(rete, slots)
    }

    fn pred(name: &str) -> PathAst {
        PathAst::Pred(name.to_string(), false)
    }

    #[test]
    fn reach_handles_predicate_reverse_negation_composition_and_repetition() {
        let rete = fixture();
        let ctx = context(&rete);
        let index = rete.default_index();
        let a = rete.dictionary().term_to_node_u64("<A>").unwrap();
        let b = rete.dictionary().term_to_node_u64("<B>").unwrap();
        let c = rete.dictionary().term_to_node_u64("<C>").unwrap();
        let object_only = rete.dictionary().term_to_node_u64("<object-only>").unwrap();
        let mut cache = AdjCache::new();

        let first = successors(&ctx, index, &mut cache, "<p>", false, a);
        assert!(first.contains(&b) && first.contains(&object_only));
        assert_eq!(successors(&ctx, index, &mut cache, "<p>", false, a), first);
        assert!(successors(&ctx, index, &mut cache, "<missing>", false, a).is_empty());
        assert!(successors(&ctx, index, &mut cache, "<p>", false, object_only).is_empty());
        assert!(successors(&ctx, index, &mut cache, "<p>", true, a).contains(&c));
        assert_eq!(successors(&ctx, index, &mut cache, "<p>", true, b), vec![a]);

        let not_p = negated_successors(&ctx, index, &mut cache, &["<p>".into()], false, a);
        assert_eq!(not_p, vec![c]);
        assert_eq!(
            negated_successors(&ctx, index, &mut cache, &["<p>".into()], false, a),
            not_p
        );
        assert!(
            negated_successors(&ctx, index, &mut cache, &["<p>".into()], true, a)
                .iter()
                .any(|n| *n == rete.dictionary().term_to_node_u64("<D>").unwrap())
        );
        assert!(negated_successors(&ctx, index, &mut cache, &[], false, object_only).is_empty());

        assert!(reach_from(
            &ctx,
            index,
            &PathAst::Pred("<p>".into(), false),
            a,
            &mut cache
        )
        .contains(&b));
        assert!(reach_from(
            &ctx,
            index,
            &PathAst::NegatedSet(vec!["<p>".into()], false),
            a,
            &mut cache
        )
        .contains(&c));
        assert!(reach_from(
            &ctx,
            index,
            &PathAst::Alt(Box::new(pred("<p>")), Box::new(pred("<q>"))),
            a,
            &mut cache
        )
        .contains(&c));
        assert!(reach_from(
            &ctx,
            index,
            &PathAst::Seq(Box::new(pred("<q>")), Box::new(pred("<p>"))),
            a,
            &mut cache
        )
        .contains(&a));
        assert!(reach_from(
            &ctx,
            index,
            &PathAst::Rep(Box::new(pred("<p>")), Rep::One),
            a,
            &mut cache
        )
        .contains(&b));
        assert!(reach_from(
            &ctx,
            index,
            &PathAst::Rep(Box::new(pred("<p>")), Rep::ZeroOrOne),
            a,
            &mut cache
        )
        .contains(&a));
        let plus = reach_from(
            &ctx,
            index,
            &PathAst::Rep(Box::new(pred("<p>")), Rep::OneOrMore),
            a,
            &mut cache,
        );
        assert!(plus.contains(&a) && plus.contains(&b) && plus.contains(&c));
        let star = reach_from(
            &ctx,
            index,
            &PathAst::Rep(Box::new(pred("<missing>")), Rep::ZeroOrMore),
            a,
            &mut cache,
        );
        assert_eq!(star.into_iter().collect::<Vec<_>>(), vec![a]);
    }

    #[test]
    fn binding_and_zero_length_rules_cover_repeated_and_absent_terms() {
        let rete = fixture();
        let ctx = context(&rete);
        let a = rete.dictionary().term_to_node_u64("<A>").unwrap();
        let b = rete.dictionary().term_to_node_u64("<B>").unwrap();
        let x = PatternTerm::Var("x".into());
        let y = PatternTerm::Var("y".into());
        assert!(bind_pair(&ctx, &x, &y, a, b).is_some());
        assert!(bind_pair(&ctx, &x, &x, a, b).is_none());
        assert!(bind_pair(&ctx, &PatternTerm::Var("missing".into()), &y, a, b).is_none());
        assert!(bind_pair(
            &ctx,
            &PatternTerm::Const("<A>".into()),
            &PatternTerm::Const("<B>".into()),
            a,
            b
        )
        .is_some());

        assert!(matches_zero_length(&PathAst::Rep(
            Box::new(pred("<p>")),
            Rep::ZeroOrMore
        )));
        assert!(matches_zero_length(&PathAst::Rep(
            Box::new(pred("<p>")),
            Rep::ZeroOrOne
        )));
        assert!(!matches_zero_length(&PathAst::Rep(
            Box::new(pred("<p>")),
            Rep::OneOrMore
        )));
        assert!(matches_zero_length(&PathAst::Rep(
            Box::new(PathAst::Rep(Box::new(pred("<p>")), Rep::ZeroOrOne)),
            Rep::One
        )));
        assert!(matches_zero_length(&PathAst::Seq(
            Box::new(PathAst::Rep(Box::new(pred("<p>")), Rep::ZeroOrOne)),
            Box::new(PathAst::Rep(Box::new(pred("<q>")), Rep::ZeroOrMore))
        )));
        assert!(matches_zero_length(&PathAst::Alt(
            Box::new(pred("<p>")),
            Box::new(PathAst::Rep(Box::new(pred("<q>")), Rep::ZeroOrMore))
        )));
        assert!(!matches_zero_length(&pred("<p>")));
        assert!(!matches_zero_length(&PathAst::NegatedSet(vec![], false)));

        assert!(
            bind_self_const(&ctx, &PatternTerm::Const("<absent>".into()), &x, "<absent>").is_some()
        );
        assert!(bind_self_const(&ctx, &x, &x, "<absent>").is_some());
        assert!(
            bind_self_const(&ctx, &PatternTerm::Const("<other>".into()), &x, "<absent>").is_none()
        );
        assert!(
            bind_self_const(&ctx, &PatternTerm::Var("missing".into()), &x, "<absent>").is_none()
        );
    }

    /// A join drives a path from the rows of the other side only when that
    /// changes the walk. With a constant subject each row would walk the same
    /// closure again (journal cards: 923 walks, 41 s), so the path is
    /// evaluated once.
    #[test]
    fn a_path_with_a_constant_subject_is_not_driven_per_row() {
        use crate::bgp::TriplePattern;
        use crate::sparql::eval::path_endpoint_bound;
        use crate::sparql::Plan;
        let rete = fixture();
        let ctx = context(&rete);
        let x = PatternTerm::Var("x".into());
        let y = PatternTerm::Var("y".into());
        let a = PatternTerm::Const("<A>".into());
        let binds_y = Plan::Bgp(vec![TriplePattern {
            s: y.clone(),
            p: PatternTerm::Const("<q>".into()),
            o: PatternTerm::Var("z".into()),
        }]);
        let binds_x = Plan::Bgp(vec![TriplePattern {
            s: x.clone(),
            p: PatternTerm::Const("<q>".into()),
            o: PatternTerm::Var("z".into()),
        }]);
        // `<A> <p>+ ?y` joined with a side that binds ?y: evaluated once.
        assert!(!path_endpoint_bound(&ctx, &binds_y, &a, &y));
        // `?x <p>+ <A>` joined with a side that binds ?x: a forward walk from
        // each ?x replaces the backward walk from <A>.
        assert!(path_endpoint_bound(&ctx, &binds_x, &x, &a));
        // `?x <p>+ ?y`: driven from either bound end.
        assert!(path_endpoint_bound(&ctx, &binds_y, &x, &y));
        assert!(path_endpoint_bound(&ctx, &binds_x, &x, &y));
    }

    /// With both endpoints unbound, the search from the first-step nodes
    /// gives the rows of a search from every node.
    #[test]
    fn unbound_paths_start_from_first_steps_with_the_rows_of_every_node() {
        let rete = fixture();
        let ctx = context(&rete);
        let index = rete.default_index();
        let x = PatternTerm::Var("x".into());
        let y = PatternTerm::Var("y".into());
        let rep = |a: PathAst, r: Rep| PathAst::Rep(Box::new(a), r);
        let seq = |a: PathAst, b: PathAst| PathAst::Seq(Box::new(a), Box::new(b));
        let alt = |a: PathAst, b: PathAst| PathAst::Alt(Box::new(a), Box::new(b));
        let inv = |n: &str| PathAst::Pred(n.to_string(), true);
        let paths = [
            pred("<p>"),
            pred("<absent>"),
            inv("<p>"),
            rep(pred("<p>"), Rep::OneOrMore),
            rep(inv("<p>"), Rep::OneOrMore),
            rep(pred("<absent>"), Rep::OneOrMore),
            rep(pred("<p>"), Rep::ZeroOrMore),
            rep(pred("<p>"), Rep::ZeroOrOne),
            rep(pred("<p>"), Rep::One),
            seq(pred("<r>"), pred("<p>")),
            seq(rep(pred("<r>"), Rep::ZeroOrMore), pred("<q>")),
            seq(
                rep(pred("<r>"), Rep::ZeroOrOne),
                rep(pred("<q>"), Rep::OneOrMore),
            ),
            seq(pred("<q>"), inv("<p>")),
            alt(pred("<q>"), pred("<r>")),
            alt(pred("<absent>"), inv("<q>")),
            rep(alt(pred("<q>"), pred("<r>")), Rep::OneOrMore),
            rep(seq(pred("<p>"), pred("<p>")), Rep::OneOrMore),
            PathAst::NegatedSet(vec!["<p>".into()], false),
            rep(
                PathAst::NegatedSet(vec!["<p>".into()], false),
                Rep::OneOrMore,
            ),
        ];
        let dict = rete.dictionary();
        for ast in &paths {
            let mut cache = AdjCache::new();
            let mut every = Vec::new();
            for start in 0..dict.node_count_u64() {
                for (e, n) in reach_counted(&ctx, index, ast, start, &mut cache) {
                    if let Some(b) = bind_pair(&ctx, &x, &y, start, e) {
                        push_n(&mut every, b, n);
                    }
                }
            }
            every.sort();
            assert_eq!(eval_path(&ctx, index, &x, ast, &y), every, "{ast:?}");
        }
        assert_eq!(
            first_steps(&ctx, index, &rep(pred("<p>"), Rep::OneOrMore)).map(|s| s.len()),
            Some(3)
        );
    }

    #[test]
    fn eval_path_covers_bound_unbound_reverse_and_absent_endpoint_cases() {
        let rete = fixture();
        let ctx = context(&rete);
        let index = rete.default_index();
        let x = PatternTerm::Var("x".into());
        let y = PatternTerm::Var("y".into());
        let p = pred("<p>");

        let forward = eval_path(&ctx, index, &PatternTerm::Const("<A>".into()), &p, &y);
        assert_eq!(forward.len(), 2);
        let exact = eval_path(
            &ctx,
            index,
            &PatternTerm::Const("<A>".into()),
            &p,
            &PatternTerm::Const("<B>".into()),
        );
        assert_eq!(exact.len(), 1);
        let no_exact = eval_path(
            &ctx,
            index,
            &PatternTerm::Const("<A>".into()),
            &p,
            &PatternTerm::Const("<D>".into()),
        );
        assert!(no_exact.is_empty());
        assert_eq!(
            eval_path(&ctx, index, &x, &p, &PatternTerm::Const("<B>".into())).len(),
            1
        );
        assert!(!eval_path(&ctx, index, &x, &p, &y).is_empty());
        assert!(eval_path(&ctx, index, &x, &p, &PatternTerm::Const("<absent>".into())).is_empty());

        let zero = PathAst::Rep(Box::new(p.clone()), Rep::ZeroOrMore);
        assert_eq!(
            eval_path(
                &ctx,
                index,
                &PatternTerm::Const("<absent>".into()),
                &zero,
                &y
            )
            .len(),
            1
        );
        assert_eq!(
            eval_path(
                &ctx,
                index,
                &x,
                &zero,
                &PatternTerm::Const("<absent>".into())
            )
            .len(),
            1
        );
        assert!(eval_path(&ctx, index, &PatternTerm::Const("<absent>".into()), &p, &y).is_empty());
    }
}
