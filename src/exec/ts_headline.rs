//! v2.60: `ts_headline` and `ts_rewrite` — ports of PG19
//! `src/backend/tsearch/wparser_def.c` (the `prsheadline` function:
//! `hlCover`, `mark_hl_words`, `mark_hl_fragments`,
//! `get_next_fragment`, `mark_fragment`), `src/backend/tsearch/
//! ts_parse.c` (`hlparsetext`, `generateHeadline`), and
//! `src/backend/utils/adt/tsquery_rewrite.c` (`findsubquery` /
//! `findeq` / `dofindsubquery` over the QTNode utilities in
//! `tsquery_util.c`: `QTNTernary`, `QTNSort`, `QTNEq`,
//! `QTNBinary`).
//!
//! Headline model: PG's headline parser emits *every* token of the
//! document (words, whitespace/punctuation "blank" tokens, tags,
//! entities, ...) into `HeadlineParsedText.words[]`. The existing
//! `exec::tsearch` tokenizer (`ts_tokenize`) only returns dictionary
//! tokens, so this file has its own headline tokenizer that mirrors
//! its decomposition (hyphenated wholes + parts, URLs, emails,
//! dotted hosts, ...) while also emitting the separator tokens the
//! headline selectors count endpoints against. Lexemes for single
//! tokens are obtained through the pub(crate) `text_to_tsvector`
//! (which runs the same dictionary chain), so stopword/stemmer
//! behavior is identical to `to_tsvector` by construction.
//!
//! Private helpers in `exec::tsearch` that are re-implemented
//! locally here (see the delivery report): `legacy_crc32`,
//! `qt_node_compare`, `phrase_output` / `phrase_combine`,
//! `dict_lexize` / `is_stopword` (worked around via
//! `text_to_tsvector`).

use super::tsearch::{TsConfig, assign_operand_ids, english_stem, text_to_tsvector, ts_cmp_str};
use super::*;
use crate::storage::{TsQueryNode, TsQueryVal};
use std::cmp::Ordering;

// ===========================================================================
// Shared: legacy CRC32 (PG's pg_crc32 legacy implementation, as used for
// QueryOperand.valcrc). Local copy of tsearch.rs's private
// `legacy_crc32`.
// ===========================================================================

fn legacy_crc32(data: &[u8]) -> u32 {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut crc = i as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    0xEDB8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
            }
            *e = crc;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = table[(((crc >> 24) ^ byte as u32) & 0xFF) as usize] ^ (crc << 8);
    }
    crc ^ 0xFFFF_FFFF
}

// ===========================================================================
// ts_rewrite (tsquery_rewrite.c + tsquery_util.c)
// ===========================================================================
//
// PG works on QTNode trees: n-ary operator nodes whose children are
// stored in polish order — child[0] is the subtree that follows the
// operator in the QueryItem array, i.e. the RIGHT subtree of our
// binary TsQueryNode, and child[1] is the LEFT subtree. (See
// QT2QTN/QTN2QT in tsquery_util.c and the polish-order convention
// documented on TsQueryVal.) We mirror that: TN children of binary
// operators are [right, left].

/// Operator codes (ts_type.h): OP_NOT=1, OP_AND=2, OP_OR=3,
/// OP_PHRASE=4.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TnOp {
    Not,
    And,
    Or,
    Phrase(u16),
}

impl TnOp {
    fn code(self) -> u8 {
        match self {
            TnOp::Not => 1,
            TnOp::And => 2,
            TnOp::Or => 3,
            TnOp::Phrase(_) => 4,
        }
    }
}

/// A QTNode analogue.
#[derive(Clone, Debug)]
enum Tn {
    Val {
        text: String,
        weight: u8,
        prefix: bool,
        nochange: bool,
    },
    Stop {
        nochange: bool,
    },
    Opr {
        op: TnOp,
        children: Vec<Tn>,
        nochange: bool,
    },
}

impl Tn {
    fn nochange(&self) -> bool {
        match self {
            Tn::Val { nochange, .. } | Tn::Stop { nochange } | Tn::Opr { nochange, .. } => {
                *nochange
            }
        }
    }

    fn set_nochange(&mut self) {
        match self {
            Tn::Val { nochange, .. } | Tn::Stop { nochange } | Tn::Opr { nochange, .. } => {
                *nochange = true;
            }
        }
    }

    fn clear_flags(&mut self) {
        match self {
            Tn::Val { nochange, .. } | Tn::Stop { nochange } => *nochange = false,
            Tn::Opr {
                nochange, children, ..
            } => {
                *nochange = false;
                for c in children {
                    c.clear_flags();
                }
            }
        }
    }

    fn is_opr(&self) -> bool {
        matches!(self, Tn::Opr { .. })
    }

    /// PG's QTNode.sign: for an operand, `1 << (valcrc % 32)`; for an
    /// operator, the OR of its children's signs.
    fn sign(&self) -> u32 {
        match self {
            Tn::Val { text, .. } => 1u32 << (legacy_crc32(text.as_bytes()) % 32),
            Tn::Stop { .. } => 0,
            Tn::Opr { children, .. } => children.iter().fold(0u32, |s, c| s | c.sign()),
        }
    }
}

/// TsQueryNode -> QTNode form (children in polish order: right, left).
fn to_tn(n: &TsQueryNode) -> Tn {
    match n {
        TsQueryNode::Val {
            text,
            weight,
            prefix,
            ..
        } => Tn::Val {
            text: text.clone(),
            weight: *weight,
            prefix: *prefix,
            nochange: false,
        },
        TsQueryNode::Stop => Tn::Stop { nochange: false },
        TsQueryNode::Not(c) => Tn::Opr {
            op: TnOp::Not,
            children: vec![to_tn(c)],
            nochange: false,
        },
        TsQueryNode::And(l, r) => Tn::Opr {
            op: TnOp::And,
            children: vec![to_tn(r), to_tn(l)],
            nochange: false,
        },
        TsQueryNode::Or(l, r) => Tn::Opr {
            op: TnOp::Or,
            children: vec![to_tn(r), to_tn(l)],
            nochange: false,
        },
        TsQueryNode::Phrase(l, r, d) => Tn::Opr {
            op: TnOp::Phrase(*d),
            children: vec![to_tn(r), to_tn(l)],
            nochange: false,
        },
    }
}

/// QTNode form (after QTNBinary) -> TsQueryNode: children[0] is the
/// right subtree, children[1] the left.
fn from_tn(n: Tn) -> TsQueryNode {
    match n {
        Tn::Val {
            text,
            weight,
            prefix,
            ..
        } => TsQueryNode::Val {
            text,
            weight,
            prefix,
            id: 0,
        },
        Tn::Stop { .. } => TsQueryNode::Stop,
        Tn::Opr { op, children, .. } => {
            let mut it = children.into_iter();
            match op {
                TnOp::Not => TsQueryNode::Not(Box::new(from_tn(it.next().unwrap()))),
                TnOp::And => {
                    let r = it.next().unwrap();
                    let l = it.next().unwrap();
                    TsQueryNode::And(Box::new(from_tn(l)), Box::new(from_tn(r)))
                }
                TnOp::Or => {
                    let r = it.next().unwrap();
                    let l = it.next().unwrap();
                    TsQueryNode::Or(Box::new(from_tn(l)), Box::new(from_tn(r)))
                }
                TnOp::Phrase(d) => {
                    let r = it.next().unwrap();
                    let l = it.next().unwrap();
                    TsQueryNode::Phrase(Box::new(from_tn(l)), Box::new(from_tn(r)), d)
                }
            }
        }
    }
}

/// PG's `QTNodeCompare` (tsquery_util.c), a local copy of the private
/// `qt_node_compare` in tsearch.rs adapted to the n-ary QTNode form:
/// node types compare larger-first (QI_OPR=2 > QI_VAL=1; QI_VALSTOP=3
/// sorts before both), operators by code larger-first, then child
/// count larger-first, then children in polish order, then phrase
/// distance larger-first. Operands compare by valcrc larger-first,
/// then by `tsCompareString`. Note, faithfully: operand weight and
/// prefix flags do NOT participate in the comparison.
fn qt_compare(a: &Tn, b: &Tn) -> Ordering {
    fn type_rank(n: &Tn) -> u8 {
        match n {
            Tn::Val { .. } => 1,
            Tn::Opr { .. } => 2,
            Tn::Stop { .. } => 3,
        }
    }
    match type_rank(a).cmp(&type_rank(b)) {
        Ordering::Equal => {}
        o => return o.reverse(),
    }
    match (a, b) {
        (Tn::Val { text: at, .. }, Tn::Val { text: bt, .. }) => {
            match (legacy_crc32(at.as_bytes()) as i32).cmp(&(legacy_crc32(bt.as_bytes()) as i32)) {
                Ordering::Equal => ts_cmp_str(at.as_bytes(), bt.as_bytes()),
                o => o.reverse(),
            }
        }
        (Tn::Stop { .. }, Tn::Stop { .. }) => Ordering::Equal,
        (
            Tn::Opr {
                op: ao,
                children: ac,
                ..
            },
            Tn::Opr {
                op: bo,
                children: bc,
                ..
            },
        ) => {
            match ao.code().cmp(&bo.code()) {
                Ordering::Equal => {}
                o => return o.reverse(),
            }
            match ac.len().cmp(&bc.len()) {
                Ordering::Equal => {}
                o => return o.reverse(),
            }
            for (x, y) in ac.iter().zip(bc.iter()) {
                match qt_compare(x, y) {
                    Ordering::Equal => {}
                    o => return o,
                }
            }
            if let (TnOp::Phrase(ad), TnOp::Phrase(bd)) = (ao, bo) {
                match ad.cmp(bd) {
                    Ordering::Equal => {}
                    o => return o.reverse(),
                }
            }
            Ordering::Equal
        }
        _ => Ordering::Equal,
    }
}

/// PG's `QTNEq`: sign containment both ways, then QTNodeCompare == 0.
fn qt_eq(a: &Tn, b: &Tn) -> bool {
    let sign = a.sign() & b.sign();
    if !(sign == a.sign() && sign == b.sign()) {
        return false;
    }
    qt_compare(a, b) == Ordering::Equal
}

/// PG's `QTNSort`: recursively sort children of every operator node
/// except PHRASE nodes.
fn qt_sort(n: &mut Tn) {
    if let Tn::Opr { op, children, .. } = n {
        for c in children.iter_mut() {
            qt_sort(c);
        }
        if children.len() > 1 && !matches!(op, TnOp::Phrase(_)) {
            children.sort_by(|x, y| qt_compare(x, y));
        }
    }
}

/// PG's `QTNTernary`: flatten nested AND/OR nodes of the same
/// operator into n-ary nodes (children first, then this node).
fn qt_ternary(n: &mut Tn) {
    let op = match n {
        Tn::Opr { op, children, .. } => {
            for c in children.iter_mut() {
                qt_ternary(c);
            }
            *op
        }
        _ => return,
    };
    if !matches!(op, TnOp::And | TnOp::Or) {
        return;
    }
    if let Tn::Opr { children, .. } = n {
        let mut i = 0;
        while i < children.len() {
            let splice = matches!(&children[i], Tn::Opr { op: cop, .. } if *cop == op);
            if splice {
                let inner = match children.remove(i) {
                    Tn::Opr { children: ic, .. } => ic,
                    _ => unreachable!(),
                };
                let cnt = inner.len();
                for (k, c) in inner.into_iter().enumerate() {
                    children.insert(i + k, c);
                }
                i += cnt;
            } else {
                i += 1;
            }
        }
    }
}

/// PG's `QTNBinary`: fold n-ary nodes back to binary, repeatedly
/// combining children[0] and children[1] into a new intermediate node
/// that becomes children[0], with the last child moved to children[1].
fn qt_binary(n: &mut Tn) {
    if let Tn::Opr { op, children, .. } = n {
        for c in children.iter_mut() {
            qt_binary(c);
        }
        while children.len() > 2 {
            let op = *op;
            let c1 = children.remove(1);
            let c0 = children.remove(0);
            let nn = Tn::Opr {
                op,
                children: vec![c0, c1],
                nochange: false,
            };
            let last = children.pop().unwrap();
            children.insert(0, nn);
            children.insert(1, last);
        }
    }
}

/// PG's `findeq`: if `node` equals `ex`, replace it with a copy of
/// `subs` (or delete it when `subs` is None); if `ex` matches a subset
/// of an AND/OR node's children, collapse those children out and
/// insert the substitution. Returns None for a deleted node.
fn findeq(node: Tn, ex: &Tn, subs: Option<&Tn>, isfind: &mut bool) -> Option<Tn> {
    // Can't match unless signature matches and node type matches.
    if (node.sign() & ex.sign()) != ex.sign() {
        return Some(node);
    }
    let same_kind = matches!(
        (&node, ex),
        (Tn::Val { .. }, Tn::Val { .. })
            | (Tn::Stop { .. }, Tn::Stop { .. })
            | (Tn::Opr { .. }, Tn::Opr { .. })
    );
    if !same_kind {
        return Some(node);
    }
    // Ignore nodes marked NOCHANGE, too.
    if node.nochange() {
        return Some(node);
    }
    // Decide the outcome using shared borrows, then apply it to the
    // owned node.
    enum Decision {
        Unchanged,
        Replace,
        Subset(Vec<bool>),
    }
    let decision = match (&node, ex) {
        (
            Tn::Opr {
                op: nop,
                children: nch,
                ..
            },
            Tn::Opr {
                op: eop,
                children: ech,
                ..
            },
        ) => {
            if nop != eop {
                Decision::Unchanged
            } else if nch.len() == ech.len() {
                if qt_eq(&node, ex) {
                    Decision::Replace
                } else {
                    Decision::Unchanged
                }
            } else if nch.len() > ech.len() && !ech.is_empty() {
                // AND/OR subset match (NOT and PHRASE have fixed
                // child counts, so only AND/OR can reach here).
                debug_assert!(matches!(nop, TnOp::And | TnOp::Or));
                let mut matched = vec![false; nch.len()];
                let mut nmatched = 0usize;
                let (mut i, mut j) = (0usize, 0usize);
                while i < nch.len() && j < ech.len() {
                    match qt_compare(&nch[i], &ech[j]) {
                        Ordering::Equal => {
                            matched[i] = true;
                            nmatched += 1;
                            i += 1;
                            j += 1;
                        }
                        Ordering::Less => i += 1,
                        Ordering::Greater => break,
                    }
                }
                if nmatched == ech.len() {
                    Decision::Subset(matched)
                } else {
                    Decision::Unchanged
                }
            } else {
                Decision::Unchanged
            }
        }
        (Tn::Val { .. }, Tn::Val { .. }) | (Tn::Stop { .. }, Tn::Stop { .. }) => {
            // C checks valcrc equality first; QTNEq subsumes it via
            // the sign test plus compare, but keep the explicit check
            // for fidelity.
            let crc_ok = match (&node, ex) {
                (Tn::Val { text: nt, .. }, Tn::Val { text: et, .. }) => {
                    legacy_crc32(nt.as_bytes()) == legacy_crc32(et.as_bytes())
                }
                _ => true,
            };
            if crc_ok && qt_eq(&node, ex) {
                Decision::Replace
            } else {
                Decision::Unchanged
            }
        }
        _ => Decision::Unchanged,
    };
    match decision {
        Decision::Unchanged => Some(node),
        Decision::Replace => {
            *isfind = true;
            match subs {
                Some(s) => {
                    let mut c = s.clone();
                    c.set_nochange();
                    Some(c)
                }
                None => None,
            }
        }
        Decision::Subset(matched) => {
            let mut node = node;
            if let Tn::Opr { children, .. } = &mut node {
                let old = std::mem::take(children);
                let mut kept: Vec<Tn> = old
                    .into_iter()
                    .enumerate()
                    .filter(|(k, _)| !matched[*k])
                    .map(|(_, c)| c)
                    .collect();
                if let Some(s) = subs {
                    let mut c = s.clone();
                    c.set_nochange();
                    kept.push(c);
                }
                *children = kept;
            }
            // Re-sort the node (see the C comment: needed to keep
            // results the same as the regression tests expect).
            qt_sort(&mut node);
            *isfind = true;
            Some(node)
        }
    }
}

/// PG's `dofindsubquery`: match at the root, else recurse into
/// children, dropping deleted subtrees and simplifying operator
/// nodes left with zero or one child (except NOT, which keeps its
/// single child).
fn dofindsubquery(root: Tn, ex: &Tn, subs: Option<&Tn>, isfind: &mut bool) -> Option<Tn> {
    let mut root = findeq(root, ex, subs, isfind)?;
    if !root.nochange() && root.is_opr() {
        let (op, old) = match &mut root {
            Tn::Opr { op, children, .. } => (*op, std::mem::take(children)),
            _ => unreachable!(),
        };
        let mut kept: Vec<Tn> = Vec::with_capacity(old.len());
        for c in old {
            if let Some(nc) = dofindsubquery(c, ex, subs, isfind) {
                kept.push(nc);
            }
        }
        if kept.is_empty() {
            return None;
        }
        if kept.len() == 1 && op != TnOp::Not {
            return Some(kept.into_iter().next().unwrap());
        }
        if let Tn::Opr { children, .. } = &mut root {
            *children = kept;
        }
    }
    Some(root)
}

/// One findsubquery pass over an already ternary'd + sorted tree.
fn findsubquery(root: Tn, ex: &Tn, subs: Option<&Tn>) -> Option<Tn> {
    let mut isfind = false;
    dofindsubquery(root, ex, subs, &mut isfind)
}

/// Prepare a query tree the way tsquery_rewrite does: QTNTernary +
/// QTNSort. The substitute tree is NOT ternary'd or sorted in C.
fn prepare_tree(q: &TsQueryVal) -> Option<Tn> {
    let mut t = to_tn(q.root.as_ref()?);
    qt_ternary(&mut t);
    qt_sort(&mut t);
    Some(t)
}

fn finish_tree(tree: Option<Tn>) -> TsQueryVal {
    match tree {
        None => TsQueryVal { root: None },
        Some(mut t) => {
            qt_binary(&mut t);
            let mut q = TsQueryVal {
                root: Some(from_tn(t)),
            };
            assign_operand_ids(&mut q);
            q
        }
    }
}

/// Pure `ts_rewrite(query, target, substitute)` per tsquery_rewrite.c:
/// substitute every occurrence of `target` in `q` with `subst` (an
/// empty `subst` deletes the matched subtrees). An empty query or an
/// empty target returns `q` unchanged.
pub(crate) fn ts_rewrite_query(
    q: &TsQueryVal,
    target: &TsQueryVal,
    subst: &TsQueryVal,
) -> TsQueryVal {
    if q.root.is_none() || target.root.is_none() {
        return q.clone();
    }
    let tree = prepare_tree(q).unwrap();
    let ex = prepare_tree(target).unwrap();
    let subs = subst.root.as_ref().map(to_tn);
    finish_tree(findsubquery(tree, &ex, subs.as_ref()))
}

/// Apply a list of (target, substitute) pairs in order — the SPI form
/// of ts_rewrite (tsquery_rewrite_query): after each successful pass
/// the tree's NOCHANGE flags are cleared and it is re-ternary'd and
/// re-sorted for the next pair. Pairs with an empty target are
/// skipped; a pair whose substitute is empty deletes matches.
pub(crate) fn ts_rewrite_pairs(q: &TsQueryVal, pairs: &[(TsQueryVal, TsQueryVal)]) -> TsQueryVal {
    if q.root.is_none() {
        return q.clone();
    }
    let mut tree = prepare_tree(q);
    for (target, subst) in pairs {
        let Some(cur) = tree.take() else { break };
        if target.root.is_none() {
            tree = Some(cur);
            continue;
        }
        let ex = prepare_tree(target).unwrap();
        let subs = subst.root.as_ref().map(to_tn);
        tree = findsubquery(cur, &ex, subs.as_ref());
        if let Some(t) = tree.as_mut() {
            // Ready the tree for another pass.
            t.clear_flags();
            qt_ternary(t);
            qt_sort(t);
        }
    }
    finish_tree(tree)
}

// ===========================================================================
// ts_headline (wparser_def.c prsheadline + ts_parse.c hlparsetext /
// generateHeadline)
// ===========================================================================

// Parser token types (wparser_def.c).
const T_ASCIIWORD: u8 = 1;
const T_WORD: u8 = 2;
const T_NUMWORD: u8 = 3;
const T_EMAIL: u8 = 4;
const T_URL: u8 = 5;
const T_HOST: u8 = 6;
const T_SCIENTIFIC: u8 = 7;
const T_VERSION: u8 = 8;
const T_NUMPARTHWORD: u8 = 9;
const T_PARTHWORD: u8 = 10;
const T_ASCIIPARTHWORD: u8 = 11;
const T_SPACE: u8 = 12;
const T_TAG: u8 = 13;
const T_PROTOCOL: u8 = 14;
const T_NUMHWORD: u8 = 15;
const T_ASCIIHWORD: u8 = 16;
const T_HWORD: u8 = 17;
const T_URLPATH: u8 = 18;
const T_FILEPATH: u8 = 19;
const T_DECIMAL: u8 = 20;
const T_SIGNEDINT: u8 = 21;
const T_UNSIGNEDINT: u8 = 22;
const T_XMLENTITY: u8 = 23;

/// TS_IDIGNORE: token types that consume no lexeme position and are
/// never dictionary-lexized.
fn ts_idignore(t: u8) -> bool {
    matches!(t, T_TAG | T_PROTOCOL | T_SPACE | T_XMLENTITY)
}

/// HLIDREPLACE (in non-HighlightAll marking).
fn hlidreplace(t: u8) -> bool {
    t == T_TAG
}

/// HLIDSKIP.
fn hlidskip(t: u8) -> bool {
    matches!(t, T_URL | T_NUMHWORD | T_ASCIIHWORD | T_HWORD)
}

/// NONWORDTOKEN.
fn nonwordtoken(t: u8) -> bool {
    t == T_SPACE || hlidreplace(t) || hlidskip(t)
}

/// NOENDTOKEN.
fn noendtoken(t: u8) -> bool {
    nonwordtoken(t)
        || matches!(
            t,
            T_SCIENTIFIC | T_VERSION | T_DECIMAL | T_SIGNEDINT | T_UNSIGNEDINT
        )
        || ts_idignore(t)
}

/// One HeadlineWordEntry analogue. PG replicates an entry when it
/// matches several query operands (the copies are `repeated`); here
/// `items` holds every matching operand id and the entry itself plays
/// the role of the first (non-repeated) copy, which is the only one
/// that is output or counts as interesting.
#[derive(Clone, Debug)]
struct HlWord {
    /// Exact document text of this token (for hyphen parts after the
    /// first, the text includes the leading '-'; for URL parts it is
    /// the host / path substring).
    text: String,
    typ: u8,
    /// Lexeme position (tsvector-style, 1-based); 0 for ignored
    /// token types.
    pos: i32,
    /// Ids of query operands this token's lexeme matches.
    items: Vec<u32>,
    selected: bool,
    in_frag: bool,
    replace: bool,
    skip: bool,
}

impl HlWord {
    fn new(text: String, typ: u8) -> Self {
        HlWord {
            text,
            typ,
            pos: 0,
            items: Vec::new(),
            selected: false,
            in_frag: false,
            replace: false,
            skip: false,
        }
    }
    /// INTERESTINGWORD: non-repeated search term (our entries are
    /// never the repeated copies).
    fn interesting(&self) -> bool {
        !self.items.is_empty()
    }
    /// Byte length, as in PG's HeadlineWordEntry.len.
    fn len(&self) -> i32 {
        self.text.len() as i32
    }
}

/// BADENDPOINT(j).
fn badendpoint(words: &[HlWord], j: i32, shortword: i32) -> bool {
    if j < 0 {
        // PG reads prs->words[-1] in one comparison when no headline
        // has been adopted yet; in practice the adopting comparison
        // short-circuits before that matters except when the first
        // cover has poslen == 0, which cannot happen (a cover
        // contains at least one interesting word). Treat as bad.
        return true;
    }
    let w = &words[j as usize];
    (noendtoken(w.typ) || w.len() <= shortword) && !w.interesting()
}

/// The dictionary result for one single-token segment, obtained via
/// `text_to_tsvector` so it matches `to_tsvector` exactly: the
/// segment must tokenize to exactly one dictionary token (all
/// segment kinds produced below do). Zero entries means a stopword
/// (or unmapped token); the lexeme is the single entry's text.
fn segment_lexeme(dict_text: &str, cfg: TsConfig) -> Option<String> {
    let v = text_to_tsvector(dict_text, cfg);
    match v.entries.len() {
        0 => None,
        1 => Some(v.entries.into_iter().next().unwrap().0),
        // Should not happen for our segment shapes; take the entry
        // equal to the lowercased input if present, else the first.
        _ => Some(v.entries.into_iter().next().unwrap().0),
    }
}

/// Same result as `segment_lexeme`, without re-discovering the
/// token's dictionary-chain type: the caller (`hl_tokenize`) already
/// classified `dict_text` as `typ` (the same taxonomy `ts_tokenize`
/// would independently reclassify it into), so this looks the chain
/// up directly and lexizes the one known token -- skipping
/// `text_to_tsvector`'s re-tokenize (`ts_tokenize`) and its
/// `build_tsvector` sort/merge, both pointless on an already-split
/// single word. Thesaurus chains can consume *following* tokens
/// (`super::tsearch::thesaurus_match`), which isn't available from a
/// lone word here, so those fall back to the general path.
fn segment_lexeme_typed(dict_text: &str, typ: u8, cfg: &TsConfig) -> Option<String> {
    let chain = cfg.cfg.chain(typ as i32);
    if super::tsearch::chain_has_thesaurus(chain) {
        return segment_lexeme(dict_text, cfg.clone());
    }
    let mut candidates: Vec<String> = super::tsearch::chain_lexize(chain, dict_text)
        .into_iter()
        .flatten()
        .map(|(lex, _)| lex)
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(|a, b| ts_cmp_str(a.as_bytes(), b.as_bytes()));
    candidates.dedup();
    candidates.into_iter().next()
}

/// Classify a hyphen-free, symbol-free component the way
/// tsearch.rs's `classify_component` + the wparser type taxonomy do:
/// returns (token type, wordy).
fn classify_component_hl(s: &str) -> (u8, bool) {
    let has_digit = s.chars().any(|c| c.is_ascii_digit());
    let all_digit = !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let all_alpha = !s.is_empty() && s.chars().all(|c| c.is_alphabetic());
    let ascii = s.is_ascii();
    let typ = if all_digit {
        T_UNSIGNEDINT
    } else if has_digit {
        T_NUMWORD
    } else if all_alpha && ascii {
        T_ASCIIWORD
    } else if all_alpha {
        T_WORD
    } else {
        // Mixed letters and other word characters (e.g. apostrophe
        // remnants cannot occur; '_' splits earlier).
        T_NUMWORD
    };
    (typ, !has_digit)
}

/// Is `s` scientific notation (same test as tsearch.rs)?
fn is_scientific_hl(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let mut digits = false;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits = true;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if !digits || i >= b.len() || (b[i] != b'e' && b[i] != b'E') {
        return false;
    }
    i += 1;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    i == b.len() && i > start
}

/// A headline segment before lexeme assignment: raw text, token
/// type, and the text to feed the dictionary (differs from `text`
/// for hyphen parts after the first, whose text carries the '-').
struct HlSeg {
    text: String,
    typ: u8,
    dict_text: Option<String>,
    wordy: bool,
}

fn seg(text: String, typ: u8, dict_text: Option<String>, wordy: bool) -> HlSeg {
    HlSeg {
        text,
        typ,
        dict_text,
        wordy,
    }
}

/// Decompose one maximal run of word/symbol characters into
/// segments, mirroring tsearch.rs's `emit_run`.
fn emit_run_hl(run: &str, out: &mut Vec<HlSeg>) {
    let mut r = run.trim_matches(|c| c == '.' || c == '-');
    // Trimming removed characters are separators in PG too (leading/
    // trailing '.' and '-' form blank tokens); emit them as such.
    // (The leading run of trimmed chars:)
    let lead_len = run.len() - run.trim_start_matches(|c| c == '.' || c == '-').len();
    if lead_len > 0 {
        out.push(seg(run[..lead_len].to_string(), T_SPACE, None, false));
    }
    let trail_len = run.len() - run.trim_end_matches(|c| c == '.' || c == '-').len();
    let trail = if trail_len > 0 {
        Some(run[run.len() - trail_len..].to_string())
    } else {
        None
    };
    if r.len() > 1 && r.starts_with('/') {
        out.push(seg(r.to_string(), T_FILEPATH, Some(r.to_string()), false));
        if let Some(t) = trail {
            out.push(seg(t, T_SPACE, None, false));
        }
        return;
    }
    r = r.trim_start_matches('/');
    if r.is_empty() {
        if let Some(t) = trail {
            out.push(seg(t, T_SPACE, None, false));
        }
        return;
    }
    let finish = |out: &mut Vec<HlSeg>, trail: &Option<String>| {
        if let Some(t) = trail {
            out.push(seg(t.clone(), T_SPACE, None, false));
        }
    };
    // Email.
    if let Some(at) = r.find('@') {
        let (local, domain) = (&r[..at], &r[at + 1..]);
        let tld = domain.rsplit('.').next().unwrap_or("");
        if !local.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && tld.len() >= 2
            && tld.chars().all(|c| c.is_alphabetic())
        {
            out.push(seg(r.to_string(), T_EMAIL, Some(r.to_string()), false));
            finish(out, &trail);
            return;
        }
        let parts: Vec<&str> = r.split('@').collect();
        for (k, part) in parts.iter().enumerate() {
            if k > 0 {
                out.push(seg("@".to_string(), T_SPACE, None, false));
            }
            if !part.is_empty() {
                emit_run_hl(part, out);
            }
        }
        finish(out, &trail);
        return;
    }
    if r.contains('_') {
        let parts: Vec<&str> = r.split('_').collect();
        for (k, part) in parts.iter().enumerate() {
            if k > 0 {
                out.push(seg("_".to_string(), T_SPACE, None, false));
            }
            if !part.is_empty() {
                emit_run_hl(part, out);
            }
        }
        finish(out, &trail);
        return;
    }
    if r.contains('-') {
        let parts: Vec<&str> = r.split('-').filter(|p| !p.is_empty()).collect();
        if parts.len() >= 2 {
            let mut any_nonword = false;
            let mut part_typs = Vec::with_capacity(parts.len());
            for p in &parts {
                let (typ, wordy) = classify_component_hl(p);
                any_nonword |= !wordy;
                part_typs.push((typ, wordy));
            }
            if any_nonword {
                // PG (wparser_def.c, mirrored by tsearch.rs emit_run):
                // if any part is numeric there is NO whole token; a
                // purely numeric part after the first carries its
                // '-' sign as an int/float token (1772-1834 parses
                // as uint 1772, int -1834).
                for (k, p) in parts.iter().enumerate() {
                    let (typ, wordy) = part_typs[k];
                    let numeric =
                        !p.is_empty() && p.chars().all(|c| c.is_ascii_digit() || c == '.');
                    if k > 0 && numeric {
                        let text = format!("-{p}");
                        let ty = if p.contains('.') {
                            T_DECIMAL
                        } else {
                            T_SIGNEDINT
                        };
                        out.push(seg(text.clone(), ty, Some(text), false));
                    } else {
                        out.push(seg(p.to_string(), typ, Some(p.to_string()), wordy));
                    }
                }
                finish(out, &trail);
                return;
            }
            let whole_typ = if parts.iter().any(|p| p.chars().any(|c| c.is_ascii_digit())) {
                T_NUMHWORD
            } else if r.is_ascii() {
                T_ASCIIHWORD
            } else {
                T_HWORD
            };
            out.push(seg(
                r.to_string(),
                whole_typ,
                Some(r.to_string()),
                !any_nonword,
            ));
            for (k, p) in parts.iter().enumerate() {
                let (typ, wordy) = part_typs[k];
                let ptyp = if typ == T_UNSIGNEDINT || typ == T_NUMWORD {
                    T_NUMPARTHWORD
                } else if p.is_ascii() {
                    T_ASCIIPARTHWORD
                } else {
                    T_PARTHWORD
                };
                let text = if k == 0 {
                    p.to_string()
                } else {
                    format!("-{p}")
                };
                out.push(seg(text, ptyp, Some(p.to_string()), wordy));
            }
            finish(out, &trail);
            return;
        }
        r = parts.first().copied().unwrap_or("");
        if r.is_empty() {
            finish(out, &trail);
            return;
        }
    }
    if r.contains(':') {
        let parts: Vec<&str> = r.split(':').collect();
        for (k, part) in parts.iter().enumerate() {
            if k > 0 {
                out.push(seg(":".to_string(), T_SPACE, None, false));
            }
            if !part.is_empty() {
                emit_run_hl(part, out);
            }
        }
        finish(out, &trail);
        return;
    }
    if r.contains('.') || r.contains('/') {
        let digits_dots = r.chars().all(|c| c.is_ascii_digit() || c == '.');
        if digits_dots {
            let ndots = r.chars().filter(|&c| c == '.').count();
            let typ = if ndots >= 2 { T_VERSION } else { T_DECIMAL };
            out.push(seg(r.to_string(), typ, Some(r.to_string()), false));
            finish(out, &trail);
            return;
        }
        if is_scientific_hl(r) {
            out.push(seg(r.to_string(), T_SCIENTIFIC, Some(r.to_string()), false));
            finish(out, &trail);
            return;
        }
        out.push(seg(r.to_string(), T_HOST, Some(r.to_string()), false));
        finish(out, &trail);
        return;
    }
    if is_scientific_hl(r) {
        out.push(seg(r.to_string(), T_SCIENTIFIC, Some(r.to_string()), false));
        finish(out, &trail);
        return;
    }
    let (typ, wordy) = classify_component_hl(r);
    out.push(seg(r.to_string(), typ, Some(r.to_string()), wordy));
    finish(out, &trail);
}

/// Tokenize the document the way hlparsetext does: every parser
/// token becomes a word entry; dictionary tokens get sequential
/// lexeme positions and query-operand matches (`hlfinditem`: lexeme
/// equality, or prefix match for `:*` operands; weights ignored).
fn hl_tokenize(doc: &str, cfg: TsConfig, operands: &[(u32, String, bool)]) -> Vec<HlWord> {
    let w: Vec<char> = doc.chars().collect();
    let n = w.len();
    let mut segs: Vec<HlSeg> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let c = w[i];
        if c.is_whitespace() {
            let mut j = i;
            while j < n && w[j].is_whitespace() {
                j += 1;
            }
            let text: String = w[i..j].iter().collect();
            segs.push(seg(text, T_SPACE, None, false));
            i = j;
            continue;
        }
        if c == '<' && i + 1 < n && (w[i + 1].is_alphabetic() || w[i + 1] == '/' || w[i + 1] == '!')
        {
            // TAG token (including <!-- comment -->).
            let text: String = w[i..].iter().collect();
            let end = if text.starts_with("<!--") {
                match text.find("-->") {
                    // Byte offset of "-->" -> char index.
                    Some(p) => i + text[..p].chars().count() + 3,
                    None => n,
                }
            } else {
                let mut j = i;
                while j < n && w[j] != '>' {
                    j += 1;
                }
                if j < n { j + 1 } else { j }
            };
            let text: String = w[i..end].iter().collect();
            segs.push(seg(text, T_TAG, None, false));
            i = end;
            continue;
        }
        if c == '&' {
            let mut j = i + 1;
            while j < n && j - i <= 12 && (w[j].is_alphanumeric() || w[j] == '#') {
                j += 1;
            }
            if j < n && w[j] == ';' && j > i + 1 {
                let text: String = w[i..=j].iter().collect();
                segs.push(seg(text, T_XMLENTITY, None, false));
                i = j + 1;
                continue;
            }
            segs.push(seg("&".to_string(), T_SPACE, None, false));
            i += 1;
            continue;
        }
        let is_word_char = |ch: char| ch.is_alphanumeric() || ch == '_';
        if is_word_char(c) || ((c == '+' || c == '-') && i + 1 < n && w[i + 1].is_ascii_digit()) {
            // URL with protocol?
            let mut j = i;
            while j < n && is_word_char(w[j]) {
                j += 1;
            }
            if j + 2 < n && w[j] == ':' && w[j + 1] == '/' && w[j + 2] == '/' {
                let proto: String = w[i..j + 3].iter().collect();
                segs.push(seg(proto, T_PROTOCOL, None, false));
                let mut k = j + 3;
                while k < n && !w[k].is_whitespace() {
                    k += 1;
                }
                let url: String = w[j + 3..k].iter().collect();
                if !url.is_empty() {
                    let (host, path) = match url.find('/') {
                        Some(p) => (url[..p].to_string(), url[p..].to_string()),
                        None => (url.clone(), String::new()),
                    };
                    if path.len() > 1 {
                        segs.push(seg(url.clone(), T_URL, Some(url), false));
                        segs.push(seg(host.clone(), T_HOST, Some(host), false));
                        segs.push(seg(path.clone(), T_URLPATH, Some(path), false));
                    } else if !host.is_empty() {
                        segs.push(seg(host.clone(), T_HOST, Some(host), false));
                    }
                }
                i = k;
                continue;
            }
            let mut k = if c == '+' || c == '-' { i + 1 } else { i };
            while k < n
                && (is_word_char(w[k]) || matches!(w[k], '.' | '-' | '/' | ':' | '@' | '~' | '%'))
            {
                k += 1;
            }
            let run: String = w[i..k].iter().collect();
            let signed = run.starts_with('+') || run.starts_with('-');
            if signed && run[1..].chars().all(|ch| ch.is_ascii_digit()) && run.len() > 1 {
                segs.push(seg(run.clone(), T_SIGNEDINT, Some(run), false));
            } else {
                emit_run_hl(&run, &mut segs);
            }
            i = k;
            continue;
        }
        // Any other punctuation is a blank token.
        segs.push(seg(c.to_string(), T_SPACE, None, false));
        i += 1;
    }

    // Assign positions and query matches.
    let mut words: Vec<HlWord> = Vec::with_capacity(segs.len());
    let mut pos: i32 = 0;
    for s in segs {
        let mut hw = HlWord::new(s.text.clone(), s.typ);
        if let Some(dict_text) = &s.dict_text {
            if !ts_idignore(s.typ) {
                pos += 1;
                hw.pos = pos;
                // Dictionary lexeme for this token. For wordy english
                // tokens this is the stem (or None for a stopword);
                // the text_to_tsvector route reproduces the exact
                // chain, except for multi-token inputs, which our
                // segments never are — except the hyphenated whole,
                // whose dict result we compute directly.
                let lexeme = if s.typ == T_NUMHWORD || s.typ == T_ASCIIHWORD || s.typ == T_HWORD {
                    // Hyphenated whole: tsvector tokenization would
                    // also emit the parts; compute the whole's own
                    // lexeme directly (it is never a stopword, since
                    // stopwords contain no '-').
                    if cfg.is_simple() {
                        Some(dict_text.to_lowercase())
                    } else if s.wordy {
                        Some(english_stem(&dict_text.to_lowercase()))
                    } else {
                        Some(dict_text.to_lowercase())
                    }
                } else {
                    segment_lexeme_typed(dict_text, s.typ, &cfg)
                };
                if let Some(lex) = lexeme {
                    for (oid, otext, prefix) in operands.iter() {
                        let matched = if *prefix {
                            lex.starts_with(otext.as_str())
                        } else {
                            lex == *otext
                        };
                        if matched {
                            hw.items.push(*oid);
                        }
                    }
                }
            }
        }
        words.push(hw);
    }
    words
}

// ---------------------------------------------------------------------------
// Phrase execution over headline words (TS_phrase_execute /
// TS_execute with checkcondition_HL)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct PData {
    /// End positions of matches (lexeme positions).
    pos: Vec<i32>,
    width: i32,
    negate: bool,
}

const TSPO_BOTH: u8 = 1;
const TSPO_L_ONLY: u8 = 2;
const TSPO_R_ONLY: u8 = 4;

/// PG's `TS_phrase_output` (local copy of tsearch.rs's private
/// `phrase_output`, over i32 positions).
fn phrase_output_hl(l: &PData, r: &PData, emit: u8, loffset: i32, roffset: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let (mut li, mut ri) = (0usize, 0usize);
    loop {
        let lpos = if li < l.pos.len() {
            l.pos[li] + loffset
        } else {
            if emit & TSPO_R_ONLY == 0 {
                break;
            }
            i32::MAX
        };
        let rpos = if ri < r.pos.len() {
            r.pos[ri] + roffset
        } else {
            if emit & TSPO_L_ONLY == 0 {
                break;
            }
            i32::MAX
        };
        let mut output = 0i32;
        if lpos < rpos {
            if emit & TSPO_L_ONLY != 0 {
                output = lpos;
            }
            li += 1;
        } else if lpos == rpos {
            if emit & TSPO_BOTH != 0 {
                output = rpos;
            }
            li += 1;
            ri += 1;
        } else {
            if emit & TSPO_R_ONLY != 0 {
                output = rpos;
            }
            ri += 1;
        }
        if output > 0 {
            out.push(output);
        }
        if li >= l.pos.len() && ri >= r.pos.len() {
            break;
        }
    }
    out
}

/// checkcondition_HL in phrase mode for one operand over `words`:
/// the positions of all words matching the operand, in order,
/// strictly increasing (PG appends only when greater than the last).
fn operand_positions(words: &[HlWord], id: u32) -> Vec<i32> {
    let mut out: Vec<i32> = Vec::new();
    for w in words {
        if w.items.contains(&id) {
            if out.last().map(|&p| p < w.pos).unwrap_or(true) {
                out.push(w.pos);
            }
        }
    }
    out
}

/// TS_phrase_execute over headline words. Returns Some(data) for
/// TS_YES, None for TS_NO. (TS_MAYBE cannot arise: headline words
/// always carry positions.)
fn phrase_execute_hl(words: &[HlWord], n: &TsQueryNode) -> Option<PData> {
    match n {
        TsQueryNode::Val { id, .. } => {
            let pos = operand_positions(words, *id);
            if pos.is_empty() {
                None
            } else {
                Some(PData {
                    pos,
                    width: 0,
                    negate: false,
                })
            }
        }
        TsQueryNode::Stop => None,
        other => phrase_combine_hl(other, words),
    }
}

/// Port of tsearch.rs's private `phrase_combine` (PG's
/// TS_phrase_execute operator recursion), without the MAYBE cases.
fn phrase_combine_hl(n: &TsQueryNode, words: &[HlWord]) -> Option<PData> {
    match n {
        TsQueryNode::Not(child) => {
            match phrase_execute_hl(words, child) {
                None => {
                    // TS_NO -> YES with empty positions, negate set.
                    Some(PData {
                        pos: Vec::new(),
                        width: 0,
                        negate: true,
                    })
                }
                Some(mut data) => {
                    if !data.pos.is_empty() {
                        data.negate = !data.negate;
                        Some(data)
                    } else if data.negate {
                        data.negate = false;
                        None
                    } else {
                        Some(data)
                    }
                }
            }
        }
        TsQueryNode::And(l, r) | TsQueryNode::Or(l, r) | TsQueryNode::Phrase(l, r, _) => {
            let is_or = matches!(n, TsQueryNode::Or(..));
            let is_phrase = matches!(n, TsQueryNode::Phrase(..));
            let (ldata, rdata) = match (phrase_execute_hl(words, l), phrase_execute_hl(words, r)) {
                (Some(a), Some(b)) => (a, b),
                (a, b) => {
                    if is_or {
                        // One side YES, other NO: proceed with the
                        // YES side's data and a zero-width empty
                        // other side, per phrase_combine (which
                        // zeroes the NO side's width).
                        match (a, b) {
                            (Some(a), None) => (a, PData::default()),
                            (None, Some(b)) => (PData::default(), b),
                            _ => return None,
                        }
                    } else {
                        return None;
                    }
                }
            };
            let (loffset, roffset, width);
            if is_phrase {
                let dist = match n {
                    TsQueryNode::Phrase(_, _, d) => *d as i32,
                    _ => unreachable!(),
                };
                loffset = dist + rdata.width;
                roffset = 0;
                width = dist + ldata.width + rdata.width;
            } else {
                let maxwidth = ldata.width.max(rdata.width);
                loffset = maxwidth - ldata.width;
                roffset = maxwidth - rdata.width;
                width = maxwidth;
            }
            let mut data = PData {
                pos: Vec::new(),
                width,
                negate: false,
            };
            match (ldata.negate, rdata.negate) {
                (true, true) => {
                    let emit = if is_or {
                        TSPO_BOTH
                    } else {
                        TSPO_BOTH | TSPO_L_ONLY | TSPO_R_ONLY
                    };
                    data.pos = phrase_output_hl(&ldata, &rdata, emit, loffset, roffset);
                    data.negate = true;
                    Some(data)
                }
                (true, false) => {
                    if is_or {
                        data.pos = phrase_output_hl(&ldata, &rdata, TSPO_L_ONLY, loffset, roffset);
                        data.negate = true;
                        Some(data)
                    } else {
                        data.pos = phrase_output_hl(&ldata, &rdata, TSPO_R_ONLY, loffset, roffset);
                        if data.pos.is_empty() {
                            None
                        } else {
                            Some(data)
                        }
                    }
                }
                (false, true) => {
                    if is_or {
                        data.pos = phrase_output_hl(&ldata, &rdata, TSPO_R_ONLY, loffset, roffset);
                        data.negate = true;
                        Some(data)
                    } else {
                        data.pos = phrase_output_hl(&ldata, &rdata, TSPO_L_ONLY, loffset, roffset);
                        if data.pos.is_empty() {
                            None
                        } else {
                            Some(data)
                        }
                    }
                }
                (false, false) => {
                    let emit = if is_or {
                        TSPO_BOTH | TSPO_L_ONLY | TSPO_R_ONLY
                    } else {
                        TSPO_BOTH
                    };
                    data.pos = phrase_output_hl(&ldata, &rdata, emit, loffset, roffset);
                    if data.pos.is_empty() {
                        None
                    } else {
                        Some(data)
                    }
                }
            }
        }
        _ => unreachable!("phrase_combine_hl on operand"),
    }
}

/// TS_execute (boolean form) over a slice of headline words, with
/// checkcondition_HL semantics: an operand matches iff some word in
/// the slice carries it as an item; phrase subtrees go through
/// TS_phrase_execute.
fn ts_execute_hl(words: &[HlWord], n: &TsQueryNode) -> bool {
    match n {
        TsQueryNode::Val { id, .. } => words.iter().any(|w| w.items.contains(id)),
        TsQueryNode::Stop => false,
        TsQueryNode::Not(c) => !ts_execute_hl(words, c),
        TsQueryNode::And(l, r) => ts_execute_hl(words, l) && ts_execute_hl(words, r),
        TsQueryNode::Or(l, r) => ts_execute_hl(words, l) || ts_execute_hl(words, r),
        TsQueryNode::Phrase(..) => phrase_execute_hl(words, n).is_some(),
    }
}

/// TS_execute_locations over the whole document: Some(list of
/// per-term phrase data) on match, None on no match. The list may be
/// empty (e.g. a successful NOT).
fn ts_execute_locations(words: &[HlWord], n: &TsQueryNode) -> Option<Vec<PData>> {
    match n {
        TsQueryNode::Val { id, .. } => {
            let pos = operand_positions(words, *id);
            if pos.is_empty() {
                None
            } else {
                Some(vec![PData {
                    pos,
                    width: 0,
                    negate: false,
                }])
            }
        }
        TsQueryNode::Stop => None,
        TsQueryNode::Not(c) => {
            if ts_execute_locations(words, c).is_none() {
                Some(Vec::new())
            } else {
                None
            }
        }
        TsQueryNode::And(l, r) => {
            let mut ll = ts_execute_locations(words, l)?;
            let rl = ts_execute_locations(words, r)?;
            ll.extend(rl);
            Some(ll)
        }
        TsQueryNode::Or(l, r) => {
            let ll = ts_execute_locations(words, l);
            let rl = ts_execute_locations(words, r);
            match (ll, rl) {
                (None, None) => None,
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (Some(a), Some(b)) => {
                    if a.is_empty() {
                        return Some(b);
                    }
                    if b.is_empty() {
                        return Some(a);
                    }
                    let mut out = Vec::new();
                    for ld in &a {
                        for rd in &b {
                            out.push(PData {
                                pos: phrase_output_hl(
                                    ld,
                                    rd,
                                    TSPO_BOTH | TSPO_L_ONLY | TSPO_R_ONLY,
                                    0,
                                    0,
                                ),
                                width: ld.width.max(rd.width),
                                negate: false,
                            });
                        }
                    }
                    Some(out)
                }
            }
        }
        TsQueryNode::Phrase(..) => match phrase_execute_hl(words, n) {
            Some(data) => {
                if data.negate {
                    Some(Vec::new())
                } else {
                    Some(vec![data])
                }
            }
            None => None,
        },
    }
}

/// PG's `hlCover`: find the shortest word range at/after `*nextpos`
/// (a lexeme position) satisfying the query. On success sets
/// *nextpos for the next search and returns (first, last) word
/// indexes.
fn hl_cover(
    words: &[HlWord],
    query: &TsQueryNode,
    locations: &[PData],
    nextpos: &mut i32,
) -> Option<(i32, i32)> {
    let mut pos = *nextpos;
    loop {
        // For each AND'ed term, first occurrence at/after pos; pose
        // is the maximum of those (ending) positions.
        let mut pose: i32 = -1;
        for pdata in locations {
            let mut first = -1;
            for &p in &pdata.pos {
                if p >= pos {
                    first = p;
                    break;
                }
            }
            if first < 0 {
                return None;
            }
            if first > pose {
                pose = first;
            }
        }
        if pose < 0 {
            return None;
        }
        // For each term, last occurrence at/before pose; posb is the
        // minimum of those (starting) positions.
        let mut posb: i32 = i32::MAX - 1;
        for pdata in locations {
            let mut last = -1;
            for k in (0..pdata.pos.len()).rev() {
                let startp = pdata.pos[k] - pdata.width;
                if startp <= pose {
                    last = startp;
                    break;
                }
            }
            if last < posb {
                posb = last;
            }
        }
        posb = posb.max(pos);
        if posb <= pose {
            // Convert lexeme positions to word indexes.
            let mut idxb: i32 = -1;
            let mut idxe: i32 = -1;
            for (i, w) in words.iter().enumerate() {
                if w.items.is_empty() {
                    continue;
                }
                if idxb < 0 && w.pos >= posb {
                    idxb = i as i32;
                }
                if w.pos <= pose {
                    idxe = i as i32;
                } else {
                    break;
                }
            }
            if idxb >= 0 && idxe >= idxb {
                let slice = &words[idxb as usize..=idxe as usize];
                if ts_execute_hl(slice, query) {
                    *nextpos = posb + 1;
                    return Some((idxb, idxe));
                }
            }
        }
        pos = posb + 1;
    }
}

/// PG's `mark_fragment`.
fn mark_fragment(words: &mut [HlWord], highlightall: bool, startpos: i32, endpos: i32) {
    let mut i = startpos;
    while i <= endpos && i >= 0 && (i as usize) < words.len() {
        let w = &mut words[i as usize];
        if !w.items.is_empty() {
            w.selected = true;
        }
        if !highlightall {
            if hlidreplace(w.typ) {
                w.replace = true;
            } else if hlidskip(w.typ) {
                w.skip = true;
            }
        } else if hlidskip(w.typ) {
            w.skip = true;
        }
        w.in_frag = true;
        i += 1;
    }
}

/// PG's `get_next_fragment`.
fn get_next_fragment(
    words: &[HlWord],
    startpos: &mut i32,
    endpos: &mut i32,
    curlen: &mut i32,
    poslen: &mut i32,
    max_words: i32,
) {
    let mut i = *startpos;
    while i <= *endpos {
        *startpos = i;
        if words[i as usize].interesting() {
            break;
        }
        i += 1;
    }
    *curlen = 0;
    *poslen = 0;
    let mut i = *startpos;
    while i <= *endpos && *curlen < max_words {
        if !nonwordtoken(words[i as usize].typ) {
            *curlen += 1;
        }
        if words[i as usize].interesting() {
            *poslen += 1;
        }
        i += 1;
    }
    if *endpos > i {
        *endpos = i;
        let mut j = i;
        while j >= *startpos {
            *endpos = j;
            if words[j as usize].interesting() {
                break;
            }
            if !nonwordtoken(words[j as usize].typ) {
                *curlen -= 1;
            }
            j -= 1;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct CoverPos {
    startpos: i32,
    endpos: i32,
    poslen: i32,
    curlen: i32,
    chosen: bool,
    excluded: bool,
}

/// PG's `mark_hl_fragments` (MaxFragments > 0).
#[allow(clippy::too_many_arguments)]
fn mark_hl_fragments(
    words: &mut [HlWord],
    query: &TsQueryNode,
    locations: &[PData],
    highlightall: bool,
    shortword: i32,
    min_words: i32,
    max_words: i32,
    max_fragments: i32,
) {
    let mut covers: Vec<CoverPos> = Vec::new();
    let mut nextpos: i32 = 0;
    while let Some((p, q)) = hl_cover(words, query, locations, &mut nextpos) {
        let mut startpos = p;
        let mut endpos = q;
        while startpos <= endpos {
            let (mut curlen, mut poslen) = (0, 0);
            get_next_fragment(
                words,
                &mut startpos,
                &mut endpos,
                &mut curlen,
                &mut poslen,
                max_words,
            );
            covers.push(CoverPos {
                startpos,
                endpos,
                poslen,
                curlen,
                chosen: false,
                excluded: false,
            });
            startpos = endpos + 1;
            endpos = q;
        }
    }

    let mut num_f = 0;
    for _f in 0..max_fragments {
        let mut maxitems = 0;
        let mut minwords = i32::MAX;
        let mut min_i: i32 = -1;
        for (i, c) in covers.iter().enumerate() {
            if !c.chosen
                && !c.excluded
                && (maxitems < c.poslen || (maxitems == c.poslen && minwords > c.curlen))
            {
                maxitems = c.poslen;
                minwords = c.curlen;
                min_i = i as i32;
            }
        }
        if min_i < 0 {
            break;
        }
        let mi = min_i as usize;
        covers[mi].chosen = true;
        let mut startpos = covers[mi].startpos;
        let mut endpos = covers[mi].endpos;
        let mut curlen = covers[mi].curlen;
        if curlen < max_words {
            let maxstretch = (max_words - curlen) / 2;
            // Stretch the start.
            let mut stretch = 0;
            let mut posmarker = startpos;
            let mut i = startpos - 1;
            while i >= 0 && stretch < maxstretch && !words[i as usize].in_frag {
                if !nonwordtoken(words[i as usize].typ) {
                    curlen += 1;
                    stretch += 1;
                }
                posmarker = i;
                i -= 1;
            }
            let mut i = posmarker;
            while i < startpos && badendpoint(words, i, shortword) {
                if !nonwordtoken(words[i as usize].typ) {
                    curlen -= 1;
                }
                i += 1;
            }
            startpos = i;
            // Stretch the end.
            let mut posmarker = endpos;
            let mut i = endpos + 1;
            while i < words.len() as i32 && curlen < max_words && !words[i as usize].in_frag {
                if !nonwordtoken(words[i as usize].typ) {
                    curlen += 1;
                }
                posmarker = i;
                i += 1;
            }
            let mut i = posmarker;
            while i > endpos && badendpoint(words, i, shortword) {
                if !nonwordtoken(words[i as usize].typ) {
                    curlen -= 1;
                }
                i -= 1;
            }
            endpos = i;
        }
        covers[mi].startpos = startpos;
        covers[mi].endpos = endpos;
        covers[mi].curlen = curlen;
        mark_fragment(words, highlightall, startpos, endpos);
        num_f += 1;
        for (i, c) in covers.iter_mut().enumerate() {
            if i != mi
                && ((c.startpos >= startpos && c.startpos <= endpos)
                    || (c.endpos >= startpos && c.endpos <= endpos)
                    || (c.startpos < startpos && c.endpos > endpos))
            {
                c.excluded = true;
            }
        }
    }

    if num_f <= 0 {
        let mut curlen = 0;
        let mut endpos: i32 = -1;
        let mut i = 0;
        while i < words.len() as i32 && curlen < min_words {
            if !nonwordtoken(words[i as usize].typ) {
                curlen += 1;
            }
            endpos = i;
            i += 1;
        }
        mark_fragment(words, highlightall, 0, endpos);
    }
}

/// PG's `mark_hl_words` (MaxFragments == 0).
#[allow(clippy::too_many_arguments)]
fn mark_hl_words(
    words: &mut [HlWord],
    query: &TsQueryNode,
    locations: &[PData],
    highlightall: bool,
    shortword: i32,
    min_words: i32,
    max_words: i32,
) {
    let curwords = words.len() as i32;
    let (mut bestb, mut beste) = (-1i32, -1i32);
    let mut bestlen: i32 = -1;
    let mut bestcover = false;

    if !highlightall {
        let mut nextpos: i32 = 0;
        while let Some((p, q)) = hl_cover(words, query, locations, &mut nextpos) {
            let mut curlen = 0;
            let mut poslen = 0;
            let mut posb = p;
            let mut pose = p;
            let mut i = p;
            while i <= q && curlen < max_words {
                if !nonwordtoken(words[i as usize].typ) {
                    curlen += 1;
                }
                if words[i as usize].interesting() {
                    poslen += 1;
                }
                pose = i;
                i += 1;
            }
            if curlen < max_words {
                // Lengthen forward to a good stopping point.
                let mut i = i - 1;
                while i < curwords && curlen < max_words {
                    if i > q {
                        if !nonwordtoken(words[i as usize].typ) {
                            curlen += 1;
                        }
                        if words[i as usize].interesting() {
                            poslen += 1;
                        }
                    }
                    pose = i;
                    if badendpoint(words, i, shortword) {
                        i += 1;
                        continue;
                    }
                    if curlen >= min_words {
                        break;
                    }
                    i += 1;
                }
                if curlen < min_words {
                    // Extend to the left.
                    let mut i = p - 1;
                    while i >= 0 {
                        if !nonwordtoken(words[i as usize].typ) {
                            curlen += 1;
                        }
                        if words[i as usize].interesting() {
                            poslen += 1;
                        }
                        if curlen >= max_words {
                            break;
                        }
                        if badendpoint(words, i, shortword) {
                            i -= 1;
                            continue;
                        }
                        if curlen >= min_words {
                            break;
                        }
                        i -= 1;
                    }
                    posb = if i >= 0 { i } else { 0 };
                }
            } else {
                // Shorten to avoid a bad endpoint.
                if i > q {
                    i = q;
                }
                while curlen > min_words {
                    if !badendpoint(words, i, shortword) {
                        break;
                    }
                    if !nonwordtoken(words[i as usize].typ) {
                        curlen -= 1;
                    }
                    if words[i as usize].interesting() {
                        poslen -= 1;
                    }
                    pose = i - 1;
                    i -= 1;
                }
            }
            let poscover = posb <= p && pose >= q;
            if poscover > bestcover
                || (poscover == bestcover && poslen > bestlen)
                || (poscover == bestcover
                    && poslen == bestlen
                    && !badendpoint(words, pose, shortword)
                    && badendpoint(words, beste, shortword))
            {
                bestb = posb;
                beste = pose;
                bestlen = poslen;
                bestcover = poscover;
            }
        }
        if bestlen < 0 {
            let mut curlen = 0;
            let mut pose: i32 = -1;
            let mut i = 0;
            while i < curwords && curlen < min_words {
                if !nonwordtoken(words[i as usize].typ) {
                    curlen += 1;
                }
                pose = i;
                i += 1;
            }
            bestb = 0;
            beste = pose;
        }
    } else {
        bestb = 0;
        beste = curwords - 1;
    }
    mark_fragment(words, highlightall, bestb, beste);
}

/// PG's `generateHeadline`.
fn generate_headline(words: &[HlWord], startsel: &str, stopsel: &str, fragdelim: &str) -> String {
    let mut out = String::new();
    let mut numfragments = 0;
    let mut infrag = false;
    for w in words {
        if w.in_frag {
            if !infrag {
                infrag = true;
                numfragments += 1;
                if numfragments > 1 {
                    out.push_str(fragdelim);
                }
            }
            if w.replace {
                out.push(' ');
            } else if !w.skip {
                if w.selected {
                    out.push_str(startsel);
                }
                out.push_str(&w.text);
                if w.selected {
                    out.push_str(stopsel);
                }
            }
        } else {
            infrag = false;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Option parsing (deserialize_deflist + prsheadline option handling)
// ---------------------------------------------------------------------------

struct HlOptions {
    min_words: i32,
    max_words: i32,
    shortword: i32,
    max_fragments: i32,
    highlightall: bool,
    startsel: Option<String>,
    stopsel: Option<String>,
    fragdelim: Option<String>,
}

/// Parse the options string as PG's deserialize_deflist does:
/// comma-separated `name = value` pairs, values optionally
/// single-quoted (with '' escaping). Returns (name, value) pairs in
/// order.
fn parse_deflist(options: &str) -> Result<Vec<(String, String)>, ExecError> {
    let b: Vec<char> = options.chars().collect();
    let n = b.len();
    let mut i = 0usize;
    let mut out = Vec::new();
    let syntax = || exec_err("42601", "syntax error in ts_headline options".to_string());
    while i < n {
        while i < n && (b[i].is_whitespace() || b[i] == ',') {
            i += 1;
        }
        if i >= n {
            break;
        }
        // Name.
        let start = i;
        while i < n && (b[i].is_alphanumeric() || b[i] == '_') {
            i += 1;
        }
        if i == start {
            return Err(syntax());
        }
        let name: String = b[start..i].iter().collect();
        while i < n && b[i].is_whitespace() {
            i += 1;
        }
        if i >= n || b[i] != '=' {
            return Err(syntax());
        }
        i += 1;
        while i < n && b[i].is_whitespace() {
            i += 1;
        }
        let value: String;
        if i < n && b[i] == '\'' {
            i += 1;
            let mut v = String::new();
            loop {
                if i >= n {
                    return Err(syntax());
                }
                if b[i] == '\'' {
                    if i + 1 < n && b[i + 1] == '\'' {
                        v.push('\'');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    v.push(b[i]);
                    i += 1;
                }
            }
            value = v;
        } else {
            let start = i;
            while i < n && b[i] != ',' {
                i += 1;
            }
            value = b[start..i].iter().collect::<String>().trim().to_string();
        }
        out.push((name, value));
        // Skip to the separating comma.
        while i < n && b[i].is_whitespace() {
            i += 1;
        }
        if i < n {
            if b[i] != ',' {
                return Err(syntax());
            }
            i += 1;
        }
    }
    Ok(out)
}

fn pg_strtoint32(val: &str) -> Result<i32, ExecError> {
    val.trim()
        .parse::<i32>()
        .map_err(|_| exec_err("22023", format!("invalid integer value \"{val}\"")))
}

/// `ts_headline` with an already-resolved config. `options` is the
/// raw options string (may be empty). Port of prsd_headline +
/// ts_headline_byid_opt for the plain-text form.
pub(crate) fn ts_headline(
    cfg: TsConfig,
    doc: &str,
    query: &TsQueryVal,
    options: &str,
) -> Result<String, ExecError> {
    // Default option values (wparser_def.c prsd_headline).
    let mut opt = HlOptions {
        min_words: 15,
        max_words: 35,
        shortword: 3,
        max_fragments: 0,
        highlightall: false,
        startsel: None,
        stopsel: None,
        fragdelim: None,
    };
    for (name, val) in parse_deflist(options)? {
        if name.eq_ignore_ascii_case("MaxWords") {
            opt.max_words = pg_strtoint32(&val)?;
        } else if name.eq_ignore_ascii_case("MinWords") {
            opt.min_words = pg_strtoint32(&val)?;
        } else if name.eq_ignore_ascii_case("ShortWord") {
            opt.shortword = pg_strtoint32(&val)?;
        } else if name.eq_ignore_ascii_case("MaxFragments") {
            opt.max_fragments = pg_strtoint32(&val)?;
        } else if name.eq_ignore_ascii_case("StartSel") {
            opt.startsel = Some(val);
        } else if name.eq_ignore_ascii_case("StopSel") {
            opt.stopsel = Some(val);
        } else if name.eq_ignore_ascii_case("FragmentDelimiter") {
            opt.fragdelim = Some(val);
        } else if name.eq_ignore_ascii_case("HighlightAll") {
            opt.highlightall = matches!(
                val.to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "t" | "y" | "yes"
            );
        } else {
            return Err(exec_err(
                "22023",
                format!("unrecognized headline parameter: \"{name}\""),
            ));
        }
    }

    // In HighlightAll mode these parameters are ignored.
    if !opt.highlightall {
        if opt.min_words >= opt.max_words {
            return Err(exec_err(
                "22023",
                "MinWords must be less than MaxWords".to_string(),
            ));
        }
        if opt.min_words <= 0 {
            return Err(exec_err("22023", "MinWords must be positive".to_string()));
        }
        if opt.shortword < 0 {
            return Err(exec_err("22023", "ShortWord must be >= 0".to_string()));
        }
        if opt.max_fragments < 0 {
            return Err(exec_err("22023", "MaxFragments must be >= 0".to_string()));
        }
    }

    // hlparsetext: tokenize and find query-operand matches.
    // Operands are (node id, text, prefix) in polish order, exactly
    // as hlfinditem scans the QueryItem array; HlWord.items stores
    // node ids, which is what phrase/boolean evaluation keys on.
    let mut operands: Vec<(u32, String, bool)> = Vec::new();
    if let Some(root) = &query.root {
        let mut polish: Vec<(u32, String, u8, bool)> = Vec::new();
        root.operands_polish(&mut polish);
        operands = polish.into_iter().map(|(id, t, _, p)| (id, t, p)).collect();
    }
    let mut words = hl_tokenize(doc, cfg, &operands);

    // Locate words and phrases matching the query.
    let locations: Vec<PData> = match &query.root {
        Some(root) => ts_execute_locations(&words, root).unwrap_or_default(),
        None => Vec::new(),
    };

    if opt.max_fragments == 0 {
        if let Some(root) = &query.root {
            mark_hl_words(
                &mut words,
                root,
                &locations,
                opt.highlightall,
                opt.shortword,
                opt.min_words,
                opt.max_words,
            );
        } else {
            // Empty query: locations is NIL and hlCover can never
            // succeed; mark_hl_words falls back to the first
            // min_words words (or the whole doc for HighlightAll).
            let dummy_locations: &[PData] = &[];
            let dummy = TsQueryNode::Stop;
            mark_hl_words(
                &mut words,
                &dummy,
                dummy_locations,
                opt.highlightall,
                opt.shortword,
                opt.min_words,
                opt.max_words,
            );
        }
    } else if let Some(root) = &query.root {
        mark_hl_fragments(
            &mut words,
            root,
            &locations,
            opt.highlightall,
            opt.shortword,
            opt.min_words,
            opt.max_words,
            opt.max_fragments,
        );
    } else {
        let dummy_locations: &[PData] = &[];
        let dummy = TsQueryNode::Stop;
        mark_hl_fragments(
            &mut words,
            &dummy,
            dummy_locations,
            opt.highlightall,
            opt.shortword,
            opt.min_words,
            opt.max_words,
            opt.max_fragments,
        );
    }

    // Default values for the string options, then the PG_INT16_MAX
    // length checks (prsheadline performs these after marking).
    let startsel = opt.startsel.unwrap_or_else(|| "<b>".to_string());
    let stopsel = opt.stopsel.unwrap_or_else(|| "</b>".to_string());
    let fragdelim = opt.fragdelim.unwrap_or_else(|| " ... ".to_string());
    if startsel.len() > i16::MAX as usize {
        return Err(exec_err(
            "22023",
            "value for \"StartSel\" is too long".to_string(),
        ));
    }
    if stopsel.len() > i16::MAX as usize {
        return Err(exec_err(
            "22023",
            "value for \"StopSel\" is too long".to_string(),
        ));
    }
    if fragdelim.len() > i16::MAX as usize {
        return Err(exec_err(
            "22023",
            "value for \"FragmentDelimiter\" is too long".to_string(),
        ));
    }

    Ok(generate_headline(&words, &startsel, &stopsel, &fragdelim))
}
