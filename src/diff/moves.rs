//! Detect code that has moved between the LHS and the RHS.
//!
//! This runs after the main diff. The main diff is order-preserving,
//! so code that has moved shows up as a deletion on one side and an
//! addition on the other. We look for novel subtrees (or runs of
//! novel siblings) that have a counterpart on the other side, either
//! identical or similar enough that an inner diff matches most of it,
//! and mark them as `ChangeKind::Moved`.

use std::cmp::Reverse;

use line_numbers::LineNumber;

use crate::constants::Side;
use crate::diff::changes::{insert_deep_moved, ChangeKind, ChangeMap};
use crate::diff::shortest_path::mark_syntax;
use crate::diff::sliders::fix_all_sliders;
use crate::hash::{DftHashMap, DftHashSet};
use crate::parse::guess_language::Language;
use crate::parse::syntax::{init_next_prev, AtomKind, ContentId, Syntax, SyntaxId};

pub(crate) type MoveId = u32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MoveGroup {
    pub(crate) id: MoveId,
    /// Inclusive 0-indexed line range on LHS.
    pub(crate) lhs_start: LineNumber,
    pub(crate) lhs_end: LineNumber,
    /// Inclusive 0-indexed line range on RHS.
    pub(crate) rhs_start: LineNumber,
    pub(crate) rhs_end: LineNumber,
    /// True if the moved code also has inner edits (additions, deletions, modifications).
    pub(crate) has_edits: bool,
    /// Number of matched AST nodes in this move group.
    pub(crate) matched_nodes: usize,
}

impl MoveGroup {
    pub(crate) fn range(&self, side: Side) -> (LineNumber, LineNumber) {
        match side {
            Side::Left => (self.lhs_start, self.lhs_end),
            Side::Right => (self.rhs_start, self.rhs_end),
        }
    }

    pub(crate) fn contains(&self, side: Side, line: LineNumber) -> bool {
        let (start, end) = self.range(side);
        start <= line && line <= end
    }
}

/// The minimum number of (non-ignorable) nodes in a move.
const MOVE_MIN_NODES: usize = 8;
/// The minimum fraction of a subtree that must be novel for it to be
/// considered as a move candidate.
const MIN_NOVEL_RATIO: f64 = 0.6;
/// Minimum weighted Dice score required before verifying a fuzzy move
/// pair with an inner tree diff.
const MIN_DICE: f64 = 0.45;
/// Content that occurs more often than this is too common to be used
/// to find similar subtrees.
const MAX_ANCHOR_FREQ: u32 = 8;
/// Maximum number of candidate pairs accepted into the scored list.
const MAX_SCORED_PAIRS: usize = 10_000;
/// Maximum number of candidate pair Dice evaluations in `fuzzy_subtrees`.
const MAX_DICE_COMPARISONS: usize = 100_000;
/// Maximum number of top-scoring fuzzy pairs verified via inner diff.
const MAX_VERIFICATIONS: usize = 64;
/// Maximum node-visit budget per side when building leaf-token bags.
const MAX_BAG_WORK: usize = 2_000_000;
/// Upper bound on the Dijkstra graph limit for each inner move diff.
const MAX_INNER_GRAPH_LIMIT: usize = 200_000;
/// Sibling-run starts with more matches than this are too ambiguous.
const MAX_RUN_START_MATCHES: usize = 16;

/// Words that can precede the keyword that determines what kind of
/// item a syntax node is, e.g. `pub` in `pub fn`.
const MODIFIERS: &[&str] = &[
    "pub",
    "export",
    "default",
    "async",
    "static",
    "private",
    "protected",
    "public",
    "const",
    "unsafe",
    "crate",
    "self",
    "super",
    "in",
];

/// Bottom-up significance summary for a subtree, matching `atoms_are_significant(_, 1)`.
#[derive(Clone, Copy, Default)]
struct SigStats {
    meaningful: usize,
    strong: usize,
    lines: Option<(u32, u32)>,
    comment_chars: usize,
    comment_lines: Option<(u32, u32)>,
}

impl SigStats {
    fn merge(&mut self, other: Self) {
        self.meaningful += other.meaningful;
        self.strong += other.strong;
        self.lines = merge_lines(self.lines, other.lines);
        self.comment_chars += other.comment_chars;
        self.comment_lines = merge_lines(self.comment_lines, other.comment_lines);
    }

    fn is_significant(self) -> bool {
        if self.meaningful == 0 {
            return self.comment_lines.is_some_and(|(s, e)| s < e) && self.comment_chars >= 20;
        }
        let multi_line = self.lines.is_some_and(|(s, e)| s < e);
        self.strong >= 1 && ((multi_line && self.meaningful >= 2) || self.meaningful >= 4)
    }
}

/// Pre-order index of every node on one side, with per-subtree data.
struct SideIndex<'a> {
    nodes: Vec<&'a Syntax<'a>>,
    /// Exclusive end of each node's subtree in `nodes`.
    end: Vec<usize>,
    /// Number of non-ignorable nodes in each subtree.
    size: Vec<usize>,
    /// Number of non-ignorable novel nodes in each subtree.
    novel: Vec<usize>,
    /// Number of unchanged non-ignorable, non-punctuation atoms in each subtree.
    unchanged_atoms: Vec<usize>,
    /// Total number of spans belonging to unchanged non-ignorable nodes in each subtree.
    unchanged_spans: Vec<usize>,
    /// Precomputed `is_significant(&[node])` for each subtree.
    significant: Vec<bool>,
    /// Is the node matched to an identical node on the other side?
    identical: Vec<bool>,
    lines: Vec<Option<(u32, u32)>>,
    idx: DftHashMap<SyntaxId, usize>,
    /// The outermost accepted pair that claims each node.
    owner: Vec<Option<usize>>,
    /// Sorted lines that contain at least one token.
    occupied: Vec<u32>,
}

impl<'a> SideIndex<'a> {
    fn new(roots: &[&'a Syntax<'a>], change_map: &ChangeMap<'a>) -> Self {
        let mut ix = SideIndex {
            nodes: vec![],
            end: vec![],
            size: vec![],
            novel: vec![],
            unchanged_atoms: vec![],
            unchanged_spans: vec![],
            significant: vec![],
            identical: vec![],
            lines: vec![],
            idx: DftHashMap::default(),
            owner: vec![],
            occupied: vec![],
        };
        for root in roots {
            ix.visit(root, change_map);
        }
        ix.owner = vec![None; ix.nodes.len()];
        ix.occupied.sort_unstable();
        ix.occupied.dedup();
        ix
    }

    fn visit(&mut self, node: &'a Syntax<'a>, change_map: &ChangeMap<'a>) -> SigStats {
        let i = self.nodes.len();
        self.nodes.push(node);
        self.end.push(0);
        self.size.push(0);
        self.novel.push(0);
        self.unchanged_atoms.push(0);
        self.unchanged_spans.push(0);
        self.significant.push(false);
        self.lines.push(None);
        self.idx.insert(node.id(), i);

        let counts = !is_ignorable(node);
        let mut size = usize::from(counts);
        let ck = change_map.get(node);
        let is_unchanged = matches!(ck, Some(ChangeKind::Unchanged(_)));
        self.identical.push(matches!(
            ck,
            Some(ChangeKind::Unchanged(opposite)) if opposite.content_id() == node.content_id()
        ));
        let mut novel = usize::from(counts && ck == Some(ChangeKind::Novel));
        let mut unchanged_atoms = 0;
        let mut unchanged_spans = 0;
        let mut sig = SigStats::default();
        let mut lines = None;

        match node {
            Syntax::List {
                open_position,
                children,
                close_position,
                ..
            } => {
                if is_unchanged {
                    unchanged_spans += open_position.len() + close_position.len();
                }
                for span in open_position.iter().chain(close_position) {
                    lines = merge_lines(lines, Some((span.line.0, span.line.0)));
                    self.occupied.push(span.line.0);
                }
                for child in children {
                    let ci = self.nodes.len();
                    let child_sig = self.visit(child, change_map);
                    size += self.size[ci];
                    novel += self.novel[ci];
                    unchanged_atoms += self.unchanged_atoms[ci];
                    unchanged_spans += self.unchanged_spans[ci];
                    sig.merge(child_sig);
                    lines = merge_lines(lines, self.lines[ci]);
                }
            }
            Syntax::Atom {
                position,
                content,
                kind,
                ..
            } => {
                if is_unchanged && *kind != AtomKind::CanIgnore {
                    unchanged_spans += position.len();
                    if !is_punctuation(content) {
                        unchanged_atoms += 1;
                    }
                }
                let mut atom_lines = None;
                for span in position {
                    atom_lines = merge_lines(atom_lines, Some((span.line.0, span.line.0)));
                    self.occupied.push(span.line.0);
                }
                lines = atom_lines;
                match kind {
                    AtomKind::Comment => {
                        sig.comment_chars = content.chars().filter(|c| !c.is_whitespace()).count();
                        sig.comment_lines = atom_lines;
                    }
                    AtomKind::CanIgnore | AtomKind::TreeSitterError => {}
                    _ if is_punctuation(content) => {}
                    AtomKind::Keyword => {
                        sig.meaningful = 1;
                        sig.lines = atom_lines;
                    }
                    AtomKind::Normal | AtomKind::Type | AtomKind::String(_) => {
                        sig.meaningful = 1;
                        sig.strong = 1;
                        sig.lines = atom_lines;
                    }
                }
            }
        }

        self.end[i] = self.nodes.len();
        self.size[i] = size;
        self.novel[i] = novel;
        self.unchanged_atoms[i] = unchanged_atoms;
        self.unchanged_spans[i] = unchanged_spans;
        self.significant[i] = sig.is_significant();
        self.lines[i] = lines;
        sig
    }

    fn of(&self, node: &Syntax<'a>) -> usize {
        self.idx[&node.id()]
    }

    /// The pre-order range covered by a run of siblings.
    fn span(&self, nodes: &[&'a Syntax<'a>]) -> (usize, usize) {
        (self.of(nodes[0]), self.end[self.of(nodes[nodes.len() - 1])])
    }

    fn line_range(&self, nodes: &[&'a Syntax<'a>]) -> Option<(u32, u32)> {
        nodes
            .iter()
            .fold(None, |acc, n| merge_lines(acc, self.lines[self.of(n)]))
    }

    fn size_of(&self, nodes: &[&'a Syntax<'a>]) -> usize {
        nodes.iter().map(|n| self.size[self.of(n)]).sum()
    }

    fn is_mostly_novel(&self, i: usize) -> bool {
        self.novel[i] as f64 >= MIN_NOVEL_RATIO * self.size[i] as f64
    }

    fn is_unclaimed(&self, i: usize) -> bool {
        self.owner[i..self.end[i]].iter().all(Option::is_none)
    }

    fn has_occupied_between(&self, after: u32, before: u32) -> bool {
        let lo = self.occupied.partition_point(|l| *l <= after);
        let hi = self.occupied.partition_point(|l| *l < before);
        lo < hi
    }
}

fn merge_lines(a: Option<(u32, u32)>, b: Option<(u32, u32)>) -> Option<(u32, u32)> {
    match (a, b) {
        (Some((s1, e1)), Some((s2, e2))) => Some((s1.min(s2), e1.max(e2))),
        (x, None) | (None, x) => x,
    }
}

fn is_ignorable(node: &Syntax) -> bool {
    matches!(
        node,
        Syntax::Atom {
            kind: AtomKind::CanIgnore,
            ..
        }
    )
}

fn is_punctuation(s: &str) -> bool {
    !s.chars().any(|c| c.is_alphanumeric() || c == '_')
}

fn collect_atoms<'s, 'a>(nodes: &[&'s Syntax<'a>], atoms: &mut Vec<&'s Syntax<'a>>) {
    for node in nodes {
        match node {
            Syntax::List { children, .. } => collect_atoms(children, atoms),
            Syntax::Atom { .. } => atoms.push(node),
        }
    }
}

fn is_significant(nodes: &[&Syntax]) -> bool {
    let mut atoms = vec![];
    collect_atoms(nodes, &mut atoms);
    atoms_are_significant(&atoms, 1)
}

/// Is this set of atoms enough real code that it's worth reporting
/// as a move? Rejects noise like `return;`, `{}` or a lone identifier.
fn atoms_are_significant(atoms: &[&Syntax], min_strong: usize) -> bool {
    let mut meaningful = 0;
    let mut strong = 0;
    let mut lines = DftHashSet::default();
    let mut comment_chars = 0;
    let mut comment_lines = DftHashSet::default();

    for atom in atoms {
        let Syntax::Atom {
            content,
            kind,
            position,
            ..
        } = atom
        else {
            continue;
        };
        match kind {
            AtomKind::Comment => {
                comment_chars += content.chars().filter(|c| !c.is_whitespace()).count();
                comment_lines.extend(position.iter().map(|p| p.line.0));
            }
            AtomKind::CanIgnore | AtomKind::TreeSitterError => {}
            _ if is_punctuation(content) => {}
            AtomKind::Keyword => {
                meaningful += 1;
                lines.extend(position.iter().map(|p| p.line.0));
            }
            AtomKind::Normal | AtomKind::Type | AtomKind::String(_) => {
                meaningful += 1;
                strong += 1;
                lines.extend(position.iter().map(|p| p.line.0));
            }
        }
    }

    if meaningful == 0 {
        return comment_lines.len() >= 2 && comment_chars >= 20;
    }
    strong >= min_strong && ((lines.len() >= 2 && meaningful >= 2) || meaningful >= 4)
}

/// The keyword that determines what kind of item this is, skipping
/// comments and modifiers such as `pub`.
fn leading_keyword<'a>(node: &'a Syntax<'a>) -> Option<&'a str> {
    let mut current = node;
    loop {
        match current {
            Syntax::List { children, .. } => {
                let mut next = None;
                for child in children {
                    match child {
                        Syntax::Atom {
                            kind: AtomKind::Comment,
                            ..
                        } => {}
                        Syntax::Atom { content, .. }
                            if MODIFIERS.contains(&content.as_str()) || is_punctuation(content) => {
                        }
                        Syntax::List { .. } if is_modifier_list(child) => {}
                        _ => {
                            next = Some(*child);
                            break;
                        }
                    }
                }
                current = next?;
            }
            Syntax::Atom { content, kind, .. } => {
                return (*kind == AtomKind::Keyword).then_some(content.as_str());
            }
        }
    }
}

/// A list such as `pub(crate)` that only contains modifiers.
fn is_modifier_list(node: &Syntax) -> bool {
    let mut atoms = vec![];
    collect_atoms(&[node], &mut atoms);
    !atoms.is_empty()
        && atoms.iter().all(|a| match a {
            Syntax::Atom { content, .. } => {
                MODIFIERS.contains(&content.as_str()) || is_punctuation(content)
            }
            Syntax::List { .. } => false,
        })
}

fn same_kind<'a>(lhs: &'a Syntax<'a>, rhs: &'a Syntax<'a>) -> bool {
    match (lhs, rhs) {
        (
            Syntax::List {
                open_content: lo,
                close_content: lc,
                ..
            },
            Syntax::List {
                open_content: ro,
                close_content: rc,
                ..
            },
        ) => lo == ro && lc == rc && leading_keyword(lhs) == leading_keyword(rhs),
        _ => false,
    }
}

struct Pair<'a> {
    lhs: Vec<&'a Syntax<'a>>,
    rhs: Vec<&'a Syntax<'a>>,
    /// The inner diff for a moved-with-edits pair. `None` for exact moves.
    inner: Option<ChangeMap<'a>>,
    has_edits: bool,
    matched_nodes: usize,
    /// A larger pair that this pair was merged into.
    absorbed_by: Option<usize>,
}

struct Matcher<'a> {
    lhs: SideIndex<'a>,
    rhs: SideIndex<'a>,
    pairs: Vec<Pair<'a>>,
}

impl<'a> Matcher<'a> {
    /// If `lhs`/`rhs` can be claimed, return the existing pairs that
    /// they would absorb. Existing pairs must be entirely inside the
    /// new pair on both sides.
    fn absorbable(&self, lhs: &[&'a Syntax<'a>], rhs: &[&'a Syntax<'a>]) -> Option<Vec<usize>> {
        let (ls, le) = self.lhs.span(lhs);
        let (rs, re) = self.rhs.span(rhs);

        let mut found: Vec<usize> = self.lhs.owner[ls..le]
            .iter()
            .chain(&self.rhs.owner[rs..re])
            .flatten()
            .copied()
            .collect();
        found.sort_unstable();
        found.dedup();

        for &p in &found {
            let (pls, ple) = self.lhs.span(&self.pairs[p].lhs);
            let (prs, pre) = self.rhs.span(&self.pairs[p].rhs);
            if pls < ls || ple > le || prs < rs || pre > re {
                return None;
            }
        }
        Some(found)
    }

    fn claim(&mut self, pair: Pair<'a>, absorbed: &[usize]) {
        let new = self.pairs.len();
        for &p in absorbed {
            self.pairs[p].absorbed_by = Some(new);
        }
        let (ls, le) = self.lhs.span(&pair.lhs);
        let (rs, re) = self.rhs.span(&pair.rhs);
        self.lhs.owner[ls..le].fill(Some(new));
        self.rhs.owner[rs..re].fill(Some(new));
        self.pairs.push(pair);
    }

    fn try_claim_exact(&mut self, lhs: Vec<&'a Syntax<'a>>, rhs: Vec<&'a Syntax<'a>>) {
        if let Some(absorbed) = self.absorbable(&lhs, &rhs) {
            let matched_nodes = self.lhs.size_of(&lhs);
            self.claim(
                Pair {
                    lhs,
                    rhs,
                    inner: None,
                    has_edits: false,
                    matched_nodes,
                    absorbed_by: None,
                },
                &absorbed,
            );
        }
    }

    /// Can this node be part of a move? When `exact`, the node only
    /// needs to not be matched to identical content (callers also skip
    /// containers already matched in place via `is_unchanged_container`):
    /// the main diff can still match scattered tokens inside moved code,
    /// and identical content is strong evidence on its own.
    fn is_candidate(ix: &SideIndex<'a>, i: usize, exact: bool) -> bool {
        match ix.nodes[i] {
            Syntax::List { .. } => {
                ix.size[i] >= MOVE_MIN_NODES
                    && (ix.is_mostly_novel(i) || (exact && !ix.identical[i]))
            }
            node @ Syntax::Atom {
                kind: AtomKind::Comment | AtomKind::String(_),
                ..
            } => ix.novel[i] == 1 && is_significant(&[node]),
            Syntax::Atom { .. } => false,
        }
    }

    fn candidates(ix: &SideIndex<'a>, exact: bool) -> Vec<usize> {
        (0..ix.nodes.len())
            .filter(|i| Self::is_candidate(ix, *i, exact))
            .collect()
    }

    /// Step 1: identical subtrees that are novel on both sides.
    fn exact_subtrees(&mut self, change_map: &ChangeMap<'a>) {
        let mut by_cid: DftHashMap<ContentId, (Vec<usize>, Vec<usize>)> = DftHashMap::default();
        for i in Self::candidates(&self.lhs, true) {
            if Self::is_unchanged_container(&self.lhs, i, change_map) {
                continue;
            }
            by_cid
                .entry(self.lhs.nodes[i].content_id())
                .or_default()
                .0
                .push(i);
        }
        for i in Self::candidates(&self.rhs, true) {
            if Self::is_unchanged_container(&self.rhs, i, change_map) {
                continue;
            }
            if let Some(entry) = by_cid.get_mut(&self.rhs.nodes[i].content_id()) {
                entry.1.push(i);
            }
        }

        // Ambiguous many-to-many matches are left alone.
        let mut groups: Vec<_> = by_cid
            .into_values()
            .filter(|(l, r)| l.len() == r.len() && l.len() <= 4)
            .collect();
        groups.sort_by_key(|(l, _)| (Reverse(self.lhs.size[l[0]]), l[0]));

        for (ls, rs) in groups {
            for (li, ri) in ls.into_iter().zip(rs) {
                let (l, r) = (self.lhs.nodes[li], self.rhs.nodes[ri]);
                if is_significant(&[l]) {
                    self.try_claim_exact(vec![l], vec![r]);
                }
            }
        }
    }

    /// Can this sibling be part of a moved run?
    fn run_eligible(&self, ix: &SideIndex<'a>, node: &'a Syntax<'a>, lhs_side: bool) -> bool {
        let i = ix.of(node);
        match ix.owner[i] {
            None => ix.is_unclaimed(i) && !ix.identical[i],
            Some(p) => {
                let pair = &self.pairs[p];
                let nodes = if lhs_side { &pair.lhs } else { &pair.rhs };
                pair.inner.is_none() && nodes.len() == 1 && nodes[0].id() == node.id()
            }
        }
    }

    fn sibling_runs(&self, roots: &[&'a Syntax<'a>], lhs_side: bool) -> Vec<Vec<&'a Syntax<'a>>> {
        let ix = if lhs_side { &self.lhs } else { &self.rhs };
        let mut runs = vec![];
        let mut stack = vec![roots];
        while let Some(siblings) = stack.pop() {
            let mut run = vec![];
            for node in siblings {
                if self.run_eligible(ix, node, lhs_side) {
                    run.push(*node);
                } else {
                    if run.len() >= 2 {
                        runs.push(std::mem::take(&mut run));
                    }
                    run.clear();
                    if let Syntax::List { children, .. } = node {
                        stack.push(children);
                    }
                }
            }
            if run.len() >= 2 {
                runs.push(run);
            }
        }
        runs
    }

    /// Step 1b: runs of two or more consecutive siblings that moved
    /// together, but aren't wrapped in a single list.
    fn exact_sibling_runs(&mut self, lhs_roots: &[&'a Syntax<'a>], rhs_roots: &[&'a Syntax<'a>]) {
        let lhs_runs = self.sibling_runs(lhs_roots, true);
        let rhs_runs = self.sibling_runs(rhs_roots, false);

        let mut positions: DftHashMap<ContentId, Vec<(usize, usize)>> = DftHashMap::default();
        for (j, run) in rhs_runs.iter().enumerate() {
            for (k, node) in run.iter().enumerate() {
                positions.entry(node.content_id()).or_default().push((j, k));
            }
        }

        let mut found = vec![];
        for lrun in &lhs_runs {
            for i in 0..lrun.len() {
                let Some(starts) = positions.get(&lrun[i].content_id()) else {
                    continue;
                };
                if starts.len() > MAX_RUN_START_MATCHES {
                    continue;
                }
                for &(j, k) in starts {
                    let rrun = &rhs_runs[j];
                    // Only consider maximal matches.
                    if i > 0 && k > 0 && lrun[i - 1].content_id() == rrun[k - 1].content_id() {
                        continue;
                    }
                    let len = lrun[i..]
                        .iter()
                        .zip(&rrun[k..])
                        .take_while(|(l, r)| l.content_id() == r.content_id())
                        .count();
                    if len < 2 {
                        continue;
                    }
                    let lhs = lrun[i..i + len].to_vec();
                    let size = self.lhs.size_of(&lhs);
                    if size >= MOVE_MIN_NODES && is_significant(&lhs) {
                        found.push((size, lhs, rrun[k..k + len].to_vec()));
                    }
                }
            }
        }

        found.sort_by_key(|(size, lhs, _)| (Reverse(*size), self.lhs.of(lhs[0])));
        for (_, lhs, rhs) in found {
            self.try_claim_exact(lhs, rhs);
        }
    }

    /// Returns true if `ix.nodes[i]` is already matched as `Unchanged` in the
    /// outer diff and contains unchanged non-ignorable atoms of its own (e.g.
    /// an unchanged `fn`/`if` container that merely had a child block moved
    /// into or out of it).
    fn is_unchanged_container(ix: &SideIndex<'a>, i: usize, change_map: &ChangeMap<'a>) -> bool {
        matches!(change_map.get(ix.nodes[i]), Some(ChangeKind::Unchanged(_)))
            && ix.unchanged_atoms[i] >= 2
    }

    /// Step 2: moved code with edits. Score candidate pairs with an
    /// IDF-weighted Dice coefficient, then verify the best pairs with
    /// a real tree diff.
    fn fuzzy_subtrees(
        &mut self,
        language: Language,
        change_map: &ChangeMap<'a>,
        graph_limit: usize,
    ) {
        let mut freq: DftHashMap<ContentId, u32> = DftHashMap::default();
        let mut cid_size: DftHashMap<ContentId, usize> = DftHashMap::default();
        for ix in [&self.lhs, &self.rhs] {
            for (i, node) in ix.nodes.iter().enumerate() {
                *freq.entry(node.content_id()).or_default() += 1;
                cid_size.insert(node.content_id(), ix.size[i]);
            }
        }
        let weight = |cid: ContentId| -> f64 {
            (1.0 + cid_size[&cid].min(12) as f64) / (1.0 + freq[&cid] as f64)
        };

        let count_unchanged_spans =
            |nodes: &[&'a Syntax<'a>], counts: &mut DftHashMap<u32, usize>| {
                for &node in nodes {
                    if !matches!(change_map.get(node), Some(ChangeKind::Unchanged(_))) {
                        continue;
                    }
                    match node {
                        Syntax::Atom { position, kind, .. } if *kind != AtomKind::CanIgnore => {
                            for span in position {
                                *counts.entry(span.line.0).or_default() += 1;
                            }
                        }
                        Syntax::List {
                            open_position,
                            close_position,
                            ..
                        } => {
                            for span in open_position.iter().chain(close_position) {
                                *counts.entry(span.line.0).or_default() += 1;
                            }
                        }
                        _ => {}
                    }
                }
            };
        let mut lhs_unchanged_counts = DftHashMap::default();
        count_unchanged_spans(&self.lhs.nodes, &mut lhs_unchanged_counts);
        let mut rhs_unchanged_counts = DftHashMap::default();
        count_unchanged_spans(&self.rhs.nodes, &mut rhs_unchanged_counts);

        let bags = |ix: &SideIndex<'a>,
                    side_unchanged_counts: &DftHashMap<u32, usize>|
         -> Vec<(usize, DftHashMap<ContentId, u32>, f64)> {
            let mut work = 0;
            let mut res = vec![];
            for i in Self::candidates(ix, false) {
                // Every rejection filter below is O(1) using precomputed
                // `SideIndex` metadata, so skipped candidates neither walk
                // subtrees nor consume `MAX_BAG_WORK`.
                if !matches!(ix.nodes[i], Syntax::List { .. })
                    || ix.owner[i].is_some()
                    || Self::is_unchanged_container(ix, i, change_map)
                    || !ix.significant[i]
                {
                    continue;
                }
                // Skip single-line inline sub-expressions inside an otherwise
                // unchanged line (e.g. a call argument replaced by a helper):
                // line-level move banners above such lines mislead readers.
                // When `start == end`, all spans inside `i` lie on line
                // `start`, so `ix.unchanged_spans[i]` is the exact count of
                // unchanged spans inside this candidate.
                if let Some((start, end)) = ix.lines[i] {
                    if start == end {
                        let total_on_line = side_unchanged_counts.get(&start).copied().unwrap_or(0);
                        if total_on_line > ix.unchanged_spans[i] {
                            continue;
                        }
                    }
                }
                work += ix.end[i] - i;
                if work > MAX_BAG_WORK {
                    break;
                }
                let mut bag: DftHashMap<ContentId, u32> = DftHashMap::default();
                for node in &ix.nodes[i + 1..ix.end[i]] {
                    // Only leaves: a list's content ID changes whenever any
                    // descendant changes, so lists would penalise every edit
                    // once per ancestor.
                    let informative = match node {
                        Syntax::Atom { content, kind, .. } => {
                            *kind != AtomKind::CanIgnore
                                && !(content.chars().count() == 1 && is_punctuation(content))
                        }
                        Syntax::List { .. } => false,
                    };
                    if informative {
                        *bag.entry(node.content_id()).or_default() += 1;
                    }
                }
                let total = bag.iter().map(|(cid, n)| weight(*cid) * *n as f64).sum();
                res.push((i, bag, total));
            }
            res
        };
        let lhs_bags = bags(&self.lhs, &lhs_unchanged_counts);
        let rhs_bags = bags(&self.rhs, &rhs_unchanged_counts);

        let mut anchors: DftHashMap<ContentId, Vec<usize>> = DftHashMap::default();
        for (j, (_, bag, _)) in rhs_bags.iter().enumerate() {
            for cid in bag.keys() {
                if freq[cid] <= MAX_ANCHOR_FREQ {
                    anchors.entry(*cid).or_default().push(j);
                }
            }
        }

        let mut scored = vec![];
        let mut comparisons = 0;
        let mut seen = vec![usize::MAX; rhs_bags.len()];
        'outer: for (a, (li, lbag, ltotal)) in lhs_bags.iter().enumerate() {
            let l = self.lhs.nodes[*li];
            for cid in lbag.keys() {
                for &b in anchors.get(cid).into_iter().flatten() {
                    if seen[b] == a {
                        continue;
                    }
                    seen[b] = a;
                    comparisons += 1;
                    if comparisons > MAX_DICE_COMPARISONS {
                        break 'outer;
                    }
                    let (ri, rbag, rtotal) = &rhs_bags[b];
                    let r = self.rhs.nodes[*ri];
                    if !same_kind(l, r) {
                        continue;
                    }
                    let (small, big) = if lbag.len() <= rbag.len() {
                        (lbag, rbag)
                    } else {
                        (rbag, lbag)
                    };
                    let shared: f64 = small
                        .iter()
                        .filter_map(|(cid, n)| {
                            big.get(cid).map(|m| weight(*cid) * (*n).min(*m) as f64)
                        })
                        .sum();
                    let dice = 2.0 * shared / (ltotal + rtotal);
                    if dice >= MIN_DICE {
                        let min_size = self.lhs.size[*li].min(self.rhs.size[*ri]);
                        let depth_diff = l.num_ancestors().abs_diff(r.num_ancestors());
                        scored.push((dice, min_size, depth_diff, *li, *ri));
                    }
                    if scored.len() >= MAX_SCORED_PAIRS {
                        break 'outer;
                    }
                }
            }
        }

        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(a.2.cmp(&b.2))
                .then((a.3, a.4).cmp(&(b.3, b.4)))
        });

        let inner_graph_limit = graph_limit.min(MAX_INNER_GRAPH_LIMIT);
        let mut verifications = 0;
        for (_, _, _, li, ri) in scored {
            if verifications >= MAX_VERIFICATIONS {
                break;
            }
            let (l, r) = (self.lhs.nodes[li], self.rhs.nodes[ri]);
            let Some(absorbed) = self.absorbable(&[l], &[r]) else {
                continue;
            };
            verifications += 1;
            if let Some(pair) =
                self.verify(language, l, r, change_map, inner_graph_limit, &absorbed)
            {
                self.claim(pair, &absorbed);
            }
        }
    }

    fn verify(
        &self,
        language: Language,
        l: &'a Syntax<'a>,
        r: &'a Syntax<'a>,
        change_map: &ChangeMap<'a>,
        graph_limit: usize,
        absorbed: &[usize],
    ) -> Option<Pair<'a>> {
        // Safe to re-initialise sibling/prev links on the subtrees: outer
        // `mark_syntax` has already finished, and downstream `change_positions`
        // only traverses `children`.
        init_next_prev(&[l]);
        init_next_prev(&[r]);
        let mut inner = ChangeMap::default();
        mark_syntax(Some(l), Some(r), &mut inner, graph_limit).ok()?;
        fix_all_sliders(language, &[l], &mut inner);
        fix_all_sliders(language, &[r], &mut inner);

        let (li, ri) = (self.lhs.of(l), self.rhs.of(r));
        let mut matched = 0;
        let mut matched_atoms = vec![];
        let mut extra_matched_atoms = vec![];
        let mut has_outer_unchanged_outside_absorbed = false;
        let mut has_edits = false;
        for (offset, node) in self.lhs.nodes[li..self.lhs.end[li]].iter().enumerate() {
            if is_ignorable(node) {
                continue;
            }
            if !absorbed.is_empty()
                && self.lhs.owner[li + offset].is_none()
                && matches!(change_map.get(node), Some(ChangeKind::Unchanged(_)))
            {
                has_outer_unchanged_outside_absorbed = true;
            }
            if let Some(ChangeKind::Unchanged(_)) = inner.get(node) {
                matched += 1;
                if let Syntax::Atom { .. } = node {
                    matched_atoms.push(*node);
                    if !absorbed.is_empty() && self.lhs.owner[li + offset].is_none() {
                        extra_matched_atoms.push(*node);
                    }
                }
            } else {
                has_edits = true;
            }
        }
        for (offset, node) in self.rhs.nodes[ri..self.rhs.end[ri]].iter().enumerate() {
            if is_ignorable(node) {
                continue;
            }
            if !absorbed.is_empty()
                && self.rhs.owner[ri + offset].is_none()
                && matches!(change_map.get(node), Some(ChangeKind::Unchanged(_)))
            {
                has_outer_unchanged_outside_absorbed = true;
            }
            if !matches!(inner.get(node), Some(ChangeKind::Unchanged(_))) {
                has_edits = true;
            }
        }

        let (lsize, rsize) = (self.lhs.size[li], self.rhs.size[ri]);
        // If this outer fuzzy candidate would absorb already-matched inner
        // moves AND steal outer-unchanged tokens outside them, require
        // meaningful matched tokens outside the absorbed moves so unrelated
        // unchanged containers cannot swallow a cleanly moved inner block.
        let adds_outside_absorbed = absorbed.is_empty()
            || !has_outer_unchanged_outside_absorbed
            || atoms_are_significant(&extra_matched_atoms, 2);
        let ok = matched >= MOVE_MIN_NODES
            && matched as f64 >= 0.5 * lsize.min(rsize) as f64
            && matched as f64 >= 0.35 * lsize.max(rsize) as f64
            && atoms_are_significant(&matched_atoms, 2)
            && adds_outside_absorbed;

        ok.then_some(Pair {
            lhs: vec![l],
            rhs: vec![r],
            inner: Some(inner),
            has_edits,
            matched_nodes: matched,
            absorbed_by: None,
        })
    }

    /// Step 3: only keep pairs that actually moved relative to the
    /// surrounding code. Returns the indexes of the pairs to report.
    fn displaced_pairs(&self, change_map: &ChangeMap<'a>) -> Vec<usize> {
        // Unchanged nodes that aren't inside any pair, by LHS order.
        let mut unchanged = vec![];
        for (i, node) in self.lhs.nodes.iter().enumerate() {
            if let Some(ChangeKind::Unchanged(opposite)) = change_map.get(node) {
                if let Some(&j) = self.rhs.idx.get(&opposite.id()) {
                    if self.lhs.owner[i].is_none() && self.rhs.owner[j].is_none() {
                        unchanged.push((i, j));
                    }
                }
            }
        }
        let mut prefix_max = vec![None; unchanged.len() + 1];
        for (k, (_, j)) in unchanged.iter().enumerate() {
            prefix_max[k + 1] = prefix_max[k].max(Some(*j));
        }
        let mut suffix_min = vec![None; unchanged.len() + 1];
        for (k, (_, j)) in unchanged.iter().enumerate().rev() {
            suffix_min[k] = Some(suffix_min[k + 1].map_or(*j, |m: usize| m.min(*j)));
        }

        let spans: Vec<_> = self
            .pairs
            .iter()
            .map(|p| (self.lhs.span(&p.lhs), self.rhs.span(&p.rhs)))
            .collect();

        let keep: Vec<bool> = (0..self.pairs.len())
            .map(|p| {
                let ((ls, le), (rs, re)) = spans[p];

                let before = unchanged.partition_point(|(i, _)| *i < ls);
                let after = unchanged.partition_point(|(i, _)| *i < le);
                let crosses_unchanged = prefix_max[before].is_some_and(|j| j >= re)
                    || suffix_min[after].is_some_and(|j| j < rs);

                let crosses_move = self.pairs.iter().enumerate().any(|(q, other)| {
                    let ((ols, _), (ors, _)) = spans[q];
                    q != p
                        && other.absorbed_by.is_none()
                        && ((ols < ls && ors > rs) || (ols > ls && ors < rs))
                });

                let lhs_container = unchanged_container(self.pairs[p].lhs[0], change_map)
                    .map(|(_, opposite)| opposite);
                let rhs_container =
                    unchanged_container(self.pairs[p].rhs[0], change_map).map(|(node, _)| node);
                let changed_container = lhs_container != rhs_container;

                crosses_unchanged || crosses_move || changed_container
            })
            .collect();

        fn reported(p: usize, pairs: &[Pair], keep: &[bool]) -> bool {
            keep[p] && !covered(p, pairs, keep)
        }
        fn covered(p: usize, pairs: &[Pair], keep: &[bool]) -> bool {
            pairs[p]
                .absorbed_by
                .is_some_and(|q| keep[q] || covered(q, pairs, keep))
        }

        (0..self.pairs.len())
            .filter(|p| reported(*p, &self.pairs, &keep))
            .collect()
    }
}

/// The nearest ancestor that is unchanged, and its opposite node.
fn unchanged_container<'a>(
    node: &'a Syntax<'a>,
    change_map: &ChangeMap<'a>,
) -> Option<(SyntaxId, SyntaxId)> {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if let Some(ChangeKind::Unchanged(opposite)) = change_map.get(ancestor) {
            return Some((ancestor.id(), opposite.id()));
        }
        current = ancestor.parent();
    }
    None
}

fn collect_ids(nodes: &[&Syntax], ids: &mut DftHashSet<SyntaxId>) {
    for node in nodes {
        ids.insert(node.id());
        if let Syntax::List { children, .. } = node {
            collect_ids(children, ids);
        }
    }
}

fn for_each_node<'a>(nodes: &[&'a Syntax<'a>], f: &mut impl FnMut(&'a Syntax<'a>)) {
    for node in nodes {
        f(node);
        if let Syntax::List { children, .. } = node {
            for_each_node(children, f);
        }
    }
}

/// Unmatch nodes outside moved code whose opposite node is now part
/// of a move. Otherwise they would point into the move and break the
/// monotonic line alignment that display relies on.
fn unmatch_into_moves<'a>(
    nodes: &[&'a Syntax<'a>],
    moved_ids: &DftHashSet<SyntaxId>,
    change_map: &mut ChangeMap<'a>,
) {
    let mut to_reset = vec![];
    for_each_node(nodes, &mut |node| {
        if moved_ids.contains(&node.id()) {
            return;
        }
        let points_into_move = match change_map.get(node) {
            Some(ChangeKind::Unchanged(opposite)) => moved_ids.contains(&opposite.id()),
            Some(ChangeKind::ReplacedComment(a, b) | ChangeKind::ReplacedString(a, b)) => {
                moved_ids.contains(&a.id()) || moved_ids.contains(&b.id())
            }
            _ => false,
        };
        if points_into_move {
            to_reset.push(node);
        }
    });
    for node in to_reset {
        change_map.insert(node, ChangeKind::Novel);
    }
}

/// Commit an inner fuzzy diff into `change_map`, returning `true` if any
/// non-ignorable node was committed as an edit (novel or replaced).
///
/// Only symmetric `Unchanged` links from `inner` become `Moved`: inner slider
/// correction can produce one-directional `Unchanged` entries, which must be
/// downgraded to `Novel` so `Moved` links stay strictly symmetric.
fn commit_fuzzy<'a>(
    nodes: &[&'a Syntax<'a>],
    inner: &ChangeMap<'a>,
    move_id: MoveId,
    change_map: &mut ChangeMap<'a>,
) -> bool {
    let mut saw_edit = false;
    for_each_node(nodes, &mut |node| {
        let ck = match inner.get(node) {
            Some(ChangeKind::Unchanged(opposite))
                if matches!(
                    inner.get(opposite),
                    Some(ChangeKind::Unchanged(back)) if back.id() == node.id()
                ) =>
            {
                ChangeKind::Moved(opposite, move_id)
            }
            Some(ChangeKind::ReplacedComment(a, b)) => {
                saw_edit = true;
                ChangeKind::MovedReplacedComment(a, b, move_id)
            }
            Some(ChangeKind::ReplacedString(a, b)) => {
                saw_edit = true;
                ChangeKind::MovedReplacedString(a, b, move_id)
            }
            Some(ChangeKind::IgnoredPunctuation) => ChangeKind::IgnoredPunctuation,
            _ => {
                if !is_ignorable(node) {
                    saw_edit = true;
                }
                ChangeKind::Novel
            }
        };
        change_map.insert(node, ck);
    });
    saw_edit
}

/// Find code that has moved, mark it as `ChangeKind::Moved` in
/// `change_map`, and return a description of each move.
///
/// This must run after the main diff and slider correction.
pub(crate) fn mark_moves<'a>(
    language: Language,
    lhs: &[&'a Syntax<'a>],
    rhs: &[&'a Syntax<'a>],
    change_map: &mut ChangeMap<'a>,
    graph_limit: usize,
) -> Vec<MoveGroup> {
    if lhs.is_empty() || rhs.is_empty() {
        return vec![];
    }

    let mut matcher = Matcher {
        lhs: SideIndex::new(lhs, change_map),
        rhs: SideIndex::new(rhs, change_map),
        pairs: vec![],
    };

    matcher.exact_subtrees(change_map);
    matcher.exact_sibling_runs(lhs, rhs);
    matcher.fuzzy_subtrees(language, change_map, graph_limit);

    let reported = matcher.displaced_pairs(change_map);
    if reported.is_empty() {
        return vec![];
    }

    // Step 4: coalesce moves that are adjacent on both sides.
    struct Group {
        pairs: Vec<usize>,
        lhs: (u32, u32),
        rhs: (u32, u32),
    }
    let mut groups: Vec<Group> = reported
        .into_iter()
        .filter_map(|p| {
            let lhs_range = matcher.lhs.line_range(&matcher.pairs[p].lhs);
            let rhs_range = matcher.rhs.line_range(&matcher.pairs[p].rhs);
            debug_assert!(lhs_range.is_some() && rhs_range.is_some());
            Some(Group {
                pairs: vec![p],
                lhs: lhs_range?,
                rhs: rhs_range?,
            })
        })
        .collect();
    groups.sort_by_key(|g| (g.lhs, g.rhs));

    let mut merged: Vec<Group> = vec![];
    for group in groups {
        if let Some(prev) = merged.last_mut() {
            let adjacent = group.lhs.0 > prev.lhs.1
                && group.rhs.0 > prev.rhs.1
                && !matcher.lhs.has_occupied_between(prev.lhs.1, group.lhs.0)
                && !matcher.rhs.has_occupied_between(prev.rhs.1, group.rhs.0);
            if adjacent {
                prev.pairs.extend(group.pairs);
                prev.lhs.1 = group.lhs.1;
                prev.rhs.1 = group.rhs.1;
                continue;
            }
        }
        merged.push(group);
    }

    // Step 5: commit, then remove matches that point into moved code.
    let mut moves = vec![];
    for (i, group) in merged.iter().enumerate() {
        let move_id = i as MoveId + 1;
        let mut has_edits = false;
        let mut matched_nodes = 0;
        for &p in &group.pairs {
            let pair = &matcher.pairs[p];
            has_edits |= pair.has_edits;
            matched_nodes += pair.matched_nodes;
            match &pair.inner {
                None => {
                    for (l, r) in pair.lhs.iter().zip(&pair.rhs) {
                        insert_deep_moved(l, r, move_id, change_map);
                        insert_deep_moved(r, l, move_id, change_map);
                    }
                }
                Some(inner) => {
                    has_edits |= commit_fuzzy(&pair.lhs, inner, move_id, change_map);
                    has_edits |= commit_fuzzy(&pair.rhs, inner, move_id, change_map);
                }
            }
        }
        moves.push(MoveGroup {
            id: move_id,
            lhs_start: group.lhs.0.into(),
            lhs_end: group.lhs.1.into(),
            rhs_start: group.rhs.0.into(),
            rhs_end: group.rhs.1.into(),
            has_edits,
            matched_nodes,
        });
    }

    let mut moved_ids = DftHashSet::default();
    for group in &merged {
        for &p in &group.pairs {
            collect_ids(&matcher.pairs[p].lhs, &mut moved_ids);
            collect_ids(&matcher.pairs[p].rhs, &mut moved_ids);
        }
    }
    unmatch_into_moves(lhs, &moved_ids, change_map);
    unmatch_into_moves(rhs, &moved_ids, change_map);

    debug_assert!(moves_are_symmetric(lhs, change_map) && moves_are_symmetric(rhs, change_map));
    moves
}

/// Every `Moved` node points to a node that points back with the same
/// move ID, and no `Unchanged` node points at moved code.
///
/// `Unchanged` isn't required to be symmetric: slider correction can
/// already produce one-directional `Unchanged` entries.
fn moves_are_symmetric<'a>(nodes: &[&'a Syntax<'a>], change_map: &ChangeMap<'a>) -> bool {
    let mut ok = true;
    for_each_node(nodes, &mut |node| match change_map.get(node) {
        Some(ChangeKind::Unchanged(opposite)) => {
            ok &= !matches!(
                change_map.get(opposite),
                Some(
                    ChangeKind::Moved(..)
                        | ChangeKind::MovedReplacedComment(..)
                        | ChangeKind::MovedReplacedString(..)
                )
            );
        }
        Some(ChangeKind::Moved(opposite, id)) => {
            ok &= matches!(change_map.get(opposite), Some(ChangeKind::Moved(n, oid)) if n.id() == node.id() && oid == id);
        }
        _ => {}
    });
    ok
}

#[cfg(test)]
mod tests {
    use typed_arena::Arena;

    use super::*;
    use crate::diff::unchanged::mark_unchanged;
    use crate::options::DEFAULT_GRAPH_LIMIT;
    use crate::parse::syntax::{change_positions, init_all_info, MatchKind, MatchedPos};
    use crate::parse::tree_sitter_parser::{from_language, parse};

    struct Diffed<'a> {
        lhs: Vec<&'a Syntax<'a>>,
        rhs: Vec<&'a Syntax<'a>>,
        change_map: ChangeMap<'a>,
        moves: Vec<MoveGroup>,
    }

    fn outer_diff_rust<'a>(
        arena: &'a Arena<Syntax<'a>>,
        lhs_src: &str,
        rhs_src: &str,
    ) -> (Vec<&'a Syntax<'a>>, Vec<&'a Syntax<'a>>, ChangeMap<'a>) {
        let config = from_language(Language::Rust);
        let lhs = parse(arena, lhs_src, config, false);
        let rhs = parse(arena, rhs_src, config, false);
        init_all_info(&lhs, &rhs);

        let mut change_map = ChangeMap::default();
        for (lhs_section, rhs_section) in mark_unchanged(&lhs, &rhs, &mut change_map) {
            init_next_prev(&lhs_section);
            init_next_prev(&rhs_section);
            mark_syntax(
                lhs_section.first().copied(),
                rhs_section.first().copied(),
                &mut change_map,
                DEFAULT_GRAPH_LIMIT,
            )
            .unwrap();
        }
        fix_all_sliders(Language::Rust, &lhs, &mut change_map);
        fix_all_sliders(Language::Rust, &rhs, &mut change_map);
        (lhs, rhs, change_map)
    }

    fn diff_rust<'a>(arena: &'a Arena<Syntax<'a>>, lhs_src: &str, rhs_src: &str) -> Diffed<'a> {
        let (lhs, rhs, mut change_map) = outer_diff_rust(arena, lhs_src, rhs_src);
        let moves = mark_moves(
            Language::Rust,
            &lhs,
            &rhs,
            &mut change_map,
            DEFAULT_GRAPH_LIMIT,
        );
        Diffed {
            lhs,
            rhs,
            change_map,
            moves,
        }
    }

    impl Diffed<'_> {
        fn lhs_positions(&self) -> Vec<MatchedPos> {
            change_positions(&self.lhs, &self.change_map)
        }

        fn rhs_positions(&self) -> Vec<MatchedPos> {
            change_positions(&self.rhs, &self.change_map)
        }
    }

    fn lines(group: &MoveGroup) -> ((u32, u32), (u32, u32)) {
        (
            (group.lhs_start.0, group.lhs_end.0),
            (group.rhs_start.0, group.rhs_end.0),
        )
    }

    /// Every non-whitespace token on `line` is `Moved`.
    fn all_moved_on_line(mps: &[MatchedPos], line: u32) -> bool {
        let on_line: Vec<_> = mps.iter().filter(|mp| mp.pos.line.0 == line).collect();
        !on_line.is_empty()
            && on_line
                .iter()
                .all(|mp| matches!(mp.kind, MatchKind::Moved { .. }))
    }

    fn kinds_on_line(mps: &[MatchedPos], line: u32) -> Vec<&MatchKind> {
        mps.iter()
            .filter(|mp| mp.pos.line.0 == line)
            .map(|mp| &mp.kind)
            .collect()
    }

    const ALPHA: &str = "fn alpha(x: i32) -> i32 {\n    let y = x * 2;\n    println!(\"alpha {}\", y);\n    y + 1\n}\n";
    const BETA: &str = "fn beta(name: &str) -> String {\n    let greeting = format!(\"hello {}\", name);\n    greeting.to_uppercase()\n}\n";
    const GAMMA: &str =
        "fn gamma(values: &[i32]) -> i32 {\n    values.iter().map(|v| v * 3).sum()\n}\n";

    fn join(items: &[&str]) -> String {
        items.join("\n")
    }

    #[test]
    fn test_exact_function_move() {
        let arena = Arena::new();
        let d = diff_rust(
            &arena,
            &join(&[GAMMA, ALPHA, BETA]),
            &join(&[ALPHA, BETA, GAMMA]),
        );

        assert_eq!(d.moves.len(), 1);
        assert_eq!(lines(&d.moves[0]), ((0, 2), (11, 13)));
        assert!(!d.moves[0].has_edits);
        assert_eq!(d.moves[0].id, 1);

        let lhs_mps = d.lhs_positions();
        let rhs_mps = d.rhs_positions();
        for line in 0..=2 {
            assert!(all_moved_on_line(&lhs_mps, line));
            assert!(all_moved_on_line(&rhs_mps, line + 11));
        }
        assert!(lhs_mps.iter().all(|mp| !matches!(
            mp.kind,
            MatchKind::Novel { .. } | MatchKind::NovelWord { .. }
        )));
        assert!(rhs_mps.iter().all(|mp| !matches!(
            mp.kind,
            MatchKind::Novel { .. } | MatchKind::NovelWord { .. }
        )));
    }

    #[test]
    fn test_swapped_functions() {
        let arena = Arena::new();
        let d = diff_rust(&arena, &join(&[ALPHA, BETA]), &join(&[BETA, ALPHA]));

        assert_eq!(d.moves.len(), 1);
        let range = lines(&d.moves[0]);
        assert!(
            [((0, 4), (5, 9)), ((6, 9), (0, 3))].contains(&range),
            "unexpected swap move range: {range:?}"
        );
        assert!(!d.moves[0].has_edits);
        let lhs_mps = d.lhs_positions();
        let rhs_mps = d.rhs_positions();
        for line in range.0 .0..=range.0 .1 {
            assert!(all_moved_on_line(&lhs_mps, line));
        }
        for line in range.1 .0..=range.1 .1 {
            assert!(all_moved_on_line(&rhs_mps, line));
        }
    }

    #[test]
    fn test_three_way_reorder() {
        let arena = Arena::new();
        let d = diff_rust(
            &arena,
            &join(&[ALPHA, BETA, GAMMA]),
            &join(&[GAMMA, ALPHA, BETA]),
        );

        assert_eq!(d.moves.len(), 1);
        assert_eq!(lines(&d.moves[0]), ((11, 13), (0, 2)));
        assert!(!d.moves[0].has_edits);
    }

    #[test]
    fn test_moved_function_with_edit() {
        let arena = Arena::new();
        let gamma_edited = GAMMA.replace("v * 3", "v * 4");
        let d = diff_rust(
            &arena,
            &join(&[ALPHA, BETA, GAMMA]),
            &join(&[&gamma_edited, ALPHA, BETA]),
        );

        assert_eq!(d.moves.len(), 1);
        assert_eq!(lines(&d.moves[0]), ((11, 13), (0, 2)));
        assert!(d.moves[0].has_edits);

        let rhs_mps = d.rhs_positions();
        assert!(all_moved_on_line(&rhs_mps, 0));
        let edited_line = kinds_on_line(&rhs_mps, 1);
        assert!(edited_line
            .iter()
            .any(|k| matches!(k, MatchKind::Novel { .. })));
        assert!(edited_line
            .iter()
            .any(|k| matches!(k, MatchKind::Moved { .. })));
    }

    #[test]
    fn test_moved_function_with_rename() {
        let arena = Arena::new();
        let alpha_renamed = ALPHA.replace(" y", " z").replace("y)", "z)");
        let d = diff_rust(
            &arena,
            &join(&[ALPHA, BETA, GAMMA]),
            &join(&[BETA, GAMMA, &alpha_renamed]),
        );

        assert_eq!(d.moves.len(), 1);
        assert_eq!(lines(&d.moves[0]), ((0, 4), (9, 13)));
        assert!(d.moves[0].has_edits);

        let lhs_mps = d.lhs_positions();
        let rhs_mps = d.rhs_positions();
        assert!(all_moved_on_line(&lhs_mps, 0));
        assert!(all_moved_on_line(&rhs_mps, 9));
        for line in 1..=3 {
            let kinds = kinds_on_line(&lhs_mps, line);
            assert!(kinds.iter().any(|k| matches!(k, MatchKind::Novel { .. })));
            assert!(kinds.iter().any(|k| matches!(k, MatchKind::Moved { .. })));
        }
        for line in 10..=12 {
            let kinds = kinds_on_line(&rhs_mps, line);
            assert!(kinds.iter().any(|k| matches!(k, MatchKind::Novel { .. })));
            assert!(kinds.iter().any(|k| matches!(k, MatchKind::Moved { .. })));
        }
    }

    #[test]
    fn test_moved_function_with_added_visibility() {
        let arena = Arena::new();
        let gamma_pub = format!("pub {}", GAMMA);
        let d = diff_rust(
            &arena,
            &join(&[ALPHA, BETA, GAMMA]),
            &join(&[&gamma_pub, ALPHA, BETA]),
        );

        assert_eq!(d.moves.len(), 1);
        assert_eq!(lines(&d.moves[0]), ((11, 13), (0, 2)));
        assert!(d.moves[0].has_edits);

        let rhs_mps = d.rhs_positions();
        let first_line = kinds_on_line(&rhs_mps, 0);
        assert!(matches!(first_line[0], MatchKind::Novel { .. }));
        assert!(first_line[1..]
            .iter()
            .all(|k| matches!(k, MatchKind::Moved { .. })));
    }

    #[test]
    fn test_block_extracted_into_helper() {
        let arena = Arena::new();
        let lhs = "fn main() {
    let config = load_config(\"app.toml\");
    let conn = connect(config.host, config.port);
    let total = compute(conn.id, 2);
    println!(\"{}\", total + offset(conn.id));
    conn.shutdown(config.timeout_secs);
    report_status(config.name, \"done\");
}
";
        let rhs = "fn main() {
    let config = load_config(\"app.toml\");
    let conn = connect(config.host, config.port);
    helper(&conn);
    conn.shutdown(config.timeout_secs);
    report_status(config.name, \"done\");
}

fn helper(conn: &Conn) {
    let total = compute(conn.id, 2);
    println!(\"{}\", total + offset(conn.id));
}
";
        let d = diff_rust(&arena, lhs, rhs);

        assert_eq!(d.moves.len(), 1);
        assert_eq!(lines(&d.moves[0]), ((3, 4), (9, 10)));
        assert!(!d.moves[0].has_edits);
    }

    #[test]
    fn test_sibling_run_moved_within_function() {
        let arena = Arena::new();
        let lhs = "fn run() {
    let first = load_config(\"app.toml\");
    let second = connect(first.host, first.port);
    let third = second.query(\"select 1\");
    setup_logging();
    start_metrics_server(8080);
    register_signal_handlers();
    finalize(third);
}
";
        let rhs = "fn run() {
    setup_logging();
    start_metrics_server(8080);
    register_signal_handlers();
    let first = load_config(\"app.toml\");
    let second = connect(first.host, first.port);
    let third = second.query(\"select 1\");
    finalize(third);
}
";
        let d = diff_rust(&arena, lhs, rhs);

        assert_eq!(d.moves.len(), 1);
        let range = lines(&d.moves[0]);
        assert!(
            [((1, 3), (4, 6)), ((4, 6), (1, 3))].contains(&range),
            "unexpected sibling-run move range: {range:?}"
        );
        assert!(!d.moves[0].has_edits);
    }

    #[test]
    fn test_reindented_move() {
        let arena = Arena::new();
        // `mod inner` is intentionally larger than `helper` so outer diff keeps
        // `mod inner` unchanged and moves `helper` from column 0 into column 4.
        let lhs = "fn helper(values: &[i32]) -> i32 {
    values.iter().map(|v| v * 3).sum()
}

mod inner {
    pub fn keep(items: &[u32]) -> u32 {
        let base = items.iter().copied().sum::<u32>();
        let bonus = items.len() as u32 * 7;
        base + bonus + 42
    }
}
";
        let rhs = "mod inner {
    pub fn keep(items: &[u32]) -> u32 {
        let base = items.iter().copied().sum::<u32>();
        let bonus = items.len() as u32 * 7;
        base + bonus + 42
    }

    fn helper(values: &[i32]) -> i32 {
        values.iter().map(|v| v * 3).sum()
    }
}
";
        let d = diff_rust(&arena, lhs, rhs);

        assert_eq!(d.moves.len(), 1);
        assert_eq!(lines(&d.moves[0]), ((0, 2), (7, 9)));
        assert!(!d.moves[0].has_edits);
    }

    #[test]
    fn test_copied_function_is_not_a_move() {
        let arena = Arena::new();
        let d = diff_rust(&arena, &join(&[ALPHA, BETA]), &join(&[ALPHA, BETA, ALPHA]));

        assert!(d.moves.is_empty());
        assert!(d
            .rhs_positions()
            .iter()
            .all(|mp| !matches!(mp.kind, MatchKind::Moved { .. })));
    }

    #[test]
    fn test_tiny_statement_is_not_a_move() {
        let arena = Arena::new();
        let lhs = "fn f() {\n    return;\n    work_a(1, 2);\n    work_b(3, 4);\n}\n";
        let rhs = "fn f() {\n    work_a(1, 2);\n    work_b(3, 4);\n    return;\n}\n";
        let d = diff_rust(&arena, lhs, rhs);

        assert!(d.moves.is_empty());
    }

    #[test]
    fn test_in_place_edit_is_not_a_move() {
        let arena = Arena::new();
        let gamma_edited = "fn gamma(values: &[i32]) -> i32 {\n    let total: i32 = values.iter().map(|v| v * 3).sum();\n    total + 1\n}\n";
        let d = diff_rust(
            &arena,
            &join(&[ALPHA, GAMMA, BETA]),
            &join(&[ALPHA, gamma_edited, BETA]),
        );

        assert!(d.moves.is_empty());
    }

    #[test]
    fn test_moves_keep_unchanged_alignment_monotonic() {
        let arena = Arena::new();
        let gamma_edited = GAMMA.replace("v * 3", "v * 4");
        let cases = [
            (
                join(&[ALPHA, BETA, GAMMA]),
                join(&[&gamma_edited, ALPHA, BETA]),
            ),
            (join(&[GAMMA, ALPHA, BETA]), join(&[BETA, GAMMA, ALPHA])),
        ];

        for (lhs, rhs) in cases {
            let d = diff_rust(&arena, &lhs, &rhs);
            assert!(!d.moves.is_empty());
            assert!(moves_are_symmetric(&d.lhs, &d.change_map));
            assert!(moves_are_symmetric(&d.rhs, &d.change_map));

            for mps in [d.lhs_positions(), d.rhs_positions()] {
                let mut pairs: Vec<(u32, u32)> = mps
                    .iter()
                    .filter_map(|mp| match &mp.kind {
                        MatchKind::UnchangedToken { opposite_pos, .. }
                        | MatchKind::UnchangedPartOfNovelItem { opposite_pos, .. } => {
                            Some((mp.pos.line.0, opposite_pos[0].line.0))
                        }
                        _ => None,
                    })
                    .collect();
                pairs.sort_unstable();
                assert!(pairs.windows(2).all(|w| w[0].1 <= w[1].1), "{:?}", pairs);
            }
        }
    }

    #[test]
    fn test_different_node_kind_is_not_a_move() {
        let arena = Arena::new();
        // `if` and `while` share nearly all tokens (`ready && active`, `{ break; }`)
        // and no child subtree has >= MOVE_MIN_NODES, so only `same_kind`'s
        // leading-keyword check (`"if"` vs `"while"`) prevents pairing them.
        let lhs = "fn host(ready: bool, active: bool) {
    loop {
        if ready && active {
            break;
        }
        let a = compute_step(1, 2, 3);
        let b = compute_step(4, 5, 6);
        record_metric(\"loop\", a + b);
    }
}
";
        let rhs = "fn host(ready: bool, active: bool) {
    loop {
        let a = compute_step(1, 2, 3);
        let b = compute_step(4, 5, 6);
        record_metric(\"loop\", a + b);
        while ready && active {
            break;
        }
    }
}
";
        let d = diff_rust(&arena, lhs, rhs);
        assert!(d.moves.is_empty(), "unexpected moves: {:?}", d.moves);
    }

    #[test]
    fn test_exact_match_ambiguity_not_a_move() {
        let arena = Arena::new();
        // Standalone multi-line block comments are atoms (only handled by
        // `exact_subtrees`, never `fuzzy_subtrees`). Deleting two identical
        // copies on LHS and adding one on RHS triggers `l.len() != r.len()`,
        // and moving 5 identical copies triggers `l.len() > 4`.
        let block =
            "/* Shared explanatory comment block\n   spanning multiple lines for moves. */\n";
        let lhs_unbalanced = join(&[block, block, ALPHA, BETA]);
        let rhs_unbalanced = join(&[ALPHA, BETA, block]);
        let d_unbalanced = diff_rust(&arena, &lhs_unbalanced, &rhs_unbalanced);
        assert!(
            d_unbalanced.moves.is_empty(),
            "expected ambiguous 2-to-1 exact match to be skipped: {:?}",
            d_unbalanced.moves
        );

        let lhs_many = join(&[block, block, block, block, block, ALPHA, BETA]);
        let rhs_many = join(&[ALPHA, BETA, block, block, block, block, block]);
        let d_many = diff_rust(&arena, &lhs_many, &rhs_many);
        assert!(
            d_many.moves.is_empty(),
            "expected 5-to-5 exact match above ambiguity cap to be skipped: {:?}",
            d_many.moves
        );
    }

    #[test]
    fn test_multiline_comment_and_string_moves() {
        let arena = Arena::new();
        // Multi-line comment >= 20 non-whitespace chars is detected as a move.
        let long_comment =
            "/* Detailed protocol explanation\n   spanning multiple comment lines. */\n";
        let d_long = diff_rust(
            &arena,
            &join(&[long_comment, ALPHA, BETA]),
            &join(&[ALPHA, BETA, long_comment]),
        );
        assert_eq!(d_long.moves.len(), 1);
        assert_eq!(lines(&d_long.moves[0]), ((0, 1), (11, 12)));
        assert!(!d_long.moves[0].has_edits);

        // Short multi-line comment (< 20 non-whitespace chars) is rejected.
        let short_comment = "/* hi\n   ok */\n";
        let d_short = diff_rust(
            &arena,
            &join(&[short_comment, ALPHA, BETA]),
            &join(&[ALPHA, BETA, short_comment]),
        );
        assert!(
            d_short.moves.is_empty(),
            "short comment should not be a move: {:?}",
            d_short.moves
        );

        // Multi-line string literal containing an empty middle line must emit
        // `MatchKind::Moved` on every line, including the empty line.
        let str_fn = "fn banner() -> &'static str {\n    \"line one text\n\nline three text\"\n}\n";
        let d_str = diff_rust(
            &arena,
            &join(&[str_fn, ALPHA, BETA]),
            &join(&[ALPHA, BETA, str_fn]),
        );
        assert_eq!(d_str.moves.len(), 1);
        assert_eq!(lines(&d_str.moves[0]), ((0, 4), (11, 15)));
        let lhs_mps = d_str.lhs_positions();
        let rhs_mps = d_str.rhs_positions();
        assert!(all_moved_on_line(&lhs_mps, 2));
        assert!(all_moved_on_line(&rhs_mps, 13));
    }

    #[test]
    fn test_single_line_fuzzy_move_with_unchanged_descendant() {
        let arena = Arena::new();
        let lhs = "fn one_line(a: i32) -> i32 { let x = a * 10 + 1; x + 20 }\n\nfn anchor_a(x: i32) -> i32 {\n    let a = x + 1;\n    println!(\"a {}\", a);\n    a * 2\n}\n";
        let rhs = "const TAG: u8 = 10;\n\nfn anchor_a(x: i32) -> i32 {\n    let a = x + 1;\n    println!(\"a {}\", a);\n    a * 2\n}\n\nfn one_line(a: i32) -> i32 { let x = a * 10 + 2; x + 20 }\n";
        let (lhs_roots, rhs_roots, mut change_map) = outer_diff_rust(&arena, lhs, rhs);

        let lhs_ix = SideIndex::new(&lhs_roots, &change_map);
        let fn_i = lhs_ix.of(lhs_roots[0]);
        assert!(
            lhs_ix.unchanged_spans[fn_i] > 0,
            "expected outer diff to leave >= 1 unchanged span inside `one_line`"
        );
        assert!(
            !Matcher::is_unchanged_container(&lhs_ix, fn_i, &change_map),
            "`one_line` must not be an unchanged container"
        );

        let moves = mark_moves(
            Language::Rust,
            &lhs_roots,
            &rhs_roots,
            &mut change_map,
            DEFAULT_GRAPH_LIMIT,
        );
        assert_eq!(moves.len(), 1, "moves: {moves:?}");
        assert_eq!(lines(&moves[0]), ((0, 0), (8, 8)));
        assert!(moves[0].has_edits);

        let neg_lhs = "fn run(a: i32, b: i32, c: i32, d: i32) -> i32 {
    let first = compute_val(a, b, c, d, 1);
    mid_one(a, b);
    mid_two(c, d);
    let second = fallback(a);
    first + second
}
";
        let neg_rhs = "fn run(a: i32, b: i32, c: i32, d: i32) -> i32 {
    let first = fallback(a);
    mid_one(a, b);
    mid_two(c, d);
    let second = compute_val(a, b, c, d, 2);
    first + second
}
";
        let d_neg = diff_rust(&arena, neg_lhs, neg_rhs);
        assert!(
            d_neg.moves.is_empty(),
            "inline single-line sub-expression on unchanged line must not be a move: {:?}",
            d_neg.moves
        );
    }

    #[test]
    fn test_multiple_moves_separated_by_occupied_line_and_coalescing() {
        let arena = Arena::new();
        let delta =
            "fn delta(flag: bool) -> &'static str {\n    if flag { \"enabled\" } else { \"disabled\" }\n}\n";

        // Two moved functions separated by an unchanged anchor on both sides
        // must remain two distinct MoveGroups (#1 and #2) with distinct move_ids.
        let lhs_sep = join(&[GAMMA, ALPHA, delta, BETA]);
        let rhs_sep = join(&[ALPHA, GAMMA, BETA, delta]);
        let d_sep = diff_rust(&arena, &lhs_sep, &rhs_sep);
        assert_eq!(d_sep.moves.len(), 2, "moves: {:?}", d_sep.moves);
        assert_eq!(d_sep.moves[0].id, 1);
        assert_eq!(d_sep.moves[1].id, 2);
        assert_eq!(lines(&d_sep.moves[0]), ((0, 2), (6, 8)));
        assert_eq!(lines(&d_sep.moves[1]), ((10, 12), (15, 17)));
        let lhs_mps = d_sep.lhs_positions();
        assert!(
            lhs_mps
                .iter()
                .any(|mp| matches!(mp.kind, MatchKind::Moved { move_id: 1, .. })
                    && mp.pos.line.0 == 0)
        );
        assert!(lhs_mps.iter().any(
            |mp| matches!(mp.kind, MatchKind::Moved { move_id: 2, .. }) && mp.pos.line.0 == 10
        ));

        // Two adjacent moved functions separated only by a blank line (one exact,
        // one edited) coalesce into a single MoveGroup with `has_edits == true`.
        let delta_edited = delta.replace("\"disabled\"", "\"paused\"");
        let lhs_adj = join(&[GAMMA, delta, ALPHA, BETA]);
        let rhs_adj = join(&[ALPHA, BETA, GAMMA, &delta_edited]);
        let d_adj = diff_rust(&arena, &lhs_adj, &rhs_adj);
        assert_eq!(d_adj.moves.len(), 1, "moves: {:?}", d_adj.moves);
        assert_eq!(lines(&d_adj.moves[0]), ((0, 6), (11, 17)));
        assert!(d_adj.moves[0].has_edits);
    }

    #[test]
    fn test_adds_outside_absorbed_rejects_unrelated_outer_container() {
        let arena = Arena::new();
        // `if flag_old` is Novel and contains unchanged `keep_anchor();` plus
        // an already-claimed exact sibling-run move. The outer `if` candidate
        // only adds `if` outside the absorbed move, so `adds_outside_absorbed`
        // must reject swallowing the outer `if` and keep only the clean inner move.
        let lhs = "fn host(flag_old: bool, flag_new: bool) {
    if flag_old {
        keep_anchor(100, 200);
        moved_inner_a(1, 2, 3);
        moved_inner_b(4, 5, 6);
    }
    mid_anchor_1(10, 20);
    mid_anchor_2(30, 40);
}
";
        let rhs = "fn host(flag_old: bool, flag_new: bool) {
    keep_anchor(100, 200);
    mid_anchor_1(10, 20);
    mid_anchor_2(30, 40);
    if flag_new {
        moved_inner_a(1, 2, 3);
        moved_inner_b(4, 5, 6);
    }
}
";
        let d = diff_rust(&arena, lhs, rhs);

        assert_eq!(d.moves.len(), 1, "moves: {:?}", d.moves);
        assert_eq!(lines(&d.moves[0]), ((3, 4), (5, 6)));
        assert!(!d.moves[0].has_edits);
    }

    #[test]
    fn test_displaced_pairs_predicates() {
        let arena = Arena::new();

        // 1. Non-displaced in-place fuzzy pair must be rejected by Step 3.
        let lhs_inplace = join(&[
            ALPHA,
            "fn old_worker(input: &[i32]) -> i32 {\n    let mut acc = 1;\n    for v in input {\n        acc += v * 3;\n    }\n    acc + 10\n}\n",
            BETA,
        ]);
        let rhs_inplace = join(&[
            ALPHA,
            "fn new_worker(items: &[i32]) -> i32 {\n    let mut sum = 1;\n    for v in items {\n        sum += v * 3;\n    }\n    sum + 10\n}\n",
            BETA,
        ]);
        let d_inplace = diff_rust(&arena, &lhs_inplace, &rhs_inplace);
        assert!(
            d_inplace.moves.is_empty(),
            "in-place rewrite must not be reported as a move: {:?}",
            d_inplace.moves
        );

        // 2. Direct `Matcher::displaced_pairs` check covering `changed_container`
        // alone (no crossing of unchanged anchors and no other moves): moving
        // a function from inside `mod inner` to top-level immediately after `mod inner`.
        let config = from_language(Language::Rust);
        let lhs_c_src = "mod inner {\n    fn keep() -> u32 { 1 }\n    fn moved_fn(v: i32) -> i32 { v * 3 }\n}\n";
        let rhs_c_src =
            "mod inner {\n    fn keep() -> u32 { 1 }\n}\nfn moved_fn(v: i32) -> i32 { v * 3 }\n";
        let lhs_c = parse(&arena, lhs_c_src, config, false);
        let rhs_c = parse(&arena, rhs_c_src, config, false);
        init_all_info(&lhs_c, &rhs_c);
        // Mark only `mod inner` unchanged so `moved_fn` sits inside an unchanged
        // container on LHS and at top-level (no container) on RHS, without
        // crossing any unchanged node's pre-order span.
        let mut cm_container = ChangeMap::default();
        cm_container.insert(lhs_c[0], ChangeKind::Unchanged(rhs_c[0]));
        cm_container.insert(rhs_c[0], ChangeKind::Unchanged(lhs_c[0]));
        let lhs_ix = SideIndex::new(&lhs_c, &cm_container);
        let lhs_moved = lhs_ix
            .nodes
            .iter()
            .enumerate()
            .find_map(|(i, &n)| {
                (matches!(n, Syntax::List { .. })
                    && lhs_ix.lines[i] == Some((2, 2))
                    && leading_keyword(n) == Some("fn"))
                .then_some(n)
            })
            .expect("lhs moved_fn");
        let rhs_moved = rhs_c[1];
        let mut container_matcher = Matcher {
            lhs: lhs_ix,
            rhs: SideIndex::new(&rhs_c, &cm_container),
            pairs: vec![],
        };
        container_matcher.try_claim_exact(vec![lhs_moved], vec![rhs_moved]);
        assert_eq!(container_matcher.pairs.len(), 1);
        assert_eq!(container_matcher.displaced_pairs(&cm_container), vec![0]);

        // 3. Direct `Matcher::displaced_pairs` check covering `crosses_move`
        // with zero unchanged anchors and rejecting a non-displaced pair.
        let lhs_src = join(&[ALPHA, BETA]);
        let rhs_src = join(&[BETA, ALPHA]);
        let lhs_roots = parse(&arena, &lhs_src, config, false);
        let rhs_roots = parse(&arena, &rhs_src, config, false);
        init_all_info(&lhs_roots, &rhs_roots);
        let empty_cm = ChangeMap::default();
        let mut crossing = Matcher {
            lhs: SideIndex::new(&lhs_roots, &empty_cm),
            rhs: SideIndex::new(&rhs_roots, &empty_cm),
            pairs: vec![],
        };
        crossing.try_claim_exact(vec![lhs_roots[0]], vec![rhs_roots[1]]);
        crossing.try_claim_exact(vec![lhs_roots[1]], vec![rhs_roots[0]]);
        assert_eq!(crossing.pairs.len(), 2);
        assert_eq!(crossing.displaced_pairs(&empty_cm), vec![0, 1]);

        // Same order, zero unchanged anchors, same top-level container -> neither displaced.
        let mut non_crossing = Matcher {
            lhs: SideIndex::new(&lhs_roots, &empty_cm),
            rhs: SideIndex::new(&lhs_roots, &empty_cm),
            pairs: vec![],
        };
        non_crossing.try_claim_exact(vec![lhs_roots[0]], vec![lhs_roots[0]]);
        non_crossing.try_claim_exact(vec![lhs_roots[1]], vec![lhs_roots[1]]);
        assert_eq!(non_crossing.pairs.len(), 2);
        assert!(non_crossing.displaced_pairs(&empty_cm).is_empty());
    }

    #[test]
    fn test_max_bag_work_budget_isolation() {
        let arena = Arena::new();
        let depth = 170;
        let elems = (0..6500)
            .map(|i| format!("{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut big_moved = String::from("fn huge_moved() {\n");
        for _ in 0..depth {
            big_moved.push_str("{ ");
        }
        big_moved.push_str("let _a = [");
        big_moved.push_str(&elems);
        big_moved.push_str("];");
        for _ in 0..depth {
            big_moved.push_str(" }");
        }
        big_moved.push_str("\n}\n");

        let delta =
            "fn delta(flag: bool) -> &'static str {\n    if flag { \"on\" } else { \"off\" }\n}\n";
        let gamma_edited = GAMMA.replace("v * 3", "v * 4");
        let lhs = join(&[&big_moved, ALPHA, GAMMA, BETA, delta]);
        let rhs = join(&[ALPHA, BETA, &gamma_edited, delta, &big_moved]);

        let (lhs_roots, rhs_roots, mut change_map) = outer_diff_rust(&arena, &lhs, &rhs);

        let lhs_ix = SideIndex::new(&lhs_roots, &change_map);
        let big_end = lhs_ix.end[lhs_ix.of(lhs_roots[0])];
        let unbudgeted_work: usize = Matcher::candidates(&lhs_ix, false)
            .into_iter()
            .filter(|&i| i < big_end && matches!(lhs_ix.nodes[i], Syntax::List { .. }))
            .map(|i| lhs_ix.end[i] - i)
            .sum();
        assert!(
            unbudgeted_work > MAX_BAG_WORK,
            "expected > {MAX_BAG_WORK} potential work in `big_moved`, got {unbudgeted_work}"
        );

        let moves = mark_moves(
            Language::Rust,
            &lhs_roots,
            &rhs_roots,
            &mut change_map,
            DEFAULT_GRAPH_LIMIT,
        );
        assert_eq!(moves.len(), 2, "moves: {moves:?}");
        assert!(!moves[0].has_edits);
        assert_eq!(lines(&moves[0]), ((0, 2), (19, 21)));
        assert!(moves[1].has_edits);
        assert_eq!(lines(&moves[1]), ((10, 12), (11, 13)));
    }

    #[test]
    fn test_precomputed_significance_matches_reference() {
        let arena = Arena::new();
        let src = format!(
            "mod docs {{\n    // Detailed protocol explanation\n    // spanning multiple comment lines.\n}}\nmod tiny {{\n    // hi\n    // ok\n}}\nmod split {{\n    // abcdefghij\n    // klmnopqrst\n}}\nfn kw() {{\n    loop {{\n        break;\n        continue;\n        return;\n    }}\n    call(\n        arg,\n    );\n    let _ = \"a\nb\";\n}}\nfn two() {{\n    foo\n}}\nmod twenty {{\n    // abcdefgh\n    // abcdefgh\n}}\nmod nineteen {{\n    // abcdefgh\n    // abcdefg\n}}\nfn kw2() {{\n    return\n        x;\n}}\n{ALPHA}{BETA}"
        );
        let roots = parse(&arena, &src, from_language(Language::Rust), false);
        init_all_info(&roots, &[]);
        let ix = SideIndex::new(&roots, &ChangeMap::default());
        for (i, &n) in ix.nodes.iter().enumerate() {
            assert_eq!(ix.significant[i], is_significant(&[n]), "node {i}: {n:?}");
        }
    }
}
