//! Generate Alpenglow block lineages with forks, Fast Leader Handover (`optimistic_parent`),
//! turbine delivery/repair races, and certificates within `<20%` Byzantine bounds from
//! `grammars/rotor_tree.fan`, and flatten each lineage into a valid action list.
//!
//! Usage:
//! ```text
//! RUSTFLAGS="-Znext-solver" cargo +nightly run -p fandango-targets --example rotor_tree -- \
//!     [-n ITERATIONS] [-s SEED] [-d DEPTH] [-w SLOT_MAX] [-o OUT_DIR]
//! ```

extern crate alloc;

use anyhow::{Context, Error};
use clap::Parser;
use core::convert::Infallible;
use core::fmt::Write;
use fandango::Fandango;
use fandango::generation::Generated;
use fandango::tuple_list::tuple_list;
use fandango::visitor::Visitor;
use fandango::visitor::write::WriteVisitor;
use fandango_runtime::operators::DepthLimiter;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

/// Base for the grammar stored in `rotor_tree.fan`.
#[derive(Fandango)]
#[fandango(grammar = "grammars/rotor_tree.fan", parse = false)]
pub struct RotorTree(Infallible);

/// Generate Alpenglow lineages and action schedules.
#[derive(Parser)]
struct Args {
    /// Number of lineages to generate
    #[arg(short = 'n', long, default_value = "5")]
    iterations: usize,

    /// Reproducible RNG seed [default: OS entropy]
    #[arg(short, long)]
    seed: Option<u64>,

    /// Grammar depth limit, which bounds how many blocks a lineage can have
    #[arg(short, long, default_value = "256")]
    depth: usize,

    /// Slots in rotor's window: drops anything at or past `root + slot_max`
    #[arg(short = 'w', long, default_value = "16")]
    slot_max: usize,

    /// Directory to write each lineage to as `<ITERATION>.json`
    #[arg(short, long)]
    out_dir: Option<PathBuf>,
}

const GAP_ONE_IN: u32 = 4;
const OPEN_TIP_ONE_IN: u32 = 3;
const IMPLIED_ONE_IN: u32 = 4;
const REPAIR_ONE_IN: u32 = 2;
const SKIPPED_FORKS: [(usize, u32); 6] = [(0, 3), (1, 2), (2, 1), (3, 1), (4, 1), (5, 1)];
const DEAD_ONE_IN: u32 = 4;
const LEADER_WINDOW_SLOTS: usize = 4;
const FLH_ONE_IN: u32 = 2;
const MAX_NOTAR_FALLBACK_BLOCKS: usize = 4;
const MAX_NOTAR_FALLBACK_WITH_NOTAR: usize = 1;
const FINAL_FAST_ONE_IN: u32 = 2;
const NOTAR_FALLBACK_LINEAGE_ONE_IN: u32 = 2;
const NOTAR_FALLBACK_FORK_ONE_IN: u32 = 2;

/// Certificate(s) emitted for a block (mutually exclusive under Alpenglow rules).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Cert {
    #[default]
    None,
    /// `NOTAR` certificate only.
    Notar,
    /// `NOTAR_FALLBACK` certificate only.
    NotarFallback,
    /// Slow finalization: `NOTAR` + `FINAL`.
    Final,
    /// One-round fast finalization: `FINAL_FAST` alone.
    FinalFast,
}

impl Cert {
    fn is_certified(self) -> bool {
        self != Self::None
    }
    fn is_direct_final(self) -> bool {
        matches!(self, Self::Final | Self::FinalFast)
    }
    fn has_notar(self) -> bool {
        matches!(self, Self::Notar | Self::Final)
    }
}

/// How a block's shreds are delivered over turbine.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TurbineMode {
    /// Every shred arrives in one `TURBINE` action.
    #[default]
    Full,
    /// Split into `TURBINE_PREFIX` and `TURBINE_SUFFIX`.
    Split,
    /// Incomplete subset of shreds (`TURBINE_PARTIAL`).
    Partial,
    /// Omitted completely (forks only).
    None,
}

/// A block in the scenario: lineage blocks come first (`version == 0`), followed by forks.
#[derive(Default)]
struct Block {
    slot: usize,
    /// `0` for the lineage block (`a`), `1..` for forks (`b`, `c`, ...).
    version: u8,
    /// Parent block index, or `None` for genesis (`0`).
    parent: Option<usize>,
    /// Lineage block index sharing this slot, or `None` in a skipped slot.
    lineage: Option<usize>,
    finalized: bool,
    repairable: bool,
    dead: bool,
    cert: Cert,
    /// Optimistic parent on a window-start block before `UpdateParent`.
    optimistic_parent: Option<usize>,
    turbine: TurbineMode,
}

fn label(blocks: &[Block], b: Option<usize>) -> String {
    b.map_or_else(
        || "0".to_string(),
        |b| format!("{}{}", blocks[b].slot, char::from(b'a' + blocks[b].version)),
    )
}

fn parent_label(blocks: &[Block], b: usize) -> String {
    label(blocks, blocks[b].parent)
}

fn replay(blocks: &[Block], b: usize) -> &'static str {
    let mut above = blocks[b].parent;
    while let Some(a) = above {
        if blocks[a].dead {
            return "maybe";
        }
        above = blocks[a].parent;
    }
    let block = &blocks[b];
    if block.version > 0 {
        return "maybe";
    }
    let has_forks = blocks.iter().any(|o| o.slot == block.slot && o.version > 0);
    if block.finalized || (block.repairable && !has_forks) {
        "yes"
    } else {
        "maybe"
    }
}

fn pick_skipped_forks(rng: &mut StdRng) -> usize {
    let total: u32 = SKIPPED_FORKS.iter().map(|&(_, w)| w).sum();
    let mut pick = rng.random_range(0..total);
    for &(count, weight) in &SKIPPED_FORKS {
        if pick < weight {
            return count;
        }
        pick -= weight;
    }
    0
}

fn pick_fork_parent(blocks: &[Block], slot: usize, b: usize, rng: &mut StdRng) -> Option<usize> {
    let earlier: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, blk)| blk.slot < slot)
        .map(|(i, _)| i)
        .collect();
    if earlier.is_empty() || rng.random_bool(0.5) {
        b.checked_sub(1)
    } else {
        Some(earlier[rng.random_range(0..earlier.len())])
    }
}

/// Build lineage blocks, skipped-slot forks, and same-slot forks, and assign `dead` flags.
fn plan(forks: &[usize], slot_max: usize, rng: &mut StdRng) -> Vec<Block> {
    let mut slots = Vec::with_capacity(forks.len());
    let mut slot = 0;
    for _ in forks {
        let after = slot;
        slot += 1;
        while slot + 1 < after + slot_max && rng.random_ratio(1, GAP_ONE_IN) {
            slot += 1;
        }
        slots.push(slot);
    }

    let finals = if rng.random_ratio(1, OPEN_TIP_ONE_IN) { forks.len() - 1 } else { forks.len() };
    let mut certified_slot = 0;
    let mut blocks = Vec::with_capacity(forks.len());
    for (b, _) in forks.iter().enumerate() {
        let finalized = b < finals;
        let needed = slots.get(b + 1).is_some_and(|&next| next >= certified_slot + slot_max);
        let direct =
            finalized && (needed || b + 1 == finals || !rng.random_ratio(1, IMPLIED_ONE_IN));
        if direct {
            certified_slot = slots[b];
        }
        let cert = if direct {
            Cert::Final
        } else if finalized {
            Cert::Notar
        } else {
            Cert::None
        };
        blocks.push(Block {
            slot: slots[b],
            version: 0,
            parent: b.checked_sub(1),
            lineage: Some(b),
            finalized,
            repairable: finalized || rng.random_ratio(1, REPAIR_ONE_IN),
            cert,
            ..Block::default()
        });
    }

    for (b, &count) in forks.iter().enumerate() {
        let prev_slot = b.checked_sub(1).map_or(0, |prev| slots[prev]);
        for s in prev_slot + 1..slots[b] {
            let skipped = pick_skipped_forks(rng);
            let rep = (skipped > 0 && rng.random_ratio(1, REPAIR_ONE_IN))
                .then(|| rng.random_range(0..skipped));
            for (i, version) in (1u8..).take(skipped).enumerate() {
                let parent = pick_fork_parent(&blocks, s, b, rng);
                blocks.push(Block {
                    slot: s,
                    version,
                    parent,
                    repairable: rep == Some(i),
                    ..Block::default()
                });
            }
        }
        for version in (1u8..).take(count) {
            let parent = pick_fork_parent(&blocks, slots[b], b, rng);
            blocks.push(Block {
                slot: slots[b],
                version,
                parent,
                lineage: Some(b),
                ..Block::default()
            });
        }
    }

    for block in &mut blocks {
        block.dead = !block.finalized && rng.random_ratio(1, DEAD_ONE_IN);
    }
    blocks
}

fn skipped_slots(blocks: &[Block]) -> BTreeSet<usize> {
    let mut skipped = BTreeSet::new();
    let mut after = 0;
    for block in blocks.iter().filter(|b| b.finalized) {
        skipped.extend(after + 1..block.slot);
        after = block.slot;
    }
    skipped
}

fn is_cert_eligible(blocks: &[Block], idx: usize, skipped: &BTreeSet<usize>) -> bool {
    let b = &blocks[idx];
    if b.dead {
        return false;
    }
    let parent_slot = match b.parent {
        None => 0,
        Some(p) if blocks[p].cert.is_certified() => blocks[p].slot,
        Some(_) => return false,
    };
    if parent_slot + 1 == b.slot {
        return true;
    }
    let is_window_start = b.slot == 1 || b.slot.is_multiple_of(LEADER_WINDOW_SLOTS);
    is_window_start && (parent_slot + 1..b.slot).all(|g| skipped.contains(&g))
}

/// Assign `FINAL_FAST`, `NOTAR`, and `NOTAR_FALLBACK` certificates within Alpenglow `<20%` bounds.
fn assign_certs(blocks: &mut [Block], rng: &mut StdRng) {
    let skipped = skipped_slots(blocks);
    let mut by_slot: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, b) in blocks.iter().enumerate() {
        by_slot.entry(b.slot).or_default().push(i);
    }

    for indices in by_slot.values() {
        let lineage = indices.iter().copied().find(|&i| blocks[i].version == 0);
        if let Some(l) = lineage
            && blocks[l].cert == Cert::Final
        {
            if rng.random_ratio(1, FINAL_FAST_ONE_IN) {
                blocks[l].cert = Cert::FinalFast;
            }
            continue;
        }

        if let Some(l) = lineage {
            if blocks[l].finalized {
                if rng.random_ratio(1, NOTAR_FALLBACK_LINEAGE_ONE_IN) {
                    blocks[l].cert = Cert::NotarFallback;
                }
            } else if is_cert_eligible(blocks, l, &skipped) {
                blocks[l].cert = match rng.random_range(0..4u32) {
                    0 => Cert::Notar,
                    1 => Cert::NotarFallback,
                    _ => Cert::None,
                };
            }
        }

        let has_notar = indices.iter().any(|&i| blocks[i].cert.has_notar());
        let existing_nf = indices.iter().filter(|&&i| blocks[i].cert == Cert::NotarFallback).count();
        let cap = if has_notar { MAX_NOTAR_FALLBACK_WITH_NOTAR } else { MAX_NOTAR_FALLBACK_BLOCKS };
        let remaining = cap.saturating_sub(existing_nf);
        if remaining == 0 {
            continue;
        }

        let mut eligible: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&i| blocks[i].version > 0 && is_cert_eligible(blocks, i, &skipped))
            .collect();
        eligible.shuffle(rng);

        let mut added = 0;
        for f in eligible {
            if added >= remaining {
                break;
            }
            if rng.random_ratio(1, NOTAR_FALLBACK_FORK_ONE_IN) {
                blocks[f].cert = Cert::NotarFallback;
                added += 1;
            }
        }
    }

    validate_certs(blocks, &skipped);
}

fn validate_certs(blocks: &[Block], skipped: &BTreeSet<usize>) {
    let mut by_slot: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, b) in blocks.iter().enumerate() {
        by_slot.entry(b.slot).or_default().push(i);
    }
    for (slot, indices) in by_slot {
        let finals = indices.iter().filter(|&&i| blocks[i].cert.is_direct_final()).count();
        let notars = indices.iter().filter(|&&i| blocks[i].cert.has_notar()).count();
        let nfs = indices.iter().filter(|&&i| blocks[i].cert == Cert::NotarFallback).count();
        assert!(finals <= 1, "slot {slot}: >1 FINAL/FINAL_FAST");
        assert!(notars <= 1, "slot {slot}: >1 NOTAR");
        if finals == 1 {
            assert_eq!(nfs, 0, "slot {slot}: direct finalization forbids NOTAR_FALLBACK");
            assert!(!skipped.contains(&slot), "slot {slot}: direct finalization forbids SKIPPED");
        } else if notars == 1 {
            assert!(nfs <= MAX_NOTAR_FALLBACK_WITH_NOTAR, "slot {slot}: >1 NOTAR_FALLBACK");
        } else {
            assert!(nfs <= MAX_NOTAR_FALLBACK_BLOCKS, "slot {slot}: >4 NOTAR_FALLBACK");
        }
        for &i in &indices {
            if blocks[i].cert.is_certified() {
                assert!(!blocks[i].dead, "dead block {i} cannot be certified");
                if let Some(p) = blocks[i].parent {
                    assert!(blocks[p].cert.is_certified(), "certified {i} has uncertified parent");
                }
            }
        }
    }
}

/// Assign Fast Leader Handover (`optimistic_parent`) to eligible window-start blocks.
fn assign_flh(blocks: &mut [Block], rng: &mut StdRng) {
    for b in 0..blocks.len() {
        let slot = blocks[b].slot;
        if slot == 0 || !slot.is_multiple_of(LEADER_WINDOW_SLOTS) {
            continue;
        }
        let p_slot = blocks[b].parent.map_or(0, |p| blocks[p].slot);
        let candidates: Vec<usize> = (0..blocks.len())
            .filter(|&c| {
                blocks[c].slot >= p_slot && blocks[c].slot < slot && Some(c) != blocks[b].parent
            })
            .collect();
        if candidates.is_empty() || !rng.random_ratio(1, FLH_ONE_IN) {
            continue;
        }
        let risky: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&c| blocks[c].dead || blocks[c].version > 0)
            .collect();
        let pool = if !risky.is_empty() && rng.random_bool(0.5) { &risky } else { &candidates };
        blocks[b].optimistic_parent = Some(pool[rng.random_range(0..pool.len())]);
    }
}

/// Assign each block's turbine delivery mode (`Full`, `Split`, `Partial`, or `None`).
fn assign_turbine(blocks: &mut [Block], rng: &mut StdRng) {
    for b in blocks.iter_mut() {
        let is_lineage = b.version == 0;
        let can_partial = !is_lineage || b.repairable;
        let can_none = !is_lineage && (b.repairable || b.cert == Cert::NotarFallback);

        let mut choices = vec![TurbineMode::Full, TurbineMode::Split];
        choices.push(if b.optimistic_parent.is_some() {
            TurbineMode::Split
        } else {
            TurbineMode::Full
        });
        if can_partial {
            choices.push(TurbineMode::Partial);
        }
        if can_none {
            choices.push(TurbineMode::None);
        }
        b.turbine = choices[rng.random_range(0..choices.len())];
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Turbine,
    TurbinePrefix,
    TurbineSuffix,
    TurbinePartial,
    Repair,
    Notar,
    NotarFallback,
    Final,
    FinalFast,
    Skipped,
}

impl ActionKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Turbine => "TURBINE",
            Self::TurbinePrefix => "TURBINE_PREFIX",
            Self::TurbineSuffix => "TURBINE_SUFFIX",
            Self::TurbinePartial => "TURBINE_PARTIAL",
            Self::Repair => "REPAIR",
            Self::Notar => "NOTAR",
            Self::NotarFallback => "NOTAR_FALLBACK",
            Self::Final => "FINAL",
            Self::FinalFast => "FINAL_FAST",
            Self::Skipped => "SKIPPED",
        }
    }
}

#[derive(Clone, Copy)]
struct Action {
    kind: ActionKind,
    block: Option<usize>,
    slot: usize,
}

impl Action {
    fn to_json(self, blocks: &[Block]) -> Value {
        match self.block {
            None => json!({ "slot": self.slot, "action": self.kind.as_str() }),
            Some(b) => json!({
                "node": label(blocks, Some(b)),
                "parent": parent_label(blocks, b),
                "action": self.kind.as_str(),
            }),
        }
    }
}

fn collect_actions(blocks: &[Block]) -> Vec<Action> {
    let mut actions = Vec::new();
    for (b, block) in blocks.iter().enumerate() {
        let on = |kind| Action { kind, block: Some(b), slot: block.slot };
        match block.turbine {
            TurbineMode::Full => actions.push(on(ActionKind::Turbine)),
            TurbineMode::Split => {
                actions.push(on(ActionKind::TurbinePrefix));
                actions.push(on(ActionKind::TurbineSuffix));
            }
            TurbineMode::Partial => actions.push(on(ActionKind::TurbinePartial)),
            TurbineMode::None => {}
        }
        if block.repairable {
            actions.push(on(ActionKind::Repair));
        }
        match block.cert {
            Cert::None => {}
            Cert::Notar => actions.push(on(ActionKind::Notar)),
            Cert::NotarFallback => actions.push(on(ActionKind::NotarFallback)),
            Cert::Final => {
                actions.push(on(ActionKind::Notar));
                actions.push(on(ActionKind::Final));
            }
            Cert::FinalFast => actions.push(on(ActionKind::FinalFast)),
        }
    }
    for slot in skipped_slots(blocks) {
        actions.push(Action { kind: ActionKind::Skipped, block: None, slot });
    }
    actions
}

/// Action scheduler enforcing rotor window, turbine ordering, and certificate prerequisites.
struct Run<'a> {
    blocks: &'a [Block],
    lineage_len: usize,
    slot_max: usize,
    fulls: Vec<bool>,
    turbine_sent: Vec<bool>,
    repaired: Vec<bool>,
    prefix_sent: Vec<bool>,
    suffix_sent: Vec<bool>,
    delivered: usize,
    finalized: Option<usize>,
    log: Vec<Action>,
}

impl<'a> Run<'a> {
    fn new(blocks: &'a [Block], slot_max: usize) -> Self {
        let n = blocks.len();
        Self {
            blocks,
            lineage_len: blocks.iter().filter(|b| b.version == 0).count(),
            slot_max,
            fulls: vec![false; n],
            turbine_sent: vec![false; n],
            repaired: vec![false; n],
            prefix_sent: vec![false; n],
            suffix_sent: vec![false; n],
            delivered: 0,
            finalized: None,
            log: Vec::new(),
        }
    }

    fn ready(&self, a: Action) -> bool {
        let root = match self.finalized {
            Some(f) if self.delivered > 0 => self.blocks[f.min(self.delivered - 1)].slot,
            _ => 0,
        };
        if a.slot >= root + self.slot_max {
            return false;
        }
        if a.kind == ActionKind::Skipped {
            return self.finalized.is_some_and(|f| self.blocks[f].slot > a.slot);
        }
        let b = a.block.expect("non-skip action needs block");
        let lineage_prefix_started = || {
            (0..=b).all(|i| self.turbine_sent[i] && (self.fulls[i] || self.blocks[i].repairable))
        };
        let fork_waits = match self.blocks[b].lineage {
            Some(l) if self.blocks[b].version > 0 => !self.blocks[l].repairable && !self.fulls[l],
            _ => false,
        };
        match a.kind {
            ActionKind::Final | ActionKind::FinalFast | ActionKind::Notar => {
                lineage_prefix_started()
            }
            ActionKind::NotarFallback => self.blocks[b].version > 0 || lineage_prefix_started(),
            ActionKind::Repair => true,
            ActionKind::Turbine
            | ActionKind::TurbinePrefix
            | ActionKind::TurbineSuffix
            | ActionKind::TurbinePartial => !fork_waits,
            ActionKind::Skipped => unreachable!(),
        }
    }

    fn take(&mut self, a: Action) {
        if let Some(b) = a.block {
            let mut may_advance = false;
            match a.kind {
                ActionKind::Final | ActionKind::FinalFast => {
                    self.finalized = self.finalized.max(Some(b));
                }
                ActionKind::Notar | ActionKind::NotarFallback | ActionKind::Skipped => {}
                ActionKind::TurbinePartial => self.turbine_sent[b] = true,
                ActionKind::Repair => {
                    self.repaired[b] = true;
                    may_advance = true;
                }
                ActionKind::TurbinePrefix => {
                    self.prefix_sent[b] = true;
                    self.turbine_sent[b] = true;
                    if self.suffix_sent[b] {
                        self.fulls[b] = true;
                        may_advance = true;
                    }
                }
                ActionKind::TurbineSuffix => {
                    self.suffix_sent[b] = true;
                    self.turbine_sent[b] = true;
                    if self.prefix_sent[b] {
                        self.fulls[b] = true;
                        may_advance = true;
                    }
                }
                ActionKind::Turbine => {
                    self.fulls[b] = true;
                    self.turbine_sent[b] = true;
                    may_advance = true;
                }
            }
            if may_advance {
                while self.delivered < self.lineage_len
                    && (self.fulls[self.delivered] || self.repaired[self.delivered])
                {
                    self.delivered += 1;
                }
            }
        }
        self.log.push(a);
    }

    fn run(&mut self, shuffled: Vec<Action>) {
        let mut waiting = Vec::new();
        for action in shuffled {
            waiting.push(action);
            while let Some(i) = waiting.iter().position(|&a| self.ready(a)) {
                self.take(waiting.remove(i));
            }
        }
        assert!(waiting.is_empty(), "every action becomes ready");
        self.validate_log();
    }

    fn validate_log(&self) {
        let mut seen_turbine = vec![false; self.blocks.len()];
        for a in &self.log {
            let Some(b) = a.block else { continue };
            match a.kind {
                ActionKind::Turbine
                | ActionKind::TurbinePartial
                | ActionKind::TurbinePrefix
                | ActionKind::TurbineSuffix => seen_turbine[b] = true,
                ActionKind::Final | ActionKind::FinalFast | ActionKind::Notar => {
                    assert_eq!(self.blocks[b].version, 0, "canonical cert on fork {b}");
                    assert!((0..=b).all(|i| seen_turbine[i]), "cert before prefix turbine");
                }
                ActionKind::NotarFallback if self.blocks[b].version == 0 => {
                    assert!((0..=b).all(|i| seen_turbine[i]), "lineage NF before prefix turbine");
                }
                _ => {}
            }
        }
    }

    fn line(&self, out: &mut String, prefix: &str, b: usize, last: bool, under_skip: bool) {
        let blk = &self.blocks[b];
        let _ = write!(
            out,
            "{prefix}{}{}",
            if last { "└── " } else { "├── " },
            label(self.blocks, Some(b))
        );
        match blk.turbine {
            TurbineMode::Full => out.push_str("  TURBINE"),
            TurbineMode::Split => out.push_str("  TURBINE(SPLIT)"),
            TurbineMode::Partial => out.push_str("  TURBINE(PARTIAL)"),
            TurbineMode::None => {}
        }
        if let Some(opt) = blk.optimistic_parent {
            let _ = write!(out, "  FLH(opt={})", label(self.blocks, Some(opt)));
        }
        match blk.cert {
            Cert::Final => out.push_str("  FINAL"),
            Cert::FinalFast => out.push_str("  FF"),
            Cert::Notar => out.push_str("  NOTAR"),
            Cert::NotarFallback => out.push_str("  NF"),
            Cert::None => {}
        }
        if blk.repairable {
            out.push_str("  REPAIR");
        }
        if blk.dead {
            out.push_str("  DEAD");
        }
        if under_skip {
            let _ = write!(out, "  (parent {})", parent_label(self.blocks, b));
        }
        out.push('\n');
    }

    fn subtree(&self, out: &mut String, prefix: &str, f: usize, last: bool) {
        self.line(out, prefix, f, last, false);
        let children = self.forks_on(Some(f));
        let next_prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
        for (i, &c) in children.iter().enumerate() {
            self.subtree(out, &next_prefix, c, i + 1 == children.len());
        }
    }

    fn forks_on(&self, b: Option<usize>) -> Vec<usize> {
        let mut forks: Vec<usize> = (self.lineage_len..self.blocks.len())
            .filter(|&f| self.blocks[f].parent == b)
            .collect();
        forks.sort_by_key(|&f| (self.blocks[f].slot, self.blocks[f].version));
        forks
    }

    fn draw(&self) -> String {
        let skipped = skipped_slots(self.blocks);
        let mut out = String::from("0\n");
        let mut prefix = String::new();
        let mut after = 0;
        let mut node = None;
        loop {
            let next = node.map_or(0, |b| b + 1);
            let forks = self.forks_on(node);
            for (i, &f) in forks.iter().enumerate() {
                self.subtree(&mut out, &prefix, f, i + 1 == forks.len() && next == self.lineage_len);
            }
            if next == self.lineage_len {
                return out;
            }
            let slot = self.blocks[next].slot;
            let mut under_skip = false;
            for skip in (after + 1..slot).filter(|s| skipped.contains(s)) {
                let _ = writeln!(out, "{prefix}└── {skip}  SKIPPED");
                prefix.push_str("    ");
                under_skip = true;
            }
            self.line(&mut out, &prefix, next, true, under_skip);
            prefix.push_str("    ");
            after = slot;
            node = Some(next);
        }
    }
}

fn blocks_json(blocks: &[Block]) -> Vec<Value> {
    let mut order: Vec<usize> = (0..blocks.len()).collect();
    order.sort_by_key(|&b| (blocks[b].slot, blocks[b].version));
    order
        .into_iter()
        .map(|b| {
            let block = &blocks[b];
            let mut obj = json!({
                "node": label(blocks, Some(b)),
                "parent": parent_label(blocks, b),
                "repair": block.repairable,
                "replay": replay(blocks, b),
                "dead": block.dead,
            });
            if let Some(opt) = block.optimistic_parent {
                obj["optimistic_parent"] = json!(label(blocks, Some(opt)));
            }
            obj
        })
        .collect()
}

fn stream(seed: Option<u64>, salt: u64) -> StdRng {
    match seed {
        Some(seed) => StdRng::seed_from_u64(seed ^ salt),
        None => StdRng::from_os_rng(),
    }
}

fn main() -> Result<(), Error> {
    let args = Args::parse();
    anyhow::ensure!(args.slot_max >= 2, "a window needs at least 2 slots");

    let mut grammar_rng = stream(args.seed, 0);
    let mut rng = stream(args.seed, 0x726f_746f_725f_7472);
    let mut generators = tuple_list!(DepthLimiter::new(STRUCTURE.inner(), args.depth));

    if let Some(dir) = &args.out_dir {
        fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    }

    for iteration in 1..=args.iterations {
        let scenario = nonterminal_start::generate(&mut grammar_rng, &mut generators, 0);
        let bytes = WriteVisitor::new(Vec::new())
            .visit(&scenario, 0)?
            .continue_value()
            .expect("write visitor never breaks")
            .output();
        let raw: Value = serde_json::from_slice(&bytes).context("the grammar generates JSON")?;
        let forks = raw["blocks"]
            .as_array()
            .context("a lineage without blocks")?
            .iter()
            .map(|b| Ok(b["forks"].as_array().context("a block without forks")?.len()))
            .collect::<Result<Vec<_>, Error>>()?;

        let mut blocks = plan(&forks, args.slot_max, &mut rng);
        assign_certs(&mut blocks, &mut rng);
        assign_flh(&mut blocks, &mut rng);
        assign_turbine(&mut blocks, &mut rng);

        let mut actions = collect_actions(&blocks);
        actions.shuffle(&mut rng);
        let mut run = Run::new(&blocks, args.slot_max);
        run.run(actions);

        println!("lineage {iteration:06}\n{}", run.draw());

        if let Some(dir) = &args.out_dir {
            let path = dir.join(format!("{iteration:06}.json"));
            let doc = json!({
                "blocks": blocks_json(&blocks),
                "actions": run.log.iter().map(|a| a.to_json(&blocks)).collect::<Vec<_>>(),
            });
            fs::write(&path, format!("{doc}\n"))
                .with_context(|| format!("could not write {}", path.display()))?;
        }
    }

    match &args.out_dir {
        Some(dir) => println!("Wrote {} lineages to {}.", args.iterations, dir.display()),
        None => println!("Drew {} lineages.", args.iterations),
    }
    Ok(())
}
