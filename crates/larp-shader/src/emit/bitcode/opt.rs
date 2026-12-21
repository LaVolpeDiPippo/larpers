//! Clean-up of a finished module before it is written: the lowering emits
//! one instruction after another as the console code names them, and
//! nothing stands between it and the driver's compiler. Every pass here is
//! exact: the module computes the same values and has the same effects for
//! every input.
//!
//! - [`DEAD`]: instructions without an effect whose result nothing reads
//!   are left out (the lowering computes every dword of every register a
//!   console instruction writes; a guarded write reads the register's old
//!   value whether anything reads the new one or not).
//! - [`FOLD`]: integer arithmetic on constants is done here, and identities
//!   (`x + 0`, `x & -1`, a select between a value and itself, a cast there
//!   and back, a join of one value) give their operand. Float arithmetic is
//!   left alone: `x + 0.0` and `x * 1.0` are not `x` for every `x`.
//! - [`REUSE`]: an instruction without an effect whose operands are those
//!   of an earlier one that every path to it has run gives that one's
//!   result (a descriptor handle made again in each block, an index clamped
//!   again, a register read as a float again).
//! - [`FACTS`]: in the blocks only one side of a branch leads to, the
//!   branch's condition is that side's constant, and so is what the
//!   condition was made of (both terms of an `and` that held, the opposite
//!   comparison). The lowering branches on a lane's condition and then
//!   guards each instruction behind the branch with the same condition.
//! - [`LOADS`]: within a block, a read of the same place as an earlier read
//!   gives that one's result while no store, atomic, barrier or other call
//!   with an effect stands between them (another thread's unsynchronised
//!   store may fall between any two reads or before both: the title's code
//!   cannot tell which).
//! - [`FIXED`]: a read of a buffer the program cannot change gives the
//!   result of the same read in a block above it (one every path to it has
//!   run), as a value without an effect does: in a program that stores to
//!   no buffer, every buffer read; in any program, the reads of the host's
//!   own tables (the lists of view slots, the views' shifts and strides).
//!   The handles and bounds made from a slot so read are then one value
//!   for [`REUSE`]. A read whose first place is inside a branch or a loop
//!   stays there. Not by the view's kind alone: a program can hold a
//!   writable view of memory its read-only views lie in (one of the whole
//!   graphics heap, where its constants are).
//!
//! Which passes run is `emit::shader_opt()` (`LARP_SHADER_OPT`), part of
//! the translation and so of the shader cache's key.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use super::{
    Attr, Bin, Cast, Const, FxHasher, Func, Inst, MdDef, Module, Op, Term, Ty, TypeDef, V,
    for_each_operand, pred, successors,
};
use crate::emit::shader::{ROOT_CBV_SPACE, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES};

/// Dead-code elimination.
pub const DEAD: u32 = 1;
/// Constants folded, identities removed.
pub const FOLD: u32 = 2;
/// One instruction for one value.
pub const REUSE: u32 = 4;
/// What a branch taken says about its condition.
pub const FACTS: u32 = 8;
/// One read for one place within a block, while nothing is stored.
pub const LOADS: u32 = 16;
/// One read for one place of a buffer the program cannot change, over the
/// blocks above it.
pub const FIXED: u32 = 64;
/// Not a pass over the module: the lowering of a first-lane read in a
/// wave64 program run as two host waves skips the exchange that asks which
/// half has a lane where every lane is in EXEC (`lower.rs`,
/// `v_readfirstlane_b32`).
pub const FIRST: u32 = 32;
/// The passes over the module.
pub const MODULE: u32 = DEAD | FOLD | REUSE | FACTS | LOADS | FIXED;
/// Every pass.
pub const ALL: u32 = MODULE | FIRST;

/// An index used by a uniform `createHandleFromHeap` handle.
const UNIFORM_INDEX: u8 = 1;
/// An index used by a non-uniform `createHandleFromHeap` handle.
const NON_UNIFORM_INDEX: u8 = 2;

/// What the instructions a module writes use, of the features a shader
/// declares by flag (the validator's "flags must match usage").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    /// A wave or quad operation.
    pub wave_ops: bool,
    /// A rasterizer-ordered view.
    pub rovs: bool,
    /// A discard operation.
    pub discard: bool,
    /// A UAV store, atomic, or counter update.
    pub uav_writes: bool,
    /// A 64-bit integer, as a result or an operand.
    pub int64: bool,
    /// A typed load of several components from a UAV.
    pub typed_uav_loads: bool,
    /// A handle from the view heap.
    pub heap_views: bool,
    /// A handle from the sampler heap.
    pub heap_samplers: bool,
    /// A 64-bit atomic.
    pub atomic64: bool,
}

/// What makes two instructions without an effect the same value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(u8, V, V),
    Cast(u8, Ty, V),
    Cmp(u8, V, V),
    Select(V, V, V),
    Extract(V, u32),
    Call(u32, Vec<V>),
    Gep(Ty, V, Vec<V>),
    Load(V),
}

/*
 * Value-numbering set used by the dominator walk. Unlike HashMap<Key, V>,
 * it hashes an instruction in place: calls and GEPs no longer allocate a
 * cloned Vec<V> for every lookup. Backward-shift deletion keeps the table
 * tombstone-free when leaving a dominator subtree.
 */
const EMPTY_SLOT: u32 = u32::MAX;

#[derive(Debug)]
enum Lookup {
    Hit(V),
    Inserted(u64),
    Unkeyable,
}

struct KeyCtx<'a> {
    insts: &'a [Inst],
    types: &'a [TypeDef],
}

#[derive(Clone, Copy)]
struct RawRead {
    inst: u32,
    function: u32,
    handle: V,
    align: V,
    offset: u32,
    width: u32,
}

#[inline]
fn inst_key_hash(ctx: &KeyCtx<'_>, i: u32) -> Option<u64> {
    let inst = &ctx.insts[i as usize];
    let mut h = FxHasher::default();
    match &inst.op {
        Op::Bin(op, a, b) => {
            let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(&ctx.types[inst.ty.0 as usize], TypeDef::Int(_));
            let (a, b) = if commutes && b < a { (*b, *a) } else { (*a, *b) };
            h.add(0);
            h.add(u64::from(*op as u8));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Cast(op, v) => {
            h.add(1);
            h.add(u64::from(*op as u8));
            h.add(u64::from(inst.ty.0));
            v.hash(&mut h);
        }
        Op::Cmp(p, a, b) => {
            h.add(2);
            h.add(u64::from(*p));
            a.hash(&mut h);
            b.hash(&mut h);
        }
        Op::Select(c, t, f) => {
            h.add(3);
            c.hash(&mut h);
            t.hash(&mut h);
            f.hash(&mut h);
        }
        Op::Extract(a, n) => {
            h.add(4);
            a.hash(&mut h);
            h.add(u64::from(*n));
        }
        Op::Call(f, args) => {
            h.add(5);
            h.add(u64::from(*f));
            h.add(args.len() as u64);
            for arg in args {
                arg.hash(&mut h);
            }
        }
        Op::Gep(ty, p, idx) => {
            h.add(6);
            h.add(u64::from(ty.0));
            p.hash(&mut h);
            h.add(idx.len() as u64);
            for index in idx {
                index.hash(&mut h);
            }
        }
        Op::Load(p) => {
            h.add(7);
            p.hash(&mut h);
        }
        _ => return None,
    }
    Some(h.finish())
}

#[inline]
fn inst_key_eq(ctx: &KeyCtx<'_>, a_idx: u32, b_idx: u32) -> bool {
    let a = &ctx.insts[a_idx as usize];
    let b = &ctx.insts[b_idx as usize];
    match (&a.op, &b.op) {
        (Op::Bin(op_a, x_a, y_a), Op::Bin(op_b, x_b, y_b)) => {
            if op_a != op_b {
                return false;
            }
            let commutes_a = matches!(op_a, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(&ctx.types[a.ty.0 as usize], TypeDef::Int(_));
            let commutes_b = matches!(op_b, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                && matches!(&ctx.types[b.ty.0 as usize], TypeDef::Int(_));
            let (x_a, y_a) = if commutes_a && y_a < x_a { (*y_a, *x_a) } else { (*x_a, *y_a) };
            let (x_b, y_b) = if commutes_b && y_b < x_b { (*y_b, *x_b) } else { (*x_b, *y_b) };
            x_a == x_b && y_a == y_b
        }
        (Op::Cast(op_a, v_a), Op::Cast(op_b, v_b)) => {
            op_a == op_b && a.ty == b.ty && v_a == v_b
        }
        (Op::Cmp(p_a, x_a, y_a), Op::Cmp(p_b, x_b, y_b)) => {
            p_a == p_b && x_a == x_b && y_a == y_b
        }
        (Op::Select(c_a, t_a, f_a), Op::Select(c_b, t_b, f_b)) => {
            c_a == c_b && t_a == t_b && f_a == f_b
        }
        (Op::Extract(x_a, n_a), Op::Extract(x_b, n_b)) => x_a == x_b && n_a == n_b,
        (Op::Call(f_a, args_a), Op::Call(f_b, args_b)) => f_a == f_b && args_a == args_b,
        (Op::Gep(ty_a, p_a, idx_a), Op::Gep(ty_b, p_b, idx_b)) => {
            ty_a == ty_b && p_a == p_b && idx_a == idx_b
        }
        (Op::Load(p_a), Op::Load(p_b)) => p_a == p_b,
        _ => false,
    }
}

#[derive(Default)]
struct InstSet {
    slots: Vec<(u64, u32)>,
    len: usize,
}

impl InstSet {
    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(16);
        let mask = new_cap - 1;
        let mut next = vec![(0u64, EMPTY_SLOT); new_cap];
        for &(hash, inst) in &self.slots {
            if inst == EMPTY_SLOT {
                continue;
            }
            let mut slot = (hash as usize) & mask;
            while next[slot].1 != EMPTY_SLOT {
                slot = (slot + 1) & mask;
            }
            next[slot] = (hash, inst);
        }
        self.slots = next;
    }

    fn get_or_insert(&mut self, ctx: &KeyCtx<'_>, i: u32) -> Lookup {
        let Some(hash) = inst_key_hash(ctx, i) else {
            return Lookup::Unkeyable;
        };
        if !self.slots.is_empty() {
            let mask = self.slots.len() - 1;
            let mut slot = (hash as usize) & mask;
            loop {
                let (found_hash, found_inst) = self.slots[slot];
                if found_inst == EMPTY_SLOT {
                    if (self.len + 1) * 10 < self.slots.len() * 7 {
                        self.slots[slot] = (hash, i);
                        self.len += 1;
                        return Lookup::Inserted(hash);
                    }
                    break;
                }
                if found_hash == hash && inst_key_eq(ctx, found_inst, i) {
                    return Lookup::Hit(V::Inst(found_inst));
                }
                slot = (slot + 1) & mask;
            }
        }
        self.grow();
        let mask = self.slots.len() - 1;
        let mut slot = (hash as usize) & mask;
        while self.slots[slot].1 != EMPTY_SLOT {
            slot = (slot + 1) & mask;
        }
        self.slots[slot] = (hash, i);
        self.len += 1;
        Lookup::Inserted(hash)
    }

    fn remove(&mut self, hash: u64, inst: u32) {
        if self.slots.is_empty() {
            return;
        }
        let mask = self.slots.len() - 1;
        let mut slot = (hash as usize) & mask;
        loop {
            let current = self.slots[slot].1;
            debug_assert_ne!(current, EMPTY_SLOT, "InstSet::remove of absent entry");
            if current == EMPTY_SLOT {
                return;
            }
            if current == inst {
                break;
            }
            slot = (slot + 1) & mask;
        }
        let mut hole = slot;
        let mut next = (hole + 1) & mask;
        loop {
            let (next_hash, next_inst) = self.slots[next];
            if next_inst == EMPTY_SLOT {
                break;
            }
            let ideal = (next_hash as usize) & mask;
            let hole_distance = hole.wrapping_sub(ideal) & mask;
            let next_distance = next.wrapping_sub(ideal) & mask;
            if hole_distance < next_distance {
                self.slots[hole] = (next_hash, next_inst);
                hole = next;
            }
            next = (next + 1) & mask;
        }
        self.slots[hole] = (0, EMPTY_SLOT);
        self.len -= 1;
    }

    #[inline]
    fn clear(&mut self) {
        if self.len > 0 {
            self.slots.fill((0, EMPTY_SLOT));
            self.len = 0;
        }
    }
}

/// The blocks reached from the entry, each after the blocks that dominate
/// it, and each block's children in the dominator tree.
struct Tree {
    order: Vec<usize>,
    children: Vec<Vec<usize>>,
    /// Per block: the reached blocks that branch to it, once per edge.
    preds: Vec<Vec<usize>>,
}

/// The comparison that holds exactly when `p` does not (floats 0-15,
/// integers 32-41).
fn opposite(p: u8) -> u8 {
    match p {
        0..=15 => 15 - p,
        pred::EQ => pred::NE,
        pred::NE => pred::EQ,
        pred::IUGT => pred::IULE,
        pred::IULE => pred::IUGT,
        pred::IUGE => pred::IULT,
        pred::IULT => pred::IUGE,
        pred::SGT => pred::SLE,
        pred::SLE => pred::SGT,
        pred::SGE => pred::SLT,
        _ => pred::SGE,
    }
}

/// What holds in the block being walked: values that are a known bit there,
/// and comparisons (by their operands) with a known outcome.
#[derive(Default)]
struct Facts {
    bits: HashMap<V, bool>,
    compares: HashMap<(u8, V, V), bool>,
}

/// The facts a block added, to forget when its part of the tree is done.
#[derive(Default)]
struct Learned {
    bits: Vec<V>,
    compares: Vec<(u8, V, V)>,
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// `x` of `bits` bits as a signed number.
fn signed(bits: u32, x: u64) -> i64 {
    if bits < 64 && x >> (bits - 1) & 1 != 0 {
        (x | !mask(bits)) as i64
    } else {
        x as i64
    }
}

/// What `v` stands for after the replacements so far.
fn resolve(repl: &[Option<V>], mut v: V) -> V {
    while let V::Inst(i) = v {
        match repl[i as usize] {
            Some(r) => v = r,
            None => break,
        }
    }
    v
}

/// Replaces every value `op` reads by `f` of it.
fn map_operands(op: &mut Op, mut f: impl FnMut(V) -> V) {
    match op {
        Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store(a, b) | Op::AtomicRmw(_, a, b) => {
            *a = f(*a);
            *b = f(*b);
        }
        Op::Cast(_, v) | Op::Extract(v, _) | Op::Load(v) => *v = f(*v),
        Op::Select(a, b, c) | Op::CmpXchg(a, b, c) => {
            *a = f(*a);
            *b = f(*b);
            *c = f(*c);
        }
        Op::Call(_, args) => args.iter_mut().for_each(|a| *a = f(*a)),
        Op::Phi(inc) => inc.iter_mut().for_each(|x| x.0 = f(x.0)),
        Op::Gep(_, p, idx) => {
            *p = f(*p);
            idx.iter_mut().for_each(|i| *i = f(*i));
        }
    }
}

/// What a call does besides returning its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing, and the result depends on the arguments alone for the whole
    /// run of the shader (arithmetic, handles, inputs, constant buffers,
    /// resource sizes).
    Pure,
    /// Nothing, but the result depends on memory a store may change
    /// (buffer and texture reads).
    Reads,
    /// Nothing, but the result depends on which lanes run the instruction
    /// (wave and quad operations).
    Lanes,
    /// Stores, atomics, barriers, outputs, discards: always kept.
    Writes,
}

pub(super) fn effect(f: &Func) -> Effect {
    let name = f.name.strip_prefix("dx.op.").unwrap_or(&f.name);
    match f.attr {
        Some(Attr::ReadNone) => Effect::Pure,
        // A shader cannot write a constant buffer or resize a resource.
        Some(Attr::ReadOnly)
            if name.starts_with("cbufferLoadLegacy") || name.starts_with("getDimensions") =>
        {
            Effect::Pure
        }
        Some(Attr::ReadOnly) if name.starts_with("wave") => Effect::Lanes,
        Some(Attr::ReadOnly) => Effect::Reads,
        // Declared with the attribute of calls that have effects, and have
        // none: they read the other lanes' values.
        _ if name.starts_with("wave") || name.starts_with("quad") => Effect::Lanes,
        _ => Effect::Writes,
    }
}

impl Module {
    /// Runs the clean-up passes named in `passes` ([`ALL`]: every one).
    pub(crate) fn optimise(&mut self, passes: u32) {
        if passes & (FOLD | REUSE | FACTS | LOADS | FIXED) != 0 {
            // Values merged in one round can make two joins the same in
            // the next (a loop's registers that only go round), and a
            // branch that goes one way leaves blocks with one way in.
            for _ in 0..4 {
                let mut changed = self.merge(passes);
                if passes & FOLD != 0 {
                    changed |= self.prune();
                    // AMD's compiler can miscompile branches on a folded boolean
                    // negation in the Radeon shadow classifier. Use the equivalent
                    // plain condition with the branch targets exchanged (VODKA #1158).
                    changed |= self.branch_on_plain_conditions();
                }
                if !changed {
                    break;
                }
            }
        }
        if passes & (FOLD | DEAD) == (FOLD | DEAD) {
            self.fold_bitfield_extracts();
        }
        if passes & DEAD != 0 {
            self.drop_dead();
        }
        if passes & (LOADS | DEAD) == (LOADS | DEAD) {
            self.merge_repeated_raw_reads();
            self.coalesce_constant_raw_reads();
            self.narrow_raw_loads();
        }
        if passes & REUSE != 0 {
            self.sink_single_use_pure();
        }
    }

    /// Move a cheap, side-effect-free value to immediately before its sole
    /// same-block consumer. This shortens its live interval without changing
    /// memory, control-flow, or lane-sensitive operations. Values with more
    /// than one use, cross-block uses, loads, and calls are left in place.
    fn sink_single_use_pure(&mut self) -> bool {
        let mut uses = vec![0usize; self.insts.len()];
        let mut sole_user: Vec<Option<(usize, u32)>> = vec![None; self.insts.len()];

        for (block_id, block) in self.blocks.iter().enumerate() {
            let mut note = |value: V, user: Option<u32>| {
                let V::Inst(id) = value else { return };
                let slot = &mut uses[id as usize];
                *slot += 1;
                sole_user[id as usize] = user.map(|u| (block_id, u));
            };
            for &id in &block.phis {
                for_each_operand(&self.insts[id as usize].op, |v| note(v, None));
            }
            for &id in &block.body {
                for_each_operand(&self.insts[id as usize].op, |v| note(v, Some(id)));
            }
            if let Some(Term::CondBr(condition, ..)) = block.term {
                note(condition, None);
            }
        }

        let movable = |op: &Op| match op {
            Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..)
            | Op::Extract(..) | Op::Gep(..) => true,
            // Calls are deliberately excluded, even ReadNone intrinsics:
            // DXIL may attach convergence or target-specific constraints.
            Op::Call(..) | Op::Load(..) | Op::Store(..) | Op::AtomicRmw(..)
            | Op::CmpXchg(..) | Op::Phi(..) => false,
        };

        let mut changed = false;
        for block_id in 0..self.blocks.len() {
            let consumers = self.blocks[block_id].body.clone();
            for consumer in consumers {
                let mut operands = Vec::new();
                for_each_operand(&self.insts[consumer as usize].op, |v| operands.push(v));
                for value in operands {
                    let V::Inst(producer) = value else { continue };
                    if uses[producer as usize] != 1
                        || sole_user[producer as usize] != Some((block_id, consumer))
                        || !movable(&self.insts[producer as usize].op)
                    {
                        continue;
                    }
                    let body = &mut self.blocks[block_id].body;
                    let Some(from) = body.iter().position(|&id| id == producer) else {
                        continue;
                    };
                    let Some(to) = body.iter().position(|&id| id == consumer) else {
                        continue;
                    };
                    if from >= to || from + 1 == to {
                        continue;
                    }
                    let id = body.remove(from);
                    let to = body.iter().position(|&id| id == consumer).unwrap();
                    body.insert(to, id);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Matches exact 32-bit bitfield extraction idioms that DXIL's
    /// tertiary intrinsic expresses directly. Dynamic shifts are accepted
    /// only when their offset is a known in-range constant.
    fn bitfield_extract(&mut self, id: u32) -> Option<(u32, u32, V, V)> {
        let ty = self.insts.get(id as usize)?.ty;
        if self.int_bits(ty) != Some(32) {
            return None;
        }
        let shift = |value| match self.int_k(value) {
            Some((32, n @ 0..=31)) => Some(n as u32),
            _ => None,
        };
        match &self.insts[id as usize].op {
            Op::Bin(Bin::And, a, b) => {
                let (shifted, bits) = self
                    .int_k(*b)
                    .map(|bits| (*a, bits))
                    .or_else(|| self.int_k(*a).map(|bits| (*b, bits)))?;
                let (32, bits) = bits else { return None };
                let width = bits.trailing_ones();
                if !(1..=31).contains(&width) || mask(width) != bits {
                    return None;
                }
                let V::Inst(shift_id) = shifted else { return None };
                if self.insts[shift_id as usize].ty != ty {
                    return None;
                }
                let Op::Bin(Bin::LShr, value, offset) = &self.insts[shift_id as usize].op else {
                    return None;
                };
                let (value, offset) = (*value, *offset);
                if self.int_bits(self.type_of(value)) != Some(32) {
                    return None;
                }
                shift(offset).map(|_| (52, width, offset, value))
            }
            Op::Bin(right_op @ (Bin::LShr | Bin::AShr), shifted, right_amount) => {
                let V::Inst(shift_id) = *shifted else { return None };
                if self.insts[shift_id as usize].ty != ty {
                    return None;
                }
                let Op::Bin(Bin::Shl, value, left_amount) = &self.insts[shift_id as usize].op else {
                    return None;
                };
                let (value, left_amount) = (*value, *left_amount);
                if self.int_bits(self.type_of(value)) != Some(32) {
                    return None;
                }
                let (left_shift, right_shift) = (shift(left_amount)?, shift(*right_amount)?);
                if left_shift == 0 || right_shift < left_shift {
                    return None;
                }
                let opcode = if *right_op == Bin::AShr { 51 } else { 52 };
                Some((
                    opcode,
                    32 - right_shift,
                    self.i32(right_shift - left_shift),
                    value,
                ))
            }
            _ => None,
        }
    }

    /// Rewrites the matched instruction in place; the module is cleaned up
    /// afterwards, so now-unused shifts disappear with dead-code elimination.
    fn fold_bitfield_extracts(&mut self) -> bool {
        let mut changed = false;
        for id in 0..self.insts.len() {
            let Some((opcode, width, offset, value)) = self.bitfield_extract(id as u32) else {
                continue;
            };
            let ty = self.int(32);
            let signature = self.func_ty(ty, vec![ty; 4]);
            let V::Func(function) =
                self.function("dx.op.tertiary.i32", signature, Some(Attr::ReadNone), false)
            else {
                unreachable!()
            };
            let code = self.i32(opcode);
            let width = self.i32(width);
            self.insts[id].op = Op::Call(function, vec![code, width, offset, value]);
            changed = true;
        }
        changed
    }

    /// Returns the component width of a byte-addressed raw buffer read that
    /// can safely be narrowed. Structured reads, unknown masks, and reads
    /// with an undefined address retain their original form.
    fn raw_read_width(&self, value: V) -> Option<u32> {
        let V::Inst(id) = value else { return None };
        let Op::Call(function, args) = &self.insts[id as usize].op else {
            return None;
        };
        if !matches!(
            self.funcs[*function as usize].name.as_str(),
            "dx.op.rawBufferLoad.i32" | "dx.op.rawBufferLoad.f32"
        ) {
            return None;
        }
        let [_, _, address, element, mask, align] = args.as_slice() else {
            return None;
        };
        let is_undef = |value: V| {
            matches!(value, V::Const(index) if matches!(self.consts[index as usize].1, Const::Undef))
        };
        if !is_undef(*element)
            || is_undef(*address)
            || !self.int_k(*align).is_some_and(|(bits, bytes)| bits == 32 && bytes >= 4)
        {
            return None;
        }
        match self.int_k(*mask) {
            Some((8, 1)) => Some(1),
            Some((8, 3)) => Some(2),
            Some((8, 7)) => Some(3),
            Some((8, 15)) => Some(4),
            _ => None,
        }
    }

    /// Raw reads used only by in-range component extracts can be replaced
    /// by another read; aggregate, status, phi, and control-flow uses cannot.
    fn raw_reads_unmergeable(&self, reached: &[bool]) -> Vec<bool> {
        let mut unmergeable = vec![false; self.insts.len()];
        for (block, data) in self.blocks.iter().enumerate() {
            if !reached[block] {
                continue;
            }
            for &phi in &data.phis {
                for_each_operand(&self.insts[phi as usize].op, |value| {
                    if let V::Inst(source) = value {
                        unmergeable[source as usize] = true;
                    }
                });
            }
            for &id in &data.body {
                if let Op::Extract(V::Inst(source), lane @ 0..=3) = self.insts[id as usize].op
                    && self
                        .raw_read_width(V::Inst(source))
                        .is_some_and(|width| lane < width)
                {
                    continue;
                }
                for_each_operand(&self.insts[id as usize].op, |value| {
                    if let V::Inst(source) = value {
                        unmergeable[source as usize] = true;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(source), _, _)) = data.term {
                unmergeable[source as usize] = true;
            }
        }
        unmergeable
    }

    /// Merge raw-buffer reads of the same handle, address expression,
    /// element, and alignment within a block. Their component masks may
    /// differ: the first read is widened to the union (a prefix mask), and
    /// extracts of later reads use that first result. Any write-like effect
    /// ends the lookup window, and reads observed as aggregates or status
    /// values are deliberately left alone.
    fn merge_repeated_raw_reads(&mut self) -> bool {
        let reached = self.reached();
        let unmergeable = self.raw_reads_unmergeable(&reached);
        let effects = self.effects();
        let mut replacements = vec![None; self.insts.len()];
        let mut widened = vec![None; self.insts.len()];
        let mut changed = false;

        for (block, data) in self.blocks.iter().enumerate() {
            if !reached[block] {
                continue;
            }
            let mut seen: HashMap<(u32, V, V, V, V), (u32, u32)> = HashMap::new();
            for &id in &data.body {
                if self.class(&effects, id) == Effect::Writes {
                    seen.clear();
                    continue;
                }
                if unmergeable[id as usize] {
                    continue;
                }
                let Some(width) = self.raw_read_width(V::Inst(id)) else {
                    continue;
                };
                let Op::Call(function, args) = &self.insts[id as usize].op else {
                    continue;
                };
                let [_, handle, address, element, _, align] = args.as_slice() else {
                    continue;
                };
                let key = (*function, *handle, *address, *element, *align);
                if let Some(&(first, first_width)) = seen.get(&key) {
                    if width > first_width {
                        seen.insert(key, (first, width));
                        widened[first as usize] = Some(width);
                    }
                    replacements[id as usize] = Some(first);
                    changed = true;
                } else {
                    seen.insert(key, (id, width));
                }
            }
        }

        if !changed {
            return false;
        }

        for (id, width) in widened.into_iter().enumerate() {
            if let Some(width) = width {
                let mask = self.i8(((1u32 << width) - 1) as u8);
                if let Op::Call(_, args) = &mut self.insts[id].op {
                    args[4] = mask;
                }
            }
        }
        for block in &mut self.blocks {
            block.body.retain(|&id| replacements[id as usize].is_none());
        }
        for block in &self.blocks {
            for &id in &block.body {
                if let Op::Extract(V::Inst(source), _) = &mut self.insts[id as usize].op
                    && let Some(first) = replacements[*source as usize]
                {
                    *source = first;
                }
            }
        }
        true
    }

    /// Describes a small raw load that can be joined with another load
    /// at the immediately following constant byte offset.
    fn constant_raw_read(&self, id: u32) -> Option<RawRead> {
        let width = self.raw_read_width(V::Inst(id))?;
        if width >= 4 {
            return None;
        }
        let Op::Call(function, args) = &self.insts[id as usize].op else {
            return None;
        };
        let [_, handle, address, _, _, align] = args.as_slice() else {
            return None;
        };
        let (bits, offset) = self.int_k(*address)?;
        if bits != 32 || offset % 4 != 0 {
            return None;
        }
        Some(RawRead {
            inst: id,
            function: *function,
            handle: *handle,
            align: *align,
            offset: offset as u32,
            width,
        })
    }

    /// Combines adjacent constant-address raw SRV reads in one block. It
    /// deliberately avoids symbolic address analysis: only identical handles,
    /// intrinsic types, alignments, and checked contiguous byte offsets match.
    fn coalesce_constant_raw_reads(&mut self) -> bool {
        let reached = self.reached();
        let unmergeable = self.raw_reads_unmergeable(&reached);
        let effects = self.effects();
        let mut lanes = vec![None; self.insts.len()];
        let mut pending = Vec::<RawRead>::with_capacity(4);
        let mut width = 0u32;
        for block in 0..self.blocks.len() {
            if !reached[block] {
                continue;
            }
            let body_len = self.blocks[block].body.len();
            for position in 0..body_len {
                let id = self.blocks[block].body[position];
                if let Some(read) = self.constant_raw_read(id) {
                    let discontinuous = pending.first().is_some_and(|first| {
                        first.function != read.function
                            || first.handle != read.handle
                            || first.align != read.align
                            || first.offset.checked_add(4 * width) != Some(read.offset)
                            || width + read.width > 4
                    });
                    if discontinuous || unmergeable[id as usize] {
                        self.widen_raw_reads(&mut pending, &mut lanes);
                        width = 0;
                    }
                    if !unmergeable[id as usize] {
                        width += read.width;
                        pending.push(read);
                        if width == 4 {
                            self.widen_raw_reads(&mut pending, &mut lanes);
                            width = 0;
                        }
                    }
                } else if self.class(&effects, id) == Effect::Writes {
                    self.widen_raw_reads(&mut pending, &mut lanes);
                    width = 0;
                }
            }
            self.widen_raw_reads(&mut pending, &mut lanes);
            width = 0;
        }
        if lanes.iter().all(Option::is_none) {
            return false;
        }

        for block in 0..self.blocks.len() {
            if !reached[block] {
                continue;
            }
            self.blocks[block]
                .body
                .retain(|&id| lanes[id as usize].is_none());
            let body_len = self.blocks[block].body.len();
            for position in 0..body_len {
                let id = self.blocks[block].body[position];
                if let Op::Extract(V::Inst(source), lane) = &mut self.insts[id as usize].op
                    && let Some((first, component)) = lanes[*source as usize]
                {
                    *source = first;
                    *lane += component;
                }
            }
        }
        true
    }

    fn widen_raw_reads(
        &mut self,
        pending: &mut Vec<RawRead>,
        lanes: &mut [Option<(u32, u32)>],
    ) {
        if let Some(first) = pending.first().copied()
            && pending.len() > 1
        {
            let mut component = first.width;
            for read in pending.iter().skip(1) {
                lanes[read.inst as usize] = Some((first.inst, component));
                component += read.width;
            }
            let mask = self.i8(((1u32 << component) - 1) as u8);
            let Op::Call(_, args) = &mut self.insts[first.inst as usize].op else {
                unreachable!()
            };
            args[4] = mask;
        }
        pending.clear();
    }

    /// Reduce a raw load's component mask to the highest component actually
    /// extracted. DXIL rawBufferLoad returns a vector plus status: any
    /// aggregate/status use prevents narrowing because it observes the whole
    /// result. The mask remains contiguous from component zero as required
    /// by the intrinsic.
    fn narrow_raw_loads(&mut self) {
        let reached = self.reached();
        let mut used_lanes = vec![0u8; self.insts.len()];
        for (block, data) in self.blocks.iter().enumerate() {
            if !reached[block] {
                continue;
            }
            for &phi in &data.phis {
                for_each_operand(&self.insts[phi as usize].op, |value| {
                    if let V::Inst(source) = value {
                        used_lanes[source as usize] = 0xff;
                    }
                });
            }
            for &id in &data.body {
                if let Op::Extract(V::Inst(source), lane) = self.insts[id as usize].op {
                    if lane <= 3 {
                        if used_lanes[source as usize] != 0xff {
                            used_lanes[source as usize] |= 1u8 << lane;
                        }
                    } else {
                        used_lanes[source as usize] = 0xff;
                    }
                    continue;
                }
                for_each_operand(&self.insts[id as usize].op, |value| {
                    if let V::Inst(source) = value {
                        used_lanes[source as usize] = 0xff;
                    }
                });
            }
            if let Some(Term::CondBr(V::Inst(source), _, _)) = data.term {
                used_lanes[source as usize] = 0xff;
            }
        }

        for block in 0..self.blocks.len() {
            if !reached[block] {
                continue;
            }
            let body_len = self.blocks[block].body.len();
            for position in 0..body_len {
                let id = self.blocks[block].body[position];
                let lanes = used_lanes[id as usize];
                if lanes == 0 || lanes == 0xff {
                    continue;
                }
                let Some(original_width) = self.raw_read_width(V::Inst(id)) else {
                    continue;
                };
                let highest_lane = 31 - u32::from(lanes).leading_zeros();
                if highest_lane + 1 >= original_width {
                    continue;
                }
                let mask = ((1u32 << (highest_lane + 1)) - 1) as u8;
                let mask_value = self.i8(mask);
                if let Op::Call(_, args) = &mut self.insts[id as usize].op {
                    args[4] = mask_value;
                }
            }
        }
    }

    /// Per function: what a call of it does.
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.funcs.iter().map(effect).collect()
    }

    /// The blocks reached from the entry.
    pub(super) fn reached(&self) -> Vec<bool> {
        let mut seen = vec![false; self.blocks.len()];
        if self.blocks.is_empty() {
            return seen;
        }
        let mut stack = vec![0usize];
        seen[0] = true;
        while let Some(b) = stack.pop() {
            for &s in successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        seen
    }

    fn dominator_tree(&self) -> Tree {
        let n = self.blocks.len();
        let succs = |b: usize| successors(self.blocks[b].term);
        // Reverse postorder, as `write` lays the blocks out.
        let mut seen = vec![false; n];
        let mut post = Vec::new();
        let mut stack = vec![(0usize, 0usize)];
        seen[0] = true;
        while let Some(top) = stack.last_mut() {
            let (b, k) = *top;
            top.1 += 1;
            match succs(b).get(k) {
                Some(&s) if !seen[s] => {
                    seen[s] = true;
                    stack.push((s, 0));
                }
                Some(_) => {}
                None => {
                    post.push(b);
                    stack.pop();
                }
            }
        }
        post.reverse();
        let order = post;
        let mut number = vec![usize::MAX; n];
        for (k, &b) in order.iter().enumerate() {
            number[b] = k;
        }
        let mut preds = vec![Vec::new(); n];
        for &b in &order {
            for &s in succs(b).iter() {
                preds[s].push(b);
            }
        }
        // Immediate dominators (Cooper, Harvey and Kennedy's iteration).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &preds[b] {
                    if idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while number[x] > number[y] {
                            x = idom[x];
                        }
                        while number[y] > number[x] {
                            y = idom[y];
                        }
                    }
                    new = x;
                }
                if idom[b] != new {
                    idom[b] = new;
                    changed = true;
                }
            }
        }
        let mut children = vec![Vec::new(); n];
        for &b in &order[1..] {
            children[idom[b]].push(b);
        }
        Tree {
            order,
            children,
            preds,
        }
    }

    /// Notes that `v` (an i1) is `holds` in the block being walked, and what
    /// follows from it for the values `v` was made of.
    fn learn(&self, v: V, holds: bool, facts: &mut Facts, learned: &mut Learned, depth: u32) {
        let V::Inst(i) = v else { return };
        if facts.bits.contains_key(&v) {
            return;
        }
        facts.bits.insert(v, holds);
        learned.bits.push(v);
        if depth == 0 {
            return;
        }
        match self.insts[i as usize].op {
            // Both terms of an `and` that holds hold; neither of an `or`
            // that does not.
            Op::Bin(Bin::And, a, b) if holds => {
                self.learn(a, true, facts, learned, depth - 1);
                self.learn(b, true, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Or, a, b) if !holds => {
                self.learn(a, false, facts, learned, depth - 1);
                self.learn(b, false, facts, learned, depth - 1);
            }
            Op::Bin(Bin::Xor, a, b) => {
                let (x, k) = match (self.int_k(a), self.int_k(b)) {
                    (None, Some((1, k))) => (a, k),
                    (Some((1, k)), None) => (b, k),
                    _ => return,
                };
                self.learn(x, holds != (k != 0), facts, learned, depth - 1);
            }
            // The opposite comparison of the same operands.
            Op::Cmp(p, a, b) => {
                let key = (opposite(p), a, b);
                if let std::collections::hash_map::Entry::Vacant(e) = facts.compares.entry(key) {
                    e.insert(!holds);
                    learned.compares.push(key);
                }
            }
            _ => {}
        }
    }

    fn int_bits(&self, ty: Ty) -> Option<u32> {
        match self.types[ty.0 as usize] {
            TypeDef::Int(bits) => Some(bits),
            _ => None,
        }
    }

    /// An integer constant's width and value (the bits of that width).
    pub(crate) fn int_k(&self, v: V) -> Option<(u32, u64)> {
        let V::Const(i) = v else { return None };
        let (ty, Const::Int(x)) = &self.consts[i as usize] else {
            return None;
        };
        let bits = self.int_bits(*ty)?;
        Some((bits, *x as u64 & mask(bits)))
    }

    /// The constant `x` of the integer type `ty`, kept sign-extended as
    /// [`Module::i32`] and [`Module::bool`] keep theirs.
    fn k(&mut self, ty: Ty, bits: u32, x: u64) -> V {
        self.int_const(ty, signed(bits, x & mask(bits)))
    }

    /// The value instruction `i` is known to have without it, if any: a
    /// constant or an earlier value. May instead give `i` simpler operands
    /// (`changed` says so).
    /// Exact reductions for DXIL min/max intrinsics. These are kept separate
    /// from arithmetic folding because DXIL encodes them as pure calls.
    /// Simplify low-bit masks on exact bitfield operations without changing
    /// the original value: it may have other consumers elsewhere in the shader.
    fn simplify_masked_bitfield(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let (a, b, ty) = match &self.insts[i as usize].op {
            Op::Bin(Bin::And, a, b) => (*a, *b, self.insts[i as usize].ty),
            _ => return None,
        };
        if self.int_bits(ty) != Some(32) {
            return None;
        }
        let (inner, mask_value_v, mask_value) = if let Some((32, value)) = self.int_k(b) {
            (a, b, value as u32)
        } else if let Some((32, value)) = self.int_k(a) {
            (b, a, value as u32)
        } else {
            return None;
        };
        if mask_value == u32::MAX {
            return None;
        }
        let width_plus_one = mask_value.checked_add(1)?;
        if !width_plus_one.is_power_of_two() {
            return None;
        }
        let kept_width = width_plus_one.trailing_zeros();
        if kept_width == 0 {
            return None;
        }
        let V::Inst(inner_id) = inner else {
            return None;
        };

        // and(ubfe(width, offset, x), (1 << n) - 1) can use a narrower
        // UBFE directly. Build a new call rather than mutating the old one:
        // other consumers of the original extraction must keep its full width.
        let ubfe = match &self.insts[inner_id as usize].op {
            Op::Call(function, args)
                if args.len() == 4
                    && self.funcs[*function as usize].name == "dx.op.tertiary.i32"
                    && self.funcs[*function as usize].attr == Some(Attr::ReadNone) =>
            {
                Some((*function, args[0], args[1], args[2], args[3]))
            }
            _ => None,
        };
        if let Some((function, opcode, original_width, offset, value)) = ubfe
            && self.int_k(opcode) == Some((32, 52))
            && let Some((32, original_width)) = self.int_k(original_width)
            && (1..32).contains(&original_width)
        {
            if u64::from(kept_width) >= original_width {
                return Some(inner);
            }
            let narrowed_width = self.i32(kept_width);
            self.insts[i as usize].op =
                Op::Call(function, vec![opcode, narrowed_width, offset, value]);
            *changed = true;
            return None;
        }

        // and((x << k) >>u k, mask) == and(x, mask) when mask has no
        // bits above 31-k. The inner shifts remain untouched for any other use.
        let (shifted, right_shift) = match &self.insts[inner_id as usize].op {
            Op::Bin(Bin::LShr, shifted, shift) => (*shifted, *shift),
            _ => return None,
        };
        let Some((32, shift)) = self.int_k(right_shift) else {
            return None;
        };
        let Ok(shift) = u32::try_from(shift) else {
            return None;
        };
        if !(1..32).contains(&shift) || (mask_value >> (32 - shift)) != 0 {
            return None;
        }
        let V::Inst(left_id) = shifted else {
            return None;
        };
        let left = match &self.insts[left_id as usize].op {
            Op::Bin(Bin::Shl, value, left_shift)
                if self.int_k(*left_shift) == Some((32, u64::from(shift))) =>
            {
                *value
            }
            _ => return None,
        };
        self.insts[i as usize].op = Op::Bin(Bin::And, left, mask_value_v);
        *changed = true;
        None
    }

    fn simplify_intrinsic(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        let (function, opcode_value, a, b) = match &self.insts[i as usize].op {
            Op::Call(function, args) if args.len() == 3 => (*function, args[0], args[1], args[2]),
            _ => return None,
        };
        let (is_float_minmax, is_integer_minmax, read_none) = {
            let function = &self.funcs[function as usize];
            (
                function.name == "dx.op.binary.f32",
                function.name == "dx.op.binary.i32",
                function.attr == Some(Attr::ReadNone),
            )
        };
        if !read_none {
            return None;
        }
        let Some((32, opcode)) = self.int_k(opcode_value) else {
            return None;
        };

        // DXIL min/max with the same operand is that operand.
        if is_float_minmax && matches!(opcode, 35 | 36) && a == b {
            return Some(a);
        }
        // DXIL integer min/max: 39 = UMax, 40 = UMin.
        if !is_integer_minmax || !matches!(opcode, 39 | 40) {
            return None;
        }

        let with_constant = |this: &Self, left: V, right: V| {
            if let Some((32, constant)) = this.int_k(right) {
                Some((left, constant as u32))
            } else if let Some((32, constant)) = this.int_k(left) {
                Some((right, constant as u32))
            } else {
                None
            }
        };
        let Some((outer_value, outer_constant)) = with_constant(self, a, b) else {
            return None;
        };
        let V::Inst(inner_id) = outer_value else {
            return None;
        };
        let inner = match &self.insts[inner_id as usize].op {
            Op::Call(inner_function, args)
                if *inner_function == function && args.len() == 3 =>
            {
                Some((args[0], args[1], args[2]))
            }
            _ => None,
        };
        let Some((inner_opcode, inner_a, inner_b)) = inner else {
            return None;
        };
        if self.int_k(inner_opcode) != Some((32, opcode)) {
            return None;
        }
        let Some((inner_input, inner_constant)) = with_constant(self, inner_a, inner_b) else {
            return None;
        };

        let combined = if opcode == 39 {
            inner_constant.max(outer_constant)
        } else {
            inner_constant.min(outer_constant)
        };
        if combined == inner_constant {
            return Some(outer_value);
        }

        let combined = self.i32(combined);
        if let Op::Call(_, args) = &mut self.insts[i as usize].op {
            args[1] = inner_input;
            args[2] = combined;
        }
        *changed = true;
        None
    }

    fn simplify(&mut self, i: u32, changed: &mut bool) -> Option<V> {
        if let Some(value) = self.simplify_intrinsic(i, changed) {
            return Some(value);
        }
        if let Some(value) = self.simplify_masked_bitfield(i, changed) {
            return Some(value);
        }
        let ty = self.insts[i as usize].ty;
        match self.insts[i as usize].op {
            Op::Bin(op, a, b) => {
                // Floats: `x + 0.0`, `x * 1.0` and the like are not `x` for
                // every `x` (a negative zero, a signalling NaN).
                let bits = self.int_bits(ty)?;
                let (ka, kb) = (self.int_k(a).map(|k| k.1), self.int_k(b).map(|k| k.1));
                let all = mask(bits);
                if let (Some(x), Some(y)) = (ka, kb) {
                    // A shift by the width or more and a division by zero
                    // have no defined result: left as they are.
                    let amount = u32::try_from(y).ok().filter(|&y| y < bits);
                    let r = match op {
                        Bin::Add => x.wrapping_add(y),
                        Bin::Sub => x.wrapping_sub(y),
                        Bin::Mul => x.wrapping_mul(y),
                        Bin::And => x & y,
                        Bin::Or => x | y,
                        Bin::Xor => x ^ y,
                        Bin::Shl => x << amount?,
                        Bin::LShr => x >> amount?,
                        Bin::AShr => (signed(bits, x) >> amount?) as u64,
                        Bin::UDiv if y != 0 => x / y,
                        Bin::URem if y != 0 => x % y,
                        _ => return None,
                    };
                    return Some(self.k(ty, bits, r));
                }
                // Strength-reduce integer arithmetic with power-of-two constants.
                // Multiplication is modulo 2^N, so it is an exact shift; unsigned
                // division and remainder are exact shifts and masks for every integer width.
                if (1..=64).contains(&bits) {
                    let power_b = kb.filter(|&value| value > 1 && value.is_power_of_two());
                    let power_a = ka.filter(|&value| value > 1 && value.is_power_of_two());
                    let replacement: Option<(Bin, V, u64)> = match op {
                        Bin::Mul => power_b
                            .map(|value| (Bin::Shl, a, u64::from(value.trailing_zeros())))
                            .or_else(|| {
                                power_a.map(|value| (Bin::Shl, b, u64::from(value.trailing_zeros())))
                            }),
                        Bin::UDiv => power_b
                            .map(|value| (Bin::LShr, a, u64::from(value.trailing_zeros()))),
                        Bin::URem => kb.and_then(|value| {
                            (value != 0 && value.is_power_of_two())
                                .then_some((Bin::And, a, value - 1))
                        }),
                        _ => None,
                    };
                    if let Some((replacement_op, value, immediate)) = replacement {
                        let immediate = self.k(ty, bits, immediate);
                        self.insts[i as usize].op = Op::Bin(replacement_op, value, immediate);
                        *changed = true;
                        return None;
                    }
                }
                match (op, ka, kb) {
                    (
                        Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::LShr | Bin::AShr,
                        _,
                        Some(0),
                    ) => Some(a),
                    (Bin::Add | Bin::Or | Bin::Xor, Some(0), _) => Some(b),
                    (Bin::Mul | Bin::UDiv, _, Some(1)) => Some(a),
                    (Bin::Mul, Some(1), _) => Some(b),
                    (Bin::Mul | Bin::And, _, Some(0)) => Some(b),
                    (Bin::Mul | Bin::And, Some(0), _) => Some(a),
                    (Bin::And, _, Some(m)) if m == all => Some(a),
                    (Bin::And, Some(m), _) if m == all => Some(b),
                    (Bin::Or, _, Some(m)) if m == all => Some(b),
                    (Bin::Or, Some(m), _) if m == all => Some(a),
                    (Bin::And | Bin::Or, _, _) if a == b => Some(a),
                    _ => None,
                }
            }
            Op::Cmp(p, a, b) if p <= pred::TRUE => {
                // Two float constants compare one way (`v_mul_legacy` asks
                // whether its constant factor is zero).
                let (V::Const(x), V::Const(y)) = (a, b) else {
                    return None;
                };
                let (Const::Float(x), Const::Float(y)) =
                    (&self.consts[x as usize].1, &self.consts[y as usize].1)
                else {
                    return None;
                };
                let (x, y) = (f32::from_bits(*x), f32::from_bits(*y));
                let unordered = x.is_nan() || y.is_nan();
                // Bits 0-2 of a predicate: equal, greater, less; bit 3:
                // or unordered.
                let holds = if unordered {
                    p & 8 != 0
                } else {
                    (p & 1 != 0 && x == y) || (p & 2 != 0 && x > y) || (p & 4 != 0 && x < y)
                };
                Some(self.bool(holds))
            }
            Op::Cmp(p, a, b) => {
                if !(pred::EQ..=pred::SLE).contains(&p) {
                    return None;
                }
                let holds = |x: u64, y: u64, bits: u32| {
                    let (sx, sy) = (signed(bits, x), signed(bits, y));
                    match p {
                        pred::EQ => x == y,
                        pred::NE => x != y,
                        pred::IUGT => x > y,
                        pred::IUGE => x >= y,
                        pred::IULT => x < y,
                        pred::IULE => x <= y,
                        pred::SGT => sx > sy,
                        pred::SGE => sx >= sy,
                        pred::SLT => sx < sy,
                        _ => sx <= sy,
                    }
                };
                if let (Some((bits, x)), Some((_, y))) = (self.int_k(a), self.int_k(b)) {
                    return Some(self.bool(holds(x, y, bits)));
                }
                if a == b {
                    return Some(self.bool(holds(0, 0, 32)));
                }
                // A bit widened and tested again is the bit.
                if p == pred::NE
                    && self.int_k(b).is_some_and(|k| k.1 == 0)
                    && let V::Inst(z) = a
                    && let Op::Cast(Cast::ZExt, x) = self.insts[z as usize].op
                    && self.type_of(x) == ty
                {
                    return Some(x);
                }
                None
            }
            Op::Select(c, mut t, mut f) => {
                if let Some((_, c)) = self.int_k(c) {
                    return Some(if c != 0 { t } else { f });
                }
                // Under the same condition an inner select is one of its
                // operands (two guarded writes of one register in a row).
                let mut inner = false;
                while let V::Inst(x) = t
                    && let Op::Select(c2, t2, _) = self.insts[x as usize].op
                    && c2 == c
                {
                    (t, inner) = (t2, true);
                }
                while let V::Inst(x) = f
                    && let Op::Select(c2, _, f2) = self.insts[x as usize].op
                    && c2 == c
                {
                    (f, inner) = (f2, true);
                }
                if t == f {
                    return Some(t);
                }
                if self.int_bits(ty) == Some(1)
                    && self.int_k(t).is_some_and(|k| k.1 == 1)
                    && self.int_k(f).is_some_and(|k| k.1 == 0)
                {
                    return Some(c);
                }
                if inner {
                    self.insts[i as usize].op = Op::Select(c, t, f);
                    *changed = true;
                }
                None
            }
            Op::Cast(op, x) => {
                let from = self.type_of(x);
                let through = match x {
                    V::Inst(y) => match self.insts[y as usize].op {
                        Op::Cast(op2, z) => Some((op2, z)),
                        _ => None,
                    },
                    _ => None,
                };
                match op {
                    Cast::Bitcast => {
                        if from == ty {
                            return Some(x);
                        }
                        // There and back: the bits are the same.
                        if let Some((Cast::Bitcast, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        let V::Const(c) = x else { return None };
                        let to_float = matches!(self.types[ty.0 as usize], TypeDef::Float);
                        match self.consts[c as usize].1 {
                            Const::Int(bits) if to_float && self.int_bits(from) == Some(32) => {
                                Some(self.f32(bits as u32))
                            }
                            Const::Float(bits) if self.int_bits(ty) == Some(32) => {
                                Some(self.int_const(ty, i64::from(bits as i32)))
                            }
                            _ => None,
                        }
                    }
                    Cast::ZExt | Cast::SExt | Cast::Trunc => {
                        let to = self.int_bits(ty)?;
                        if let Some((bits, k)) = self.int_k(x) {
                            let k = if op == Cast::SExt {
                                signed(bits, k) as u64
                            } else {
                                k
                            };
                            return Some(self.k(ty, to, k));
                        }
                        // Widened and narrowed again.
                        if op == Cast::Trunc
                            && let Some((Cast::ZExt | Cast::SExt, z)) = through
                            && self.type_of(z) == ty
                        {
                            return Some(z);
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// What kind of instruction `i` is for merging.
    fn class(&self, effects: &[Effect], i: u32) -> Effect {
        match &self.insts[i as usize].op {
            Op::Bin(..)
            | Op::Cast(..)
            | Op::Cmp(..)
            | Op::Select(..)
            | Op::Extract(..)
            | Op::Gep(..) => Effect::Pure,
            Op::Load(p) => {
                // A constant table reads the same whatever is stored.
                let base = match *p {
                    V::Inst(g) => match &self.insts[g as usize].op {
                        Op::Gep(_, base, _) => *base,
                        _ => *p,
                    },
                    _ => *p,
                };
                match base {
                    V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
                    _ => Effect::Reads,
                }
            }
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Effect::Writes,
            Op::Phi(_) => Effect::Lanes,
            Op::Call(f, _) => effects[*f as usize],
        }
    }

    /// Whether the program holds a store to a buffer or an atomic (texture
    /// stores change no buffer).
    fn stores_to_buffers(&self) -> bool {
        self.blocks.iter().flat_map(|blk| &blk.body).any(|&i| {
            let Op::Call(f, _) = &self.insts[i as usize].op else {
                return false;
            };
            let name = self.funcs[*f as usize].name.as_str();
            let name = name.strip_prefix("dx.op.").unwrap_or(name);
            name.starts_with("bufferStore") || name.starts_with("rawBufferStore") || name.starts_with("atomic")
        })
    }

    /// [`FIXED`]: whether `i` reads a buffer the program cannot change:
    /// any buffer read where the program stores to none (`every`), else a
    /// read of one of the host's own tables, which no view of the title's
    /// lies in.
    fn fixed_read(&self, i: u32, every: bool) -> bool {
        let call = |v: V, name: &str| -> Option<&[V]> {
            let V::Inst(a) = v else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            (self.funcs[*f as usize].name == name).then_some(&args[..])
        };
        let Op::Call(f, args) = &self.insts[i as usize].op else {
            return false;
        };
        let name = self.funcs[*f as usize].name.as_str();
        let name = name.strip_prefix("dx.op.").unwrap_or(name);
        if !(name.starts_with("rawBufferLoad") || name.starts_with("bufferLoad")) {
            return false;
        }
        if every {
            return true;
        }
        // The handle's binding: (first, last, space, class), class 0 an SRV.
        let binding = || -> Option<bool> {
            let annotated = call(*args.get(1)?, "dx.op.annotateHandle")?;
            let made = call(*annotated.get(1)?, "dx.op.createHandleFromBinding")?;
            let V::Const(bind) = *made.get(1)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[bind as usize].1 else {
                return None;
            };
            let field = |n: usize| match self.consts[*fields.get(n)? as usize].1 {
                Const::Int(x) => Some(x as u64 & 0xffff_ffff),
                _ => None,
            };
            let tables = [SLOT_TABLES, SLOT_SHIFTS, SLOT_STRIDES].map(u64::from);
            Some(tables.contains(&field(0)?) && field(2)? == u64::from(ROOT_CBV_SPACE) && field(3)? == 0)
        };
        binding().unwrap_or(false)
    }

    /// How each SSA value is used as the index of a heap handle:
    /// uniform, non-uniform, both, or not a heap index.
    ///
    /// AMD's RDNA4 shader compiler can dereference a null pointer while
    /// compiling a buffer `getDimensions` when its non-uniform heap-index
    /// expression is commoned with the uniform index used by buffer loads.
    fn heap_index_kinds(&self) -> Vec<u8> {
        let mut kinds = vec![0u8; self.insts.len()];
        for inst in &self.insts {
            let Op::Call(f, args) = &inst.op else { continue };
            if !self.funcs[*f as usize].name.starts_with("dx.op.createHandleFromHeap") {
                continue;
            }
            // DXIL arguments: opcode, index, samplerHeap, nonUniformIndex.
            let (Some(&V::Inst(index)), Some(&flag)) = (args.get(1), args.get(3)) else {
                continue;
            };
            kinds[index as usize] |= match self.int_k(flag) {
                Some((_, 0)) => UNIFORM_INDEX,
                _ => NON_UNIFORM_INDEX,
            };
        }
        kinds
    }

    fn key(&self, i: u32) -> Option<Key> {
        let inst = &self.insts[i as usize];
        Some(match &inst.op {
            Op::Bin(op, a, b) => {
                // Integer sums, products and bit operations whichever way
                // round; float ones as written (which NaN an operation of
                // two NaNs gives is the hardware's choice by operand).
                let commutes = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor)
                    && self.int_bits(inst.ty).is_some();
                let (a, b) = if commutes && b < a {
                    (*b, *a)
                } else {
                    (*a, *b)
                };
                Key::Bin(*op as u8, a, b)
            }
            Op::Cast(op, v) => Key::Cast(*op as u8, inst.ty, *v),
            Op::Cmp(p, a, b) => Key::Cmp(*p, *a, *b),
            Op::Select(c, t, f) => Key::Select(*c, *t, *f),
            Op::Extract(a, n) => Key::Extract(*a, *n),
            Op::Call(f, args) => Key::Call(*f, args.clone()),
            Op::Gep(ty, p, idx) => Key::Gep(*ty, *p, idx.clone()),
            Op::Load(p) => Key::Load(*p),
            _ => return None,
        })
    }

    /// [`FOLD`], [`REUSE`], [`FACTS`], [`LOADS`] and [`FIXED`]: one walk over the
    /// dominator tree. Returns whether anything changed.
    fn merge(&mut self, passes: u32) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let mut index_kinds = self.heap_index_kinds();
        // Keep values apart only when their nonzero heap-index kinds differ.
        // Indices of the same kind continue to merge as before.
        let kinds_apart = |kinds: &[u8], i: u32, first: V| {
            let V::Inst(f) = first else { return false };
            let (a, b) = (kinds[i as usize], kinds[f as usize]);
            a != 0 && b != 0 && a != b
        };
        let mut alt_known: HashMap<(Key, u8), V> = HashMap::new();
        let effects = self.effects();
        let tree = self.dominator_tree();
        let fixed = (passes & FIXED != 0).then(|| !self.stores_to_buffers());
        let mut repl: Vec<Option<V>> = vec![None; self.insts.len()];
        let mut changed = false;
        // Joins of one value: until none is left (one gone can leave
        // another with one value).
        if passes & FOLD != 0 {
            let mut again = true;
            while again {
                again = false;
                for &b in &tree.order {
                    for &p in &self.blocks[b].phis {
                        if repl[p as usize].is_some() {
                            continue;
                        }
                        let Op::Phi(incoming) = &self.insts[p as usize].op else {
                            continue;
                        };
                        let mut one = None;
                        let mut same = true;
                        for &(v, _) in incoming {
                            let v = resolve(&repl, v);
                            if v == V::Inst(p) {
                                continue;
                            }
                            match one {
                                None => one = Some(v),
                                Some(o) if o == v => {}
                                Some(_) => same = false,
                            }
                        }
                        if let (true, Some(v)) = (same, one) {
                            repl[p as usize] = Some(v);
                            again = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        // The values every path to the block being walked has computed
        // (those of the blocks above it in the tree, and its own so far).
        let mut known = InstSet::default();
        // The reads of the block being walked since its last store.
        let mut read = InstSet::default();
        let mut alt_read: HashMap<(Key, u8), V> = HashMap::new();
        let mut facts = Facts::default();
        let (yes, no) = (self.bool(true), self.bool(false));
        enum Step {
            Enter(usize),
            Leave(Vec<(u64, u32)>, Vec<(Key, u8)>, Learned),
        }
        let mut steps = vec![Step::Enter(0)];
        while let Some(step) = steps.pop() {
            let b = match step {
                Step::Enter(b) => b,
                Step::Leave(entries, alt_keys, learned) => {
                    for (hash, inst) in entries {
                        known.remove(hash, inst);
                    }
                    for k in alt_keys {
                        alt_known.remove(&k);
                    }
                    for v in learned.bits {
                        facts.bits.remove(&v);
                    }
                    for k in learned.compares {
                        facts.compares.remove(&k);
                    }
                    continue;
                }
            };
            let mut added: Vec<(u64, u32)> = Vec::new();
            let mut alt_added = Vec::new();
            // Reached from one block alone, by one side of its branch: the
            // condition is that side's, here and in every block below.
            let mut learned = Learned::default();
            if passes & FACTS != 0
                && let [p] = tree.preds[b][..]
                && let Some(Term::CondBr(c, t, f)) = self.blocks[p].term
                && t != f
            {
                self.learn(resolve(&repl, c), b == t, &mut facts, &mut learned, 8);
            }
            let known_bit = |facts: &Facts, v: V| match facts.bits.get(&v) {
                Some(true) => yes,
                Some(false) => no,
                None => v,
            };
            read.clear();
            alt_read.clear();
            // Two joins of the same values from the same blocks are one.
            if passes & REUSE != 0 && self.blocks[b].phis.len() > 1 {
                let mut joins: HashMap<Vec<(usize, V)>, V> = HashMap::new();
                let mut alt_joins: HashMap<(u32, u8), u32> = HashMap::new();
                for &p in &self.blocks[b].phis {
                    if repl[p as usize].is_some() {
                        continue;
                    }
                    let ty = self.insts[p as usize].ty;
                    let Op::Phi(incoming) = &self.insts[p as usize].op else {
                        continue;
                    };
                    let mut key: Vec<(usize, V)> = incoming
                        .iter()
                        .map(|&(v, from)| (from, resolve(&repl, v)))
                        .collect();
                    key.sort();
                    // The type too: an undefined value of one type is not
                    // that of another.
                    key.push((ty.0 as usize, V::Global(u32::MAX)));
                    match joins.get(&key) {
                        Some(&first) if !kinds_apart(&index_kinds, p, first) => {
                            if let V::Inst(f) = first {
                                index_kinds[f as usize] |= index_kinds[p as usize];
                            }
                            repl[p as usize] = Some(first);
                            changed = true;
                        }
                        Some(&first) => {
                            // The first value belongs to the other heap-index kind.
                            let V::Inst(f) = first else { unreachable!() };
                            let slot = (f, index_kinds[p as usize]);
                            match alt_joins.get(&slot) {
                                Some(&r) => {
                                    repl[p as usize] = Some(V::Inst(r));
                                    changed = true;
                                }
                                None => {
                                    alt_joins.insert(slot, p);
                                }
                            }
                        }
                        None => {
                            joins.insert(key, V::Inst(p));
                        }
                    }
                }
            }
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut kept = Vec::with_capacity(body.len());
            for i in body {
                map_operands(&mut self.insts[i as usize].op, |v| {
                    let v = resolve(&repl, v);
                    let bit = known_bit(&facts, v);
                    changed |= bit != v;
                    bit
                });
                if let Op::Cmp(p, x, y) = self.insts[i as usize].op
                    && let Some(&holds) = facts.compares.get(&(p, x, y))
                {
                    repl[i as usize] = Some(if holds { yes } else { no });
                    changed = true;
                    continue;
                }
                if passes & FOLD != 0
                    && let Some(v) = self.simplify(i, &mut changed)
                {
                    repl[i as usize] = Some(v);
                    changed = true;
                    continue;
                }
                let class = self.class(&effects, i);
                let unchanging = match class {
                    Effect::Pure => passes & REUSE != 0,
                    Effect::Reads => fixed.is_some_and(|every| self.fixed_read(i, every)),
                    _ => false,
                };
                if unchanging {
                    let ctx = KeyCtx {
                        insts: &self.insts,
                        types: &self.types,
                    };
                    match known.get_or_insert(&ctx, i) {
                        Lookup::Hit(first) if !kinds_apart(&index_kinds, i, first) => {
                            if let V::Inst(f) = first {
                                index_kinds[f as usize] |= index_kinds[i as usize];
                            }
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        Lookup::Hit(_) => {
                            // Keep a second representative only when one
                            // heap-index kind must not be merged with another.
                            if let Some(key) = self.key(i) {
                                let slot = (key, index_kinds[i as usize]);
                                if let Some(&same_kind) = alt_known.get(&slot) {
                                    repl[i as usize] = Some(same_kind);
                                    changed = true;
                                    continue;
                                }
                                alt_known.insert(slot.clone(), V::Inst(i));
                                alt_added.push(slot);
                            }
                        }
                        Lookup::Inserted(hash) => added.push((hash, i)),
                        Lookup::Unkeyable => {}
                    }
                }
                // Reads of memory, and wave operations (the same lanes run
                // the whole block): the block's own earlier one.
                if passes & LOADS != 0 && matches!(class, Effect::Reads | Effect::Lanes) {
                    let ctx = KeyCtx {
                        insts: &self.insts,
                        types: &self.types,
                    };
                    match read.get_or_insert(&ctx, i) {
                        Lookup::Hit(first) if !kinds_apart(&index_kinds, i, first) => {
                            if let V::Inst(f) = first {
                                index_kinds[f as usize] |= index_kinds[i as usize];
                            }
                            repl[i as usize] = Some(first);
                            changed = true;
                            continue;
                        }
                        Lookup::Hit(_) => {
                            if let Some(key) = self.key(i) {
                                let slot = (key, index_kinds[i as usize]);
                                if let Some(&same_kind) = alt_read.get(&slot) {
                                    repl[i as usize] = Some(same_kind);
                                    changed = true;
                                    continue;
                                }
                                alt_read.insert(slot, V::Inst(i));
                            }
                        }
                        Lookup::Inserted(_) | Lookup::Unkeyable => {}
                    }
                }
                if class == Effect::Writes {
                    read.clear();
                    alt_read.clear();
                }
                kept.push(i);
            }
            self.blocks[b].body = kept;
            if let Some(Term::CondBr(c, t, f)) = self.blocks[b].term {
                let c = known_bit(&facts, resolve(&repl, c));
                self.blocks[b].term = Some(Term::CondBr(c, t, f));
            }
            steps.push(Step::Leave(added, alt_added, learned));
            for &c in tree.children[b].iter().rev() {
                steps.push(Step::Enter(c));
            }
        }
        if !changed {
            return false;
        }
        // Everything that read a replaced value reads its replacement
        // (joins read values from blocks walked after them).
        for blk in &mut self.blocks {
            blk.phis.retain(|&p| repl[p as usize].is_none());
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for blk in blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                map_operands(&mut insts[i as usize].op, |v| resolve(&repl, v));
            }
        }
        true
    }

    /// [`FOLD`]: a branch on a constant goes one way. The side not taken
    /// loses the branching block's values at its joins, and so do the joins
    /// of blocks that nothing reaches any more. Returns whether a branch
    /// changed.
    fn prune(&mut self) -> bool {
        let mut changed = false;
        for b in 0..self.blocks.len() {
            let Some(Term::CondBr(c, t, f)) = self.blocks[b].term else {
                continue;
            };
            // Both sides one block: two edges into it, left as they are.
            if t == f {
                continue;
            }
            let Some((_, k)) = self.int_k(c) else {
                continue;
            };
            let (taken, not) = if k != 0 { (t, f) } else { (f, t) };
            self.blocks[b].term = Some(Term::Br(taken));
            changed = true;
            for n in 0..self.blocks[not].phis.len() {
                let p = self.blocks[not].phis[n];
                if let Op::Phi(incoming) = &mut self.insts[p as usize].op {
                    incoming.retain(|&(_, from)| from != b);
                }
            }
        }
        if !changed {
            return false;
        }
        let reached = self.reached();
        let (blocks, insts) = (&self.blocks, &mut self.insts);
        for (_, blk) in blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &p in &blk.phis {
                if let Op::Phi(incoming) = &mut insts[p as usize].op {
                    incoming.retain(|&(_, from)| reached[from]);
                }
            }
        }
        true
    }

    /// A branch on a boolean negation goes on the original condition with
    /// its two destinations exchanged: `br (xor c, true), a, b` becomes
    /// `br c, b, a`. This form is equivalent for all inputs and avoids an
    /// AMD shader-compiler miscompile of negated branch conditions.
    fn branch_on_plain_conditions(&mut self) -> bool {
        let mut changed = false;
        for block in 0..self.blocks.len() {
            let Some(Term::CondBr(mut condition, mut then_block, mut else_block)) =
                self.blocks[block].term
            else {
                continue;
            };
            if then_block == else_block {
                continue;
            }
            let mut block_changed = false;
            loop {
                let V::Inst(inst) = condition else { break };
                let Op::Bin(Bin::Xor, left, right) = &self.insts[inst as usize].op else {
                    break;
                };
                // Boolean NOT is XOR with the single-bit value one, and only
                // for i1 values. Other integer XORs must remain untouched.
                let ty = self.insts[inst as usize].ty;
                if self.int_bits(ty) != Some(1) {
                    break;
                }
                if self.int_k(*left) == Some((1, 1)) {
                    condition = *right;
                } else if self.int_k(*right) == Some((1, 1)) {
                    condition = *left;
                } else {
                    break;
                }
                std::mem::swap(&mut then_block, &mut else_block);
                block_changed = true;
            }
            if block_changed {
                self.blocks[block].term = Some(Term::CondBr(condition, then_block, else_block));
                changed = true;
            }
        }
        changed
    }

    /// Whether instruction `i` must stay whatever reads it.
    fn has_effect(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    /// [`DEAD`]: keeps the instructions with an effect, the branch
    /// conditions, and what they read, transitively; the rest leave their
    /// blocks. Blocks no branch reaches are emptied (they are not written).
    fn drop_dead(&mut self) {
        let effects = self.effects();
        let reached = self.reached();
        let mut live = vec![false; self.insts.len()];
        let mut work: Vec<u32> = Vec::new();
        let mark = |live: &mut [bool], work: &mut Vec<u32>, v: V| {
            if let V::Inst(i) = v
                && !live[i as usize]
            {
                live[i as usize] = true;
                work.push(i);
            }
        };
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if self.has_effect(&effects, i) {
                    mark(&mut live, &mut work, V::Inst(i));
                }
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(&mut live, &mut work, c);
            }
        }
        while let Some(i) = work.pop() {
            for_each_operand(&self.insts[i as usize].op, |v| {
                mark(&mut live, &mut work, v)
            });
        }
        for (b, blk) in self.blocks.iter_mut().enumerate() {
            if reached[b] {
                blk.body.retain(|&i| live[i as usize]);
                blk.phis.retain(|&i| live[i as usize]);
            } else {
                blk.body.clear();
                blk.phis.clear();
            }
        }
        self.drop_unused_functions();
        self.drop_unused_tables();
    }

    /// See [`Usage`]: over the blocks reached from the entry.
    pub(crate) fn usage(&self) -> Usage {
        let mut u = Usage::default();
        let reached = self.reached();
        let wide = |ty: Ty| self.types[ty.0 as usize] == TypeDef::Int(64);
        // The first field of a handle's annotation: its kind, with the UAV
        // bit; the second: the component type and count.
        let annotation = |h: V| -> Option<(i64, i64)> {
            let V::Inst(a) = h else { return None };
            let Op::Call(f, args) = &self.insts[a as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.annotateHandle" {
                return None;
            }
            let V::Const(props) = *args.get(2)? else {
                return None;
            };
            let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
                return None;
            };
            match (
                &self.consts[fields[0] as usize].1,
                &self.consts[fields[1] as usize].1,
            ) {
                (Const::Int(kind), Const::Int(components)) => Some((*kind, *components)),
                _ => None,
            }
        };
        for (_, blk) in self.blocks.iter().enumerate().filter(|(b, _)| reached[*b]) {
            for &i in blk.phis.iter().chain(&blk.body) {
                let inst = &self.insts[i as usize];
                u.int64 |= wide(inst.ty);
                for_each_operand(&inst.op, |v| u.int64 |= wide(self.type_of(v)));
                let Op::Call(f, args) = &inst.op else {
                    continue;
                };
                let name = self.funcs[*f as usize].name.as_str();
                let name = name.strip_prefix("dx.op.").unwrap_or(name);
                if name.starts_with("wave") || name.starts_with("quad") {
                    u.wave_ops = true;
                } else if name == "annotateHandle" {
                    u.rovs |= annotation(V::Inst(i))
                        .is_some_and(|(kind, _)| kind & 0x2000 != 0);
                } else if name == "discard" {
                    u.discard = true;
                } else if name == "createHandleFromHeap" {
                    match args.get(2).and_then(|&s| self.int_k(s)) {
                        Some((_, 0)) => u.heap_views = true,
                        _ => u.heap_samplers = true,
                    }
                } else if name.starts_with("atomic") && name.ends_with(".i64") {
                    u.atomic64 = true;
                    u.uav_writes = true;
                } else if name.starts_with("rawBufferStore")
                    || name.starts_with("bufferStore")
                    || name.starts_with("textureStore")
                    || name.starts_with("atomic")
                    || name == "bufferUpdateCounter"
                {
                    u.uav_writes = true;
                } else if name.starts_with("textureLoad") || name.starts_with("bufferLoad") {
                    u.typed_uav_loads |= args.get(1).and_then(|&h| annotation(h)).is_none_or(
                        |(kind, components)| kind & 0x1000 != 0 && components >> 8 & 0xff > 1,
                    );
                }
            }
        }
        u
    }

    /// A constant table no remaining load reads leaves the module (the
    /// validator refuses an internal declaration nothing uses). Shared
    /// memory stays declared whether it is read or not.
    fn drop_unused_tables(&mut self) {
        let mut used: Vec<bool> = self.globals.iter().map(|g| g.init.is_none()).collect();
        if used.iter().all(|&u| u) {
            return;
        }
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Global(g) = v {
                        used[g as usize] = true;
                    }
                });
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Global(g)) = md {
                used[*g as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.globals.retain(|_| {
            old += 1;
            used[old - 1]
        });
        let renumber = |v: V| match v {
            V::Global(g) if used[g as usize] => V::Global(new[g as usize]),
            v => v,
        };
        for inst in &mut self.insts {
            map_operands(&mut inst.op, renumber);
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, v) = md {
                *v = renumber(*v);
            }
        }
    }

    /// Declarations no remaining call names leave the module (the validator
    /// refuses an external function nothing uses); the others keep their
    /// order, so `main` stays function 0.
    fn drop_unused_functions(&mut self) {
        let mut used: Vec<bool> = self.funcs.iter().map(|f| f.body).collect();
        for blk in &self.blocks {
            for &i in blk.phis.iter().chain(&blk.body) {
                if let Op::Call(f, _) = self.insts[i as usize].op {
                    used[f as usize] = true;
                }
            }
        }
        for md in &self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                used[*f as usize] = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut new = vec![u32::MAX; used.len()];
        for (next, (old, _)) in used.iter().enumerate().filter(|u| *u.1).enumerate() {
            new[old] = next as u32;
        }
        let mut old = 0;
        self.funcs.retain(|_| {
            old += 1;
            used[old - 1]
        });
        self.func_ids = self
            .funcs
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.clone(), i as u32))
            .collect();
        // Instructions that left their block keep a stale number: nothing
        // reads them again.
        for inst in &mut self.insts {
            if let Op::Call(f, _) = &mut inst.op
                && used[*f as usize]
            {
                *f = new[*f as usize];
            }
        }
        for md in &mut self.mds {
            if let MdDef::Value(_, V::Func(f)) = md {
                *f = new[*f as usize];
            }
        }
    }
}


#[cfg(test)]
mod coalesce_raw_read_tests {
    use super::*;

    fn setup() -> (Module, usize, V, V) {
        let mut module = Module::default();
        let block = module.new_block();
        let i32_ty = module.int(32);
        let i8_ty = module.int(8);
        let f32_ty = module.float();
        let result_ty = module.named_struct(
            "dx.types.ResRet.f32",
            vec![f32_ty, f32_ty, f32_ty, f32_ty, i32_ty],
        );
        let signature = module.func_ty(
            result_ty,
            vec![i32_ty, i32_ty, i32_ty, i32_ty, i8_ty, i32_ty],
        );
        let raw = module.function(
            "dx.op.rawBufferLoad.f32",
            signature,
            Some(Attr::ReadOnly),
            false,
        );
        let handle = module.i32(1);
        (module, block, raw, handle)
    }

    fn raw_read(module: &mut Module, block: usize, function: V, handle: V, offset: u32) -> V {
        let opcode = module.i32(0);
        let address = module.i32(offset);
        let i32_ty = module.int(32);
        let element = module.undef(i32_ty);
        let mask = module.i8(1);
        let align = module.i32(4);
        module.call(block, function, vec![opcode, handle, address, element, mask, align])
    }

    #[test]
    fn joins_adjacent_scalar_reads_and_rewrites_extract_lanes() {
        let (mut module, block, raw, handle) = setup();
        let first = raw_read(&mut module, block, raw, handle, 0);
        let second = raw_read(&mut module, block, raw, handle, 4);
        let _first_value = module.extract(block, first, 0);
        let second_value = module.extract(block, second, 0);

        assert!(module.coalesce_constant_raw_reads());
        let V::Inst(first_id) = first else { panic!() };
        let V::Inst(second_id) = second else { panic!() };
        let V::Inst(second_value_id) = second_value else { panic!() };
        assert!(module.blocks[block].body.contains(&first_id));
        assert!(!module.blocks[block].body.contains(&second_id));
        assert!(matches!(
            module.insts[second_value_id as usize].op,
            Op::Extract(V::Inst(source), 1) if source == first_id
        ));
        let Op::Call(_, args) = &module.insts[first_id as usize].op else { panic!() };
        assert_eq!(module.int_k(args[4]), Some((8, 3)));
    }

    #[test]
    fn does_not_join_non_contiguous_offsets() {
        let (mut module, block, raw, handle) = setup();
        let first = raw_read(&mut module, block, raw, handle, 0);
        let second = raw_read(&mut module, block, raw, handle, 8);
        module.extract(block, first, 0);
        module.extract(block, second, 0);

        assert!(!module.coalesce_constant_raw_reads());
    }

    #[test]
    fn does_not_join_across_a_write_or_aggregate_use() {
        let (mut module, block, raw, handle) = setup();
        let first = raw_read(&mut module, block, raw, handle, 0);
        module.extract(block, first, 0);
        let void = module.void();
        let barrier_ty = module.func_ty(void, vec![]);
        let barrier = module.function(
            "dx.op.barrier",
            barrier_ty,
            Some(Attr::NoDuplicate),
            false,
        );
        module.call(block, barrier, vec![]);
        let second = raw_read(&mut module, block, raw, handle, 4);
        module.extract(block, second, 0);

        assert!(!module.coalesce_constant_raw_reads());

        let (mut module, block, raw, handle) = setup();
        let first = raw_read(&mut module, block, raw, handle, 0);
        let second = raw_read(&mut module, block, raw, handle, 4);
        module.extract(block, first, 0);
        let void = module.void();
        let result_ty = module.type_of(second);
        let sink_ty = module.func_ty(void, vec![result_ty]);
        let sink = module.function("test.aggregate.sink", sink_ty, Some(Attr::NoUnwind), false);
        module.call(block, sink, vec![second]);
        module.extract(block, second, 0);

        assert!(!module.coalesce_constant_raw_reads());
    }
}

#[cfg(test)]
mod bitfield_extract_tests {
    use super::*;

    fn input(module: &mut Module, block: usize) -> V {
        let ty = module.int(32);
        let signature = module.func_ty(ty, vec![]);
        module.ptr(signature);
        let function = module.function("test.input.i32", signature, Some(Attr::ReadNone), false);
        module.call(block, function, vec![])
    }

    #[test]
    fn folds_masked_logical_shift_to_unsigned_bitfield_extract() {
        let mut module = Module::default();
        let block = module.new_block();
        let value = input(&mut module, block);
        let offset = module.i32(8);
        let shifted = module.bin(block, Bin::LShr, value, offset);
        let low_mask = module.i32(0xff);
        let result = module.bin(block, Bin::And, shifted, low_mask);

        assert!(module.fold_bitfield_extracts());
        let V::Inst(id) = result else { panic!() };
        let Op::Call(function, args) = &module.insts[id as usize].op else { panic!() };
        assert_eq!(module.funcs[*function as usize].name, "dx.op.tertiary.i32");
        assert_eq!(module.int_k(args[0]), Some((32, 52)));
        assert_eq!(module.int_k(args[1]), Some((32, 8)));
        assert_eq!(module.int_k(args[2]), Some((32, 8)));
        assert_eq!(args[3], value);
    }

    #[test]
    fn folds_arithmetic_shift_of_a_left_shift_to_signed_extract() {
        let mut module = Module::default();
        let block = module.new_block();
        let value = input(&mut module, block);
        let left = module.i32(5);
        let right = module.i32(9);
        let shifted_left = module.bin(block, Bin::Shl, value, left);
        let result = module.bin(block, Bin::AShr, shifted_left, right);

        assert!(module.fold_bitfield_extracts());
        let V::Inst(id) = result else { panic!() };
        let Op::Call(function, args) = &module.insts[id as usize].op else { panic!() };
        assert_eq!(module.funcs[*function as usize].name, "dx.op.tertiary.i32");
        assert_eq!(module.int_k(args[0]), Some((32, 51)));
        assert_eq!(module.int_k(args[1]), Some((32, 23)));
        assert_eq!(module.int_k(args[2]), Some((32, 4)));
        assert_eq!(args[3], value);
    }

    #[test]
    fn rejects_non_contiguous_masks_and_out_of_range_shifts() {
        let mut module = Module::default();
        let block = module.new_block();
        let value = input(&mut module, block);
        let offset = module.i32(32);
        let shifted = module.bin(block, Bin::LShr, value, offset);
        let bad_mask = module.i32(0x1d);
        let bad_mask_result = module.bin(block, Bin::And, shifted, bad_mask);
        let full_mask = module.i32(0xff);
        let bad_shift_result = module.bin(block, Bin::And, shifted, full_mask);

        assert!(!module.fold_bitfield_extracts());
        for value in [bad_mask_result, bad_shift_result] {
            let V::Inst(id) = value else { panic!() };
            assert!(matches!(module.insts[id as usize].op, Op::Bin(Bin::And, ..)));
        }
    }
}

#[cfg(test)]
mod narrow_raw_load_tests {
    use super::*;

    fn raw_load(lanes: &[u32], aggregate_use: bool, address_defined: bool) -> (Module, V) {
        let mut module = Module::default();
        let block = module.new_block();
        let void = module.void();
        let i32_ty = module.int(32);
        let i8_ty = module.int(8);
        let f32_ty = module.float();
        let result_ty = module.named_struct(
            "dx.types.ResRet.f32",
            vec![f32_ty, f32_ty, f32_ty, f32_ty, i32_ty],
        );
        let raw_ty = module.func_ty(
            result_ty,
            vec![i32_ty, i32_ty, i32_ty, i32_ty, i8_ty, i32_ty],
        );
        module.ptr(raw_ty);
        let raw = module.function(
            "dx.op.rawBufferLoad.f32",
            raw_ty,
            Some(Attr::ReadOnly),
            false,
        );
        let sink_ty = module.func_ty(void, vec![result_ty]);
        module.ptr(sink_ty);
        let sink = module.function("test.aggregate.sink", sink_ty, Some(Attr::NoUnwind), false);

        let zero = module.i32(0);
        let address = if address_defined { module.i32(16) } else { module.undef(i32_ty) };
        let element = module.undef(i32_ty);
        let mask = module.i8(15);
        let align = module.i32(4);
        let read = module.call(block, raw, vec![zero, zero, address, element, mask, align]);
        for &lane in lanes {
            module.extract(block, read, lane);
        }
        if aggregate_use {
            module.call(block, sink, vec![read]);
        }
        module.terminate(block, Term::Ret);
        (module, read)
    }

    #[test]
    fn narrows_to_the_highest_extracted_component() {
        let (mut module, read) = raw_load(&[2], false, true);
        module.narrow_raw_loads();
        let width = module.raw_read_width(read).expect("a valid raw read");
        assert_eq!(width, 3);
        let V::Inst(id) = read else { panic!() };
        let Op::Call(_, args) = &module.insts[id as usize].op else { panic!() };
        assert_eq!(module.int_k(args[4]), Some((8, 7)));
    }

    #[test]
    fn keeps_full_mask_for_aggregate_or_status_uses() {
        for (lanes, aggregate_use) in [(&[0, 1][..], true), (&[4][..], false)] {
            let (mut module, read) = raw_load(lanes, aggregate_use, true);
            module.narrow_raw_loads();
            let V::Inst(id) = read else { panic!() };
            let Op::Call(_, args) = &module.insts[id as usize].op else { panic!() };
            assert_eq!(module.int_k(args[4]), Some((8, 15)));
        }
    }

    #[test]
    fn leaves_reads_with_unknown_addresses_unchanged() {
        let (mut module, read) = raw_load(&[0], false, false);
        module.narrow_raw_loads();
        let V::Inst(id) = read else { panic!() };
        let Op::Call(_, args) = &module.insts[id as usize].op else { panic!() };
        assert_eq!(module.int_k(args[4]), Some((8, 15)));
    }
}

#[cfg(test)]
mod repeated_raw_read_tests {
    use super::*;

    fn pair(with_write: bool) -> (Module, V, V, V) {
        let mut module = Module::default();
        let block = module.new_block();
        let void = module.void();
        let i32_ty = module.int(32);
        let i8_ty = module.int(8);
        let f32_ty = module.float();
        let result_ty = module.named_struct(
            "dx.types.ResRet.f32",
            vec![f32_ty, f32_ty, f32_ty, f32_ty, i32_ty],
        );
        let raw_ty = module.func_ty(
            result_ty,
            vec![i32_ty, i32_ty, i32_ty, i32_ty, i8_ty, i32_ty],
        );
        module.ptr(raw_ty);
        let raw = module.function(
            "dx.op.rawBufferLoad.f32",
            raw_ty,
            Some(Attr::ReadOnly),
            false,
        );
        let zero = module.i32(0);
        let address = module.i32(16);
        let element = module.undef(i32_ty);
        let align = module.i32(4);
        let first_mask = module.i8(1);
        let first = module.call(
            block,
            raw,
            vec![zero, zero, address, element, first_mask, align],
        );
        module.extract(block, first, 0);

        if with_write {
            let write_ty = module.func_ty(void, vec![]);
            module.ptr(write_ty);
            let write = module.function("test.write", write_ty, None, false);
            module.call(block, write, vec![]);
        }

        let second_mask = module.i8(3);
        let second = module.call(
            block,
            raw,
            vec![zero, zero, address, element, second_mask, align],
        );
        let second_lane = module.extract(block, second, 1);
        module.terminate(block, Term::Ret);
        (module, first, second, second_lane)
    }

    #[test]
    fn merges_same_address_reads_and_widens_the_first_mask() {
        let (mut module, first, second, second_lane) = pair(false);
        let (V::Inst(first_id), V::Inst(second_id), V::Inst(extract_id)) =
            (first, second, second_lane)
        else {
            panic!("raw reads and extracts must be SSA instructions");
        };

        assert!(module.merge_repeated_raw_reads());
        assert!(!module.blocks[0].body.contains(&second_id));
        let Op::Call(_, args) = &module.insts[first_id as usize].op else {
            panic!("the representative must remain a raw-buffer call");
        };
        assert_eq!(module.int_k(args[4]), Some((8, 3)));
        assert!(matches!(
            module.insts[extract_id as usize].op,
            Op::Extract(V::Inst(source), 1) if source == first_id
        ));
    }

    #[test]
    fn does_not_merge_reads_across_a_write_like_effect() {
        let (mut module, _, second, _) = pair(true);
        let V::Inst(second_id) = second else {
            panic!("the duplicate must be an SSA instruction");
        };
        assert!(!module.merge_repeated_raw_reads());
        assert!(module.blocks[0].body.contains(&second_id));
    }
}

#[cfg(test)]
mod nextgen_integer_tests {
    use super::*;

    #[test]
    fn strength_reduces_power_of_two_mul_udiv_and_urem() {
        let mut module = Module::default();
        let block = module.new_block();
        let i32_ty = module.int(32);
        let source_ptr = module.global("source", i32_ty, 3);
        let mul_ptr = module.global("mul_result", i32_ty, 3);
        let div_ptr = module.global("div_result", i32_ty, 3);
        let rem_ptr = module.global("rem_result", i32_ty, 3);
        let value = module.load(block, source_ptr);
        let factor = module.i32(128);
        let divisor = module.i32(8);
        let multiply = module.bin(block, Bin::Mul, factor, value);
        let divide = module.bin(block, Bin::UDiv, value, divisor);
        let remainder = module.bin(block, Bin::URem, value, divisor);
        module.store(block, mul_ptr, multiply);
        module.store(block, div_ptr, divide);
        module.store(block, rem_ptr, remainder);
        module.terminate(block, Term::Ret);

        module.optimise(FOLD | DEAD);

        let V::Inst(multiply_id) = multiply else { panic!("multiply must be an instruction") };
        let V::Inst(divide_id) = divide else { panic!("divide must be an instruction") };
        let V::Inst(remainder_id) = remainder else { panic!("remainder must be an instruction") };
        assert!(matches!(
            module.insts[multiply_id as usize].op,
            Op::Bin(Bin::Shl, source, shift)
                if source == value && module.int_k(shift) == Some((32, 7))
        ));
        assert!(matches!(
            module.insts[divide_id as usize].op,
            Op::Bin(Bin::LShr, source, shift)
                if source == value && module.int_k(shift) == Some((32, 3))
        ));
        assert!(matches!(
            module.insts[remainder_id as usize].op,
            Op::Bin(Bin::And, source, mask)
                if source == value && module.int_k(mask) == Some((32, 7))
        ));
    }

    #[test]
    fn strength_reduces_64_bit_power_of_two_arithmetic() {
        let mut module = Module::default();
        let block = module.new_block();
        let i64_ty = module.int(64);
        let source_ptr = module.global("source64", i64_ty, 3);
        let mul_ptr = module.global("mul_result64", i64_ty, 3);
        let div_ptr = module.global("div_result64", i64_ty, 3);
        let rem_ptr = module.global("rem_result64", i64_ty, 3);
        let value = module.load(block, source_ptr);
        let high_bit = module.int_const(i64_ty, i64::MIN);
        let divisor = module.int_const(i64_ty, 16);
        let multiply = module.bin(block, Bin::Mul, high_bit, value);
        let divide = module.bin(block, Bin::UDiv, value, divisor);
        let remainder = module.bin(block, Bin::URem, value, divisor);
        module.store(block, mul_ptr, multiply);
        module.store(block, div_ptr, divide);
        module.store(block, rem_ptr, remainder);
        module.terminate(block, Term::Ret);

        module.optimise(FOLD | DEAD);

        let (V::Inst(multiply_id), V::Inst(divide_id), V::Inst(remainder_id)) =
            (multiply, divide, remainder)
        else {
            panic!("64-bit arithmetic must produce SSA instructions");
        };
        assert!(matches!(
            module.insts[multiply_id as usize].op,
            Op::Bin(Bin::Shl, source, shift)
                if source == value && module.int_k(shift) == Some((64, 63))
        ));
        assert!(matches!(
            module.insts[divide_id as usize].op,
            Op::Bin(Bin::LShr, source, shift)
                if source == value && module.int_k(shift) == Some((64, 4))
        ));
        assert!(matches!(
            module.insts[remainder_id as usize].op,
            Op::Bin(Bin::And, source, mask)
                if source == value && module.int_k(mask) == Some((64, 15))
        ));
    }

    #[test]
    fn combines_nested_unsigned_minmax_instructions() {
        let mut module = Module::default();
        let block = module.new_block();
        let i32_ty = module.int(32);
        let binary_ty = module.func_ty(i32_ty, vec![i32_ty; 3]);
        let binary = module.function(
            "dx.op.binary.i32",
            binary_ty,
            Some(Attr::ReadNone),
            false,
        );
        let source_ptr = module.global("source", i32_ty, 3);
        let max_ptr = module.global("max_result", i32_ty, 3);
        let min_ptr = module.global("min_result", i32_ty, 3);
        let value = module.load(block, source_ptr);
        let umax = module.i32(39);
        let umin = module.i32(40);
        let five = module.i32(5);
        let nine = module.i32(9);
        let thirteen = module.i32(13);
        let seven = module.i32(7);
        let max_inner = module.call(block, binary, vec![umax, value, five]);
        let max_outer = module.call(block, binary, vec![umax, max_inner, nine]);
        let min_inner = module.call(block, binary, vec![umin, value, thirteen]);
        let min_outer = module.call(block, binary, vec![umin, min_inner, seven]);
        module.store(block, max_ptr, max_outer);
        module.store(block, min_ptr, min_outer);
        module.terminate(block, Term::Ret);

        module.optimise(FOLD | DEAD);

        let V::Inst(max_id) = max_outer else { panic!("outer max must be an instruction") };
        let V::Inst(min_id) = min_outer else { panic!("outer min must be an instruction") };
        assert!(matches!(
            &module.insts[max_id as usize].op,
            Op::Call(_, args)
                if args[1] == value && module.int_k(args[2]) == Some((32, 9))
        ));
        assert!(matches!(
            &module.insts[min_id as usize].op,
            Op::Call(_, args)
                if args[1] == value && module.int_k(args[2]) == Some((32, 7))
        ));
    }
}

#[cfg(test)]
mod live_range_scheduling_tests {
    use super::*;

    #[test]
    fn sinks_single_use_integer_ops_to_their_consumer() {
        let mut m = Module::default();
        let b = m.new_block();
        let i32t = m.int(32);
        let source_ptr = m.global("source", i32t, 3);
        let result_ptr = m.global("result", i32t, 3);
        let source = m.load(b, source_ptr);
        let one = m.i32(1);
        let two = m.i32(2);
        let early = m.bin(b, Bin::Add, source, one);
        let middle = m.bin(b, Bin::Mul, source, two);
        let result = m.bin(b, Bin::Xor, early, middle);
        m.store(b, result_ptr, result);
        m.terminate(b, Term::Ret);

        assert!(m.sink_single_use_pure());
        let body = &m.blocks[b].body;
        let result_id = match result { V::Inst(i) => i, _ => panic!() };
        let early_id = match early { V::Inst(i) => i, _ => panic!() };
        let middle_id = match middle { V::Inst(i) => i, _ => panic!() };
        let result_pos = body.iter().position(|&i| i == result_id).unwrap();
        assert_eq!(body[result_pos - 2], early_id);
        assert_eq!(body[result_pos - 1], middle_id);
    }

    #[test]
    fn does_not_sink_values_used_by_multiple_instructions() {
        let mut m = Module::default();
        let b = m.new_block();
        let i32t = m.int(32);
        let source_ptr = m.global("source", i32t, 3);
        let result_ptr = m.global("result", i32t, 3);
        let source = m.load(b, source_ptr);
        let one = m.i32(1);
        let two = m.i32(2);
        let shared = m.bin(b, Bin::Add, source, one);
        let first = m.bin(b, Bin::Mul, shared, two);
        let second = m.bin(b, Bin::Xor, shared, two);
        let result = m.bin(b, Bin::Or, first, second);
        m.store(b, result_ptr, result);
        m.terminate(b, Term::Ret);

        assert!(m.sink_single_use_pure());
        let body = &m.blocks[b].body;
        let shared_id = match shared { V::Inst(i) => i, _ => panic!() };
        let first_id = match first { V::Inst(i) => i, _ => panic!() };
        let second_id = match second { V::Inst(i) => i, _ => panic!() };
        let shared_pos = body.iter().position(|&i| i == shared_id).unwrap();
        assert!(shared_pos < body.iter().position(|&i| i == first_id).unwrap());
        assert!(shared_pos < body.iter().position(|&i| i == second_id).unwrap());
    }
}

#[cfg(test)]
mod masked_bitfield_tests {
    use super::*;

    fn masked_ubfe(mask: u32, keep_original: bool) -> (Module, V, V) {
        let mut module = Module::default();
        let block = module.new_block();
        let i32_ty = module.int(32);
        let ubfe_ty = module.func_ty(i32_ty, vec![i32_ty; 4]);
        let ubfe = module.function(
            "dx.op.tertiary.i32",
            ubfe_ty,
            Some(Attr::ReadNone),
            false,
        );
        let source_ptr = module.global("source", i32_ty, 3);
        let result_ptr = module.global("masked_result", i32_ty, 3);
        let original_ptr = module.global("original_result", i32_ty, 3);
        let source = module.load(block, source_ptr);
        let opcode = module.i32(52);
        let width = module.i32(16);
        let offset = module.i32(8);
        let extract = module.call(block, ubfe, vec![opcode, width, offset, source]);
        let mask = module.i32(mask);
        let masked = module.bin(block, Bin::And, extract, mask);
        module.store(block, result_ptr, masked);
        if keep_original {
            module.store(block, original_ptr, extract);
        }
        module.terminate(block, Term::Ret);
        (module, masked, extract)
    }

    #[test]
    fn narrows_ubfe_mask_without_changing_shared_original_value() {
        let (mut module, masked, original) = masked_ubfe(0xff, true);
        let (V::Inst(masked_id), V::Inst(original_id)) = (masked, original) else {
            panic!("masked and original values must be SSA instructions");
        };

        module.optimise(FOLD | DEAD);

        let Op::Call(_, masked_args) = &module.insts[masked_id as usize].op else {
            panic!("the masked extraction should remain a UBFE call");
        };
        assert_eq!(module.int_k(masked_args[1]), Some((32, 8)));
        let Op::Call(_, original_args) = &module.insts[original_id as usize].op else {
            panic!("the original extraction must remain available");
        };
        assert_eq!(module.int_k(original_args[1]), Some((32, 16)));
    }

    #[test]
    fn leaves_noncontiguous_ubfe_masks_unchanged() {
        let (mut module, masked, _) = masked_ubfe(0x0d, true);
        let V::Inst(masked_id) = masked else {
            panic!("masked value must be an SSA instruction");
        };

        module.optimise(FOLD | DEAD);

        assert!(matches!(
            module.insts[masked_id as usize].op,
            Op::Bin(Bin::And, ..)
        ));
    }

    #[test]
    fn removes_matching_left_and_logical_right_shift_pair_under_low_mask() {
        let mut module = Module::default();
        let block = module.new_block();
        let i32_ty = module.int(32);
        let source_ptr = module.global("source", i32_ty, 3);
        let result_ptr = module.global("result", i32_ty, 3);
        let source = module.load(block, source_ptr);
        let shift = module.i32(3);
        let low_mask = module.i32(0x1f);
        let left = module.bin(block, Bin::Shl, source, shift);
        let right = module.bin(block, Bin::LShr, left, shift);
        let masked = module.bin(block, Bin::And, right, low_mask);
        module.store(block, result_ptr, masked);
        module.terminate(block, Term::Ret);
        let V::Inst(masked_id) = masked else {
            panic!("masked value must be an SSA instruction");
        };

        module.optimise(FOLD | DEAD);

        assert!(matches!(
            module.insts[masked_id as usize].op,
            Op::Bin(Bin::And, value, mask)
                if value == source && module.int_k(mask) == Some((32, 0x1f))
        ));
    }
}

#[cfg(test)]
mod inst_set_tests {
    use super::*;

    #[test]
    fn value_numbering_finds_commuted_integer_ops_and_removes_entries() {
        let mut module = Module::default();
        let block = module.new_block();
        let left = module.i32(17);
        let right = module.i32(29);
        let first = module.bin(block, Bin::Add, left, right);
        let commuted = module.bin(block, Bin::Add, right, left);
        let different = module.bin(block, Bin::Sub, left, right);
        let (V::Inst(first_id), V::Inst(commuted_id), V::Inst(different_id)) =
            (first, commuted, different)
        else {
            panic!("arithmetic instructions must produce SSA values");
        };

        let context = KeyCtx {
            insts: &module.insts,
            types: &module.types,
        };
        let mut set = InstSet::default();
        let hash = match set.get_or_insert(&context, first_id) {
            Lookup::Inserted(hash) => hash,
            other => panic!("first insert: {other:?}"),
        };
        assert!(matches!(
            set.get_or_insert(&context, commuted_id),
            Lookup::Hit(V::Inst(id)) if id == first_id
        ));
        assert!(matches!(
            set.get_or_insert(&context, different_id),
            Lookup::Inserted(_)
        ));

        set.remove(hash, first_id);
        assert!(matches!(
            set.get_or_insert(&context, commuted_id),
            Lookup::Inserted(_)
        ));
    }
}

#[cfg(test)]
mod amd_heap_index_tests {
    use super::*;

    /// The indices of three equal heap-handle expressions with the given
    /// uniform/non-uniform marks, after the REUSE pass.
    fn three_handle_indices(flags: [bool; 3]) -> [V; 3] {
        let mut m = Module::default();
        let (i32t, void) = (m.int(32), m.void());
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let tid_ty = m.func_ty(i32t, vec![i32t, i32t]);
        m.ptr(tid_ty);
        let tid = m.function("dx.op.threadIdInGroup.i32", tid_ty, Some(Attr::ReadNone), false);
        let bool_t = m.int(1);
        let heap_ty = m.func_ty(i32t, vec![i32t, i32t, bool_t, bool_t]);
        m.ptr(heap_ty);
        let heap = m.function("dx.op.createHandleFromHeap", heap_ty, Some(Attr::ReadNone), false);
        let sink_ty = m.func_ty(void, vec![i32t, i32t, i32t, i32t]);
        m.ptr(sink_ty);
        let sink = m.function("dx.op.sink", sink_ty, Some(Attr::NoUnwind), false);
        let b = m.new_block();
        let (k95, k0, k1, k218) = (m.i32(95), m.i32(0), m.i32(1), m.i32(218));
        let no = m.bool(false);
        let lane = m.call(b, tid, vec![k95, k0]);
        let mut handles = Vec::new();
        for flag in flags {
            let index = m.bin(b, Bin::Add, lane, k1);
            let non_uniform = m.bool(flag);
            handles.push(m.call(b, heap, vec![k218, index, no, non_uniform]));
        }
        m.call(b, sink, vec![k0, handles[0], handles[1], handles[2]]);
        m.terminate(b, Term::Ret);
        m.optimise(REUSE);
        let index = |m: &Module, h: V| {
            let V::Inst(i) = h else { panic!() };
            let Op::Call(_, args) = &m.insts[i as usize].op else { panic!() };
            args[1]
        };
        [index(&m, handles[0]), index(&m, handles[1]), index(&m, handles[2])]
    }

    #[test]
    fn same_kind_heap_indices_still_merge_around_the_other_kind() {
        let [uniform, non_uniform_a, non_uniform_b] = three_handle_indices([false, true, true]);
        assert_ne!(uniform, non_uniform_a);
        assert_eq!(non_uniform_a, non_uniform_b);

        let [non_uniform, uniform_a, uniform_b] = three_handle_indices([true, false, false]);
        assert_ne!(non_uniform, uniform_a);
        assert_eq!(uniform_a, uniform_b);

        let [a, b, c] = three_handle_indices([true, true, true]);
        assert_eq!(a, b);
        assert_eq!(b, c);
    }
}


#[cfg(test)]
mod plain_branch_condition_tests {
    use super::*;

    fn negated_branch() -> (Module, usize, V, usize, usize) {
        let mut m = Module::default();
        let bool_ty = m.int(1);
        let void = m.void();
        let main_ty = m.func_ty(void, vec![]);
        m.ptr(main_ty);
        m.function("main", main_ty, None, true);
        let condition_ty = m.func_ty(bool_ty, vec![]);
        m.ptr(condition_ty);
        let condition_fn = m.function(
            "test.condition",
            condition_ty,
            Some(Attr::ReadNone),
            false,
        );
        let (entry, then_block, else_block) = (m.new_block(), m.new_block(), m.new_block());
        let condition = m.call(entry, condition_fn, vec![]);
        let one = m.bool(true);
        let negated = m.bin(entry, Bin::Xor, condition, one);
        m.terminate(entry, Term::CondBr(negated, then_block, else_block));
        m.terminate(then_block, Term::Ret);
        m.terminate(else_block, Term::Ret);
        (m, entry, condition, then_block, else_block)
    }

    #[test]
    fn negated_boolean_branch_swaps_targets() {
        let (mut m, entry, condition, then_block, else_block) = negated_branch();
        assert!(m.branch_on_plain_conditions());
        assert!(matches!(
            m.blocks[entry].term,
            Some(Term::CondBr(c, t, f))
                if c == condition && t == else_block && f == then_block
        ));
        assert!(!m.branch_on_plain_conditions());
    }

    #[test]
    fn double_negation_restores_original_targets() {
        let (mut m, entry, condition, then_block, else_block) = negated_branch();
        let one = m.bool(true);
        let negated = m.bin(entry, Bin::Xor, condition, one);
        let double_negated = m.bin(entry, Bin::Xor, negated, one);
        m.blocks[entry].term = Some(Term::CondBr(double_negated, then_block, else_block));
        assert!(m.branch_on_plain_conditions());
        assert!(matches!(
            m.blocks[entry].term,
            Some(Term::CondBr(c, t, f))
                if c == condition && t == then_block && f == else_block
        ));
    }

    #[test]
    fn optimizer_emits_plain_branch_after_fold_and_dead_passes() {
        let (mut m, entry, condition, then_block, else_block) = negated_branch();
        m.optimise(FOLD | DEAD);
        assert!(matches!(
            m.blocks[entry].term,
            Some(Term::CondBr(c, t, f))
                if c == condition && t == else_block && f == then_block
        ));
    }

    #[test]
    fn identical_branch_targets_are_not_rewritten() {
        let (mut m, entry, condition, then_block, _) = negated_branch();
        let one = m.bool(true);
        let negated = m.bin(entry, Bin::Xor, condition, one);
        m.blocks[entry].term = Some(Term::CondBr(negated, then_block, then_block));
        assert!(!m.branch_on_plain_conditions());
        assert!(matches!(
            m.blocks[entry].term,
            Some(Term::CondBr(c, t, f)) if c == negated && t == then_block && f == then_block
        ));
    }
}
