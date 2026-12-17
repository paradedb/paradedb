// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

use std::alloc::{GlobalAlloc, System};
use std::cell::Cell;
use std::fmt::Display;

/// Thread-local memory budget for the innermost active scope.
///
/// This is read and written from inside the global allocator, so nothing here may allocate and
/// the thread-local must be `const`-initialized (no lazy init, no destructor). All members are
/// `Cell`s for that reason.
///
/// Scopes nest: [`with_budget`] saves the enclosing scope's state on the stack, installs a fresh
/// scope, and restores (and folds the child's usage into) the enclosing scope when it ends. The
/// limits stored here are *effective* limits, already capped by what the enclosing scopes have
/// in use, so checking them never has to walk up a chain of parents.
///
/// `scope_used` is i64 to allow for sub-zero values. This will happen when memory allocated in an
/// enclosing scope (or on another thread) is freed in this one.
pub struct Budget {
    soft_budget: Cell<usize>,
    hard_budget: Cell<usize>,
    scope_used: Cell<i64>,
    peak: Cell<usize>,
}

impl Budget {
    const fn new() -> Self {
        Self {
            soft_budget: Cell::new(usize::MAX),
            hard_budget: Cell::new(usize::MAX),
            scope_used: Cell::new(0),
            peak: Cell::new(0),
        }
    }

    fn exceeded(&self) -> bool {
        let peak = self.peak.get();
        let hard = self.hard_budget.get();
        // panic only in test builds
        if cfg!(debug_assertions) && peak > hard {
            panic!("hard budget of {} exceeded with peak of {}", hard, peak);
        }
        peak > self.soft_budget.get()
    }

    #[inline(always)]
    fn charge(&self, size: usize) {
        let used = self.scope_used.get() + size as i64;
        self.scope_used.set(used);
        self.peak.update(|peak| peak.max(used.max(0) as usize));
    }

    #[inline(always)]
    fn release(&self, size: usize) {
        self.scope_used.update(|used| used - size as i64);
    }

    /// Accounts for an allocation growing or shrinking from `old` to `new` bytes.
    #[inline(always)]
    fn resize(&self, old: usize, new: usize) {
        if new > old {
            self.charge(new - old);
        } else {
            self.release(old - new);
        }
    }

    /// Starts a nested scope and returns the enclosing scope's state, to be passed to
    /// [`Budget::exit`] when the nested scope ends. `hard` is raised to `soft` if it is lower.
    fn enter(&self, soft: usize, hard: Option<usize>) -> SavedScope {
        let hard = hard.unwrap_or(usize::MAX).max(soft);
        let saved = SavedScope {
            soft: self.soft_budget.get(),
            hard: self.hard_budget.get(),
            used: self.scope_used.get(),
            peak: self.peak.get(),
        };
        // The child's allocations sit on top of what the parent has in use, and the parent
        // can't allocate while the child is current, so the room left in the parent is fixed
        // for the child's lifetime.
        let parent_in_use = saved.used.max(0) as usize;
        self.soft_budget
            .set(soft.min(saved.soft.saturating_sub(parent_in_use)));
        self.hard_budget
            .set(hard.min(saved.hard.saturating_sub(parent_in_use)));
        self.scope_used.set(0);
        self.peak.set(0);
        saved
    }

    /// Ends the current scope, restoring the enclosing scope saved by [`Budget::enter`].
    fn exit(&self, saved: SavedScope) {
        let child_used = self.scope_used.get();
        let child_peak = self.peak.get();
        self.soft_budget.set(saved.soft);
        self.hard_budget.set(saved.hard);
        // Whatever the child left allocated (or freed of the parent's) now belongs to the
        // parent.
        self.scope_used.set(saved.used + child_used);
        let parent_in_use = saved.used.max(0) as usize;
        self.peak.set(saved.peak.max(parent_in_use + child_peak));
    }
}

/// The enclosing scope's state, saved while a nested scope is current.
#[derive(Clone, Copy)]
struct SavedScope {
    soft: usize,
    hard: usize,
    used: i64,
    peak: usize,
}

thread_local! {
    static THREAD_MEMORY_BUDGET: Budget = const { Budget::new() };
}

/// Guard for one nested budget scope, holding the enclosing scope's state by value.
///
/// Private so that scopes can only be made through [`with_budget`], which guarantees they end in
/// the reverse order they began. `!Send` (through `&Budget`, as `Budget` is `!Sync`), as it must
/// be dropped on the thread that made it.
struct BudgetScope<'a> {
    budget: &'a Budget,
    saved: SavedScope,
}

impl<'a> BudgetScope<'a> {
    fn enter(budget: &'a Budget, soft: usize, hard: Option<usize>) -> Self {
        Self {
            budget,
            saved: budget.enter(soft, hard),
        }
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because this type holds no postgres resources
impl Drop for BudgetScope<'_> {
    fn drop(&mut self) {
        self.budget.exit(self.saved);
    }
}

/// Runs `f` under a memory budget scoped to this thread, nested inside any enclosing budget.
///
/// While `f` runs, [`memory_budget_has_been_exceeded`] and [`maybe_memory_budget_exceeded`] check
/// against this budget, which has been capped by what's available in the enclosing budget,
/// so that it won't be exceeded either. `hard` defaults to no limit, and is raised to `soft` if it
/// is lower. When `f` returns (or unwinds), usage is folded back into the enclosing scope.
pub fn with_budget<R>(soft: usize, hard: Option<usize>, f: impl FnOnce() -> R) -> R {
    THREAD_MEMORY_BUDGET.with(|b| {
        let _scope = BudgetScope::enter(b, soft, hard);
        f()
    })
}

#[derive(Debug)]
pub struct BudgetExceededError {
    budget: usize,
    peak: usize,
}
impl Display for BudgetExceededError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Memory budget of {} was exceeded with peak of {}",
            self.budget, self.peak,
        )
    }
}
impl std::error::Error for BudgetExceededError {}

pub fn memory_budget_has_been_exceeded() -> bool {
    // only check in test builds; always false otherwise
    cfg!(debug_assertions) && THREAD_MEMORY_BUDGET.with(|b| b.exceeded())
}

pub fn maybe_memory_budget_exceeded() -> Result<(), BudgetExceededError> {
    THREAD_MEMORY_BUDGET.with(|b| {
        // only check in test builds
        if cfg!(debug_assertions) && b.exceeded() {
            Err(BudgetExceededError {
                budget: b.soft_budget.get(),
                peak: b.peak.get(),
            })
        } else {
            Ok(())
        }
    })
}

pub struct BudgetAlloc;
unsafe impl GlobalAlloc for BudgetAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe {
            let ptr = System.alloc(layout);
            if !ptr.is_null() {
                THREAD_MEMORY_BUDGET.with(|b| b.charge(layout.size()));
            }
            ptr
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        unsafe {
            let current_size = layout.size();
            let reallocated = System.realloc(ptr, layout, new_size);
            if reallocated.is_null() {
                // null indicates failure, so we shouldn't update
                return reallocated;
            }
            THREAD_MEMORY_BUDGET.with(|b| b.resize(current_size, new_size));
            reallocated
        }
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe {
            let ptr = System.alloc_zeroed(layout);
            if !ptr.is_null() {
                THREAD_MEMORY_BUDGET.with(|b| b.charge(layout.size()));
            }
            ptr
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe {
            let size = layout.size();
            System.dealloc(ptr, layout);
            THREAD_MEMORY_BUDGET.with(|b| b.release(size));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[global_allocator]
    static GLOBAL: BudgetAlloc = BudgetAlloc;

    fn peak() -> usize {
        THREAD_MEMORY_BUDGET.with(|b| b.peak.get())
    }

    #[test]
    fn soft_budget_is_reported() {
        with_budget(1024, Some(1 << 20), || {
            assert!(maybe_memory_budget_exceeded().is_ok());
            let v = vec![0u8; 4096];
            assert!(memory_budget_has_been_exceeded());
            let err = maybe_memory_budget_exceeded().unwrap_err();
            assert_eq!(err.budget, 1024);
            drop(v);
            // the peak sticks after the memory is freed
            assert!(memory_budget_has_been_exceeded());
        });
    }

    #[test]
    fn child_is_capped_by_parent_usage() {
        with_budget(10_000, Some(1 << 20), || {
            let held = vec![0u8; 8_000];
            with_budget(1 << 20, Some(1 << 21), || {
                // 8_000 held by the parent leaves at most 2_000 for the child
                let v = vec![0u8; 4_000];
                assert!(memory_budget_has_been_exceeded());
                drop(v);
            });
            drop(held);
        });
    }

    #[test]
    fn child_peak_folds_into_parent() {
        with_budget(1 << 30, None, || {
            let held = vec![0u8; 1_000];
            let before = peak();
            with_budget(1 << 30, None, || {
                let v = vec![0u8; 5_000];
                assert!(peak() >= 5_000);
                drop(v);
            });
            // the parent saw its own 1_000 plus the child's 5_000 at once
            assert!(peak() >= before + 5_000);
            assert!(peak() >= 6_000);
            drop(held);
        });
    }

    #[test]
    fn scope_is_restored_on_exit() {
        let soft = THREAD_MEMORY_BUDGET.with(|b| b.soft_budget.get());
        with_budget(1, Some(1 << 20), || {
            #[allow(clippy::useless_vec)]
            let _v = vec![0u8; 64];
            assert!(memory_budget_has_been_exceeded());
        });
        assert_eq!(THREAD_MEMORY_BUDGET.with(|b| b.soft_budget.get()), soft);
        assert!(!memory_budget_has_been_exceeded());
    }

    #[test]
    #[should_panic(expected = "hard budget")]
    fn hard_budget_panics() {
        with_budget(100, Some(200), || {
            let _v = vec![0u8; 1_000];
            memory_budget_has_been_exceeded();
        });
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    // Live memory can't exceed the address space, so no real sequence of charges and releases
    // gets near i64 overflow. Capping each size at ADDRESS_SPACE / MAX_OPS keeps every running
    // total within that.
    const ADDRESS_SPACE: usize = 1 << 48;
    const MAX_OPS: usize = 256;
    const MAX_SIZE: usize = ADDRESS_SPACE / MAX_OPS;

    // ---------- operations and generators ----------

    #[derive(Debug, Clone)]
    enum Op {
        Charge(usize),
        Release(usize),
        Resize {
            old: usize,
            new: usize,
        },
        Enter {
            soft: usize,
            hard: Option<usize>,
        },
        /// Does nothing at the root.
        Exit,
        Check,
        PanicInScope {
            soft: usize,
            hard: Option<usize>,
            inner: usize,
        },
    }

    fn size() -> impl Strategy<Value = usize> + Clone {
        prop_oneof![8 => 0usize..4096, 1 => 0usize..(1 << 32), 1 => 0usize..=MAX_SIZE]
    }

    fn limit() -> impl Strategy<Value = usize> + Clone {
        prop_oneof![4 => 0usize..(1 << 20), 1 => 0usize..ADDRESS_SPACE, 1 => Just(usize::MAX)]
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => size().prop_map(Op::Charge),
            4 => size().prop_map(Op::Release),
            1 => (size(), size()).prop_map(|(old, new)| Op::Resize { old, new }),
            1 => (limit(), proptest::option::of(limit()))
                .prop_map(|(soft, hard)| Op::Enter { soft, hard }),
            1 => Just(Op::Exit),
            2 => Just(Op::Check),
            1 => (limit(), proptest::option::of(limit()), size())
                .prop_map(|(soft, hard, inner)| Op::PanicInScope { soft, hard, inner }),
        ]
    }

    // ---------- observed state and reference model ----------

    #[derive(Clone, Copy, Debug)]
    struct Snapshot {
        soft: usize,
        hard: usize,
        used: i64,
        peak: usize,
    }

    fn snap(b: &Budget) -> Snapshot {
        Snapshot {
            soft: b.soft_budget.get(),
            hard: b.hard_budget.get(),
            used: b.scope_used.get(),
            peak: b.peak.get(),
        }
    }

    #[derive(Debug)]
    struct Frame {
        used: i128,
        peak: i128,
        exceeded: bool,
        /// The enclosing scope's state at enter; None at the root.
        parent: Option<Snapshot>,
    }

    impl Frame {
        fn new(parent: Option<Snapshot>) -> Self {
            Self {
                used: 0,
                peak: 0,
                exceeded: false,
                parent,
            }
        }

        fn step(&mut self, delta: i128) {
            self.used += delta;
            self.peak = self.peak.max(self.used);
        }

        fn parent(&self) -> Snapshot {
            self.parent
                .expect("only scopes that were entered are exited")
        }
    }

    struct Model {
        frames: Vec<Frame>,
    }

    impl Model {
        fn top_mut(&mut self) -> &mut Frame {
            self.frames.last_mut().unwrap()
        }

        /// Advances the model past `op`. Returns the frame `op` closed, if any.
        fn update(
            &mut self,
            op: &Op,
            before: Snapshot,
            after: Snapshot,
            checked: Option<bool>,
        ) -> Option<Frame> {
            match *op {
                Op::Charge(n) => self.top_mut().step(n as i128),
                Op::Release(n) => self.top_mut().step(-(n as i128)),
                Op::Resize { old, new } => self.top_mut().step(new as i128 - old as i128),
                Op::Check => self.top_mut().exceeded |= checked == Some(true),
                Op::Enter { .. } => self.frames.push(Frame::new(Some(before))),
                Op::Exit if self.frames.len() > 1 => {
                    let child = self.frames.pop().unwrap();
                    let parent = self.top_mut();
                    parent.used += child.used;
                    // The folded peak is bounded by S4 and S6, not modeled. Take the real value.
                    parent.peak = after.peak as i128;
                    return Some(child);
                }
                Op::Exit => {}
                Op::PanicInScope { inner, .. } => {
                    let top = self.top_mut();
                    top.used += inner as i128;
                    top.peak = after.peak as i128;
                }
            }
            None
        }
    }

    // ---------- running the operations ----------

    /// Applies `op` and asserts nothing. Returns whether it panicked and what `exceeded()`
    /// returned.
    fn apply(
        b: &Budget,
        flat: &Budget,
        saved: &mut Vec<SavedScope>,
        op: &Op,
    ) -> (bool, Option<bool>) {
        let mut checked = None;
        let result = catch_unwind(AssertUnwindSafe(|| match *op {
            Op::Charge(n) => {
                b.charge(n);
                flat.charge(n);
            }
            Op::Release(n) => {
                b.release(n);
                flat.release(n);
            }
            Op::Resize { old, new } => {
                b.resize(old, new);
                flat.resize(old, new);
            }
            Op::Check => checked = Some(b.exceeded()),
            Op::Enter { soft, hard } => saved.push(b.enter(soft, hard)),
            Op::Exit => {
                if let Some(s) = saved.pop() {
                    b.exit(s);
                }
            }
            Op::PanicInScope { soft, hard, inner } => {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let _scope = BudgetScope::enter(b, soft, hard);
                    b.charge(inner);
                    panic!("unwinding out of a budget scope");
                }));
                flat.charge(inner);
            }
        }));
        (result.is_err(), checked)
    }

    fn step(b: &Budget, flat: &Budget, saved: &mut Vec<SavedScope>, model: &mut Model, op: &Op) {
        let before = snap(b);
        let (panicked, checked) = apply(b, flat, saved, op);
        let after = snap(b);
        let exited = model.update(op, before, after, checked);
        check_invariants(&Step {
            op,
            before,
            after,
            flat: snap(flat),
            panicked,
            checked,
            model,
            exited,
        });
    }

    fn run(ops: &[Op]) {
        let b = Budget::new();
        // The same charges and releases, never nested.
        let flat = Budget::new();
        let mut saved = Vec::new();
        let mut model = Model {
            frames: vec![Frame::new(None)],
        };
        for op in ops {
            step(&b, &flat, &mut saved, &mut model, op);
        }
        while !saved.is_empty() {
            step(&b, &flat, &mut saved, &mut model, &Op::Exit);
        }
    }

    proptest! {
        #[test]
        fn budget_properties(ops in prop::collection::vec(op(), 0..MAX_OPS)) {
            run(&ops);
        }
    }

    // ---------- properties ----------

    struct Step<'a> {
        op: &'a Op,
        before: Snapshot,
        after: Snapshot,
        flat: Snapshot,
        panicked: bool,
        checked: Option<bool>,
        model: &'a Model,
        exited: Option<Frame>,
    }

    impl Step<'_> {
        fn top(&self) -> &Frame {
            self.model.frames.last().unwrap()
        }

        fn at_root(&self) -> bool {
            self.model.frames.len() == 1
        }
    }

    fn check_invariants(s: &Step) {
        charge_and_release_never_panic(s); // B1
        exceeded_panics_only_over_hard(s); // B2
        hard_at_least_soft(s); // B3
        used_matches_model(s); // B4
        peak_matches_model(s); // B5
        exceeded_matches_limits(s); // B6
        exceeded_is_sticky(s); // B7
        resize_is_charge_or_release(s); // B8
        enter_and_exit_never_panic(s); // S1
        exit_restores_limits(s); // S2
        exit_conserves_usage(s); // S3
        nesting_never_under_reports(s); // S4
        child_capped_by_parent(s); // S5
        child_within_limit_keeps_parent_within(s); // S6
        unwind_restores_scope(s); // S7
        balanced_child_leaves_parent_used(s); // S8
    }

    /// B1: charge, release and resize never panic.
    fn charge_and_release_never_panic(s: &Step) {
        if matches!(s.op, Op::Charge(_) | Op::Release(_) | Op::Resize { .. }) {
            assert!(!s.panicked, "{:?} panicked", s.op);
        }
    }

    /// B2: `exceeded()` panics exactly when the peak is over the hard limit, and only in debug
    /// builds.
    fn exceeded_panics_only_over_hard(s: &Step) {
        if let Op::Check = s.op {
            let expected = cfg!(debug_assertions) && s.before.peak > s.before.hard;
            assert_eq!(s.panicked, expected);
        }
    }

    /// B3: the hard limit is never below the soft limit.
    fn hard_at_least_soft(s: &Step) {
        assert!(s.after.soft <= s.after.hard, "{:?}", s.after);
    }

    /// B4: `scope_used` is exactly total charged minus total released in this scope.
    fn used_matches_model(s: &Step) {
        assert_eq!(s.after.used as i128, s.top().used);
    }

    /// B5: `peak` is the highest running total so far, never below 0 and never below what's in
    /// use.
    fn peak_matches_model(s: &Step) {
        assert_eq!(s.after.peak as i128, s.top().peak);
        assert!(s.after.peak as i128 >= s.top().used.max(0));
    }

    /// B6: `exceeded()` returns exactly peak > soft.
    fn exceeded_matches_limits(s: &Step) {
        if let Some(exceeded) = s.checked {
            assert_eq!(exceeded, s.after.peak > s.after.soft);
        }
    }

    /// B7: once a scope has reported exceeded, it stays exceeded.
    fn exceeded_is_sticky(s: &Step) {
        if s.top().exceeded {
            assert!(s.after.peak > s.after.soft);
        }
    }

    /// B8: resizing from `old` to `new` is a charge of new - old, or a release of old - new.
    fn resize_is_charge_or_release(s: &Step) {
        if let Op::Resize { old, new } = *s.op {
            let delta = new as i128 - old as i128;
            assert_eq!(s.after.used as i128, s.before.used as i128 + delta);
            assert_eq!(
                s.after.peak as i128,
                (s.before.peak as i128).max(s.after.used as i128)
            );
        }
    }

    /// S1: entering and leaving scopes never panics, including when unwinding.
    fn enter_and_exit_never_panic(s: &Step) {
        if matches!(s.op, Op::Enter { .. } | Op::Exit | Op::PanicInScope { .. }) {
            assert!(!s.panicked, "{:?} panicked", s.op);
        }
    }

    /// S2: leaving a scope restores the enclosing scope's limits exactly.
    fn exit_restores_limits(s: &Step) {
        if let Some(child) = &s.exited {
            let p = child.parent();
            assert_eq!((s.after.soft, s.after.hard), (p.soft, p.hard));
        }
    }

    /// S3: leaving a scope folds the child's net usage into the parent, so at the root, usage
    /// matches the budget that never nested.
    fn exit_conserves_usage(s: &Step) {
        if let Some(child) = &s.exited {
            assert_eq!(
                s.after.used as i128,
                child.parent().used as i128 + child.used
            );
        }
        if s.at_root() {
            assert_eq!(s.after.used, s.flat.used);
        }
    }

    /// S4: at the root, the nested peak is never below the peak of the same operations run
    /// without nesting.
    fn nesting_never_under_reports(s: &Step) {
        if s.at_root() {
            assert!(
                s.after.peak >= s.flat.peak,
                "nested {} < flat {}",
                s.after.peak,
                s.flat.peak
            );
        }
    }

    /// S5: a child's limits are capped by its request and by what's left in the parent.
    fn child_capped_by_parent(s: &Step) {
        if let Op::Enter { soft, hard } = *s.op {
            let in_use = s.before.used.max(0) as usize;
            assert!(s.after.soft <= soft.min(s.before.soft.saturating_sub(in_use)));
            assert!(s.after.hard <= hard.unwrap_or(usize::MAX).max(soft));
            assert!(s.after.hard <= s.before.hard.saturating_sub(in_use));
        }
    }

    /// S6: a child that stayed within its hard limit leaves a parent that was within its own
    /// still within it.
    fn child_within_limit_keeps_parent_within(s: &Step) {
        if let Some(child) = &s.exited {
            let p = child.parent();
            let child_within = s.before.peak <= s.before.hard;
            let parent_within = p.peak <= p.hard && p.used.max(0) as usize <= p.hard;
            if child_within && parent_within {
                assert!(s.after.peak <= p.hard);
            }
        }
    }

    /// S7: a panic out of a scope restores limits and conserves usage, as a normal exit does.
    fn unwind_restores_scope(s: &Step) {
        if let Op::PanicInScope { inner, .. } = *s.op {
            assert_eq!((s.after.soft, s.after.hard), (s.before.soft, s.before.hard));
            assert_eq!(s.after.used as i128, s.before.used as i128 + inner as i128);
        }
    }

    /// S8: a child whose charges and releases cancel out leaves the parent's usage unchanged.
    fn balanced_child_leaves_parent_used(s: &Step) {
        if let Some(child) = &s.exited
            && child.used == 0
        {
            assert_eq!(s.after.used, child.parent().used);
        }
    }
}
