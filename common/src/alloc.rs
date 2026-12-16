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
use std::marker::PhantomData;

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
/// enclosing scope (or on another thread) is freed in this one. Memory crossing threads shouldn't
/// happen in production contexts, but is quite common in tests.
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
        self.peak.update(|peak| peak.max(used as usize));
    }

    #[inline(always)]
    fn release(&self, size: usize) {
        self.scope_used.update(|used| used - size as i64);
    }
}

thread_local! {
    static THREAD_MEMORY_BUDGET: Budget = const { Budget::new() };
}

/// Guard for one nested budget scope, holding the enclosing scope's state by value.
///
/// Private so that scopes can only be made through [`with_budget`], which guarantees they end in
/// the reverse order they began. `!Send`, as it must be dropped on the thread that made it.
struct BudgetScope {
    parent_soft: usize,
    parent_hard: usize,
    parent_used: i64,
    parent_peak: usize,
    _not_send: PhantomData<*const ()>,
}

impl BudgetScope {
    fn enter(soft: usize, hard: Option<usize>) -> Self {
        let hard = hard.unwrap_or(soft * 3 / 2); // default to 1.5x
        THREAD_MEMORY_BUDGET.with(|b| {
            let scope = BudgetScope {
                parent_soft: b.soft_budget.get(),
                parent_hard: b.hard_budget.get(),
                parent_used: b.scope_used.get(),
                parent_peak: b.peak.get(),
                _not_send: PhantomData,
            };
            // The child's allocations sit on top of what the parent has in use, and the parent
            // can't allocate while the child is current, so the room left in the parent is fixed
            // for the child's lifetime.
            let parent_in_use = scope.parent_used.max(0) as usize;
            b.soft_budget
                .set(soft.min(scope.parent_soft.saturating_sub(parent_in_use)));
            b.hard_budget
                .set(hard.min(scope.parent_hard.saturating_sub(parent_in_use)));
            b.scope_used.set(0);
            b.peak.set(0);
            scope
        })
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because this type holds no postgres resources
impl Drop for BudgetScope {
    fn drop(&mut self) {
        THREAD_MEMORY_BUDGET.with(|b| {
            let child_used = b.scope_used.get();
            let child_peak = b.peak.get();
            b.soft_budget.set(self.parent_soft);
            b.hard_budget.set(self.parent_hard);
            // Whatever the child left allocated (or freed of the parent's) now belongs to the
            // parent.
            b.scope_used.set(self.parent_used + child_used);
            let parent_in_use = self.parent_used.max(0) as usize;
            b.peak.set(self.parent_peak.max(parent_in_use + child_peak));
        });
    }
}

/// Runs `f` under a memory budget scoped to this thread, nested inside any enclosing budget.
///
/// While `f` runs, [`memory_budget_has_been_exceeded`] and [`maybe_memory_budget_exceeded`] check
/// against this budget, which has been capped by what's available in the enclosing budget,
/// so that it won't be exceeded either. `hard` defaults to 1.5x `soft`. When `f` returns
/// (or unwinds), usage is folded back into the enclosing scope.
pub fn with_budget<R>(soft: usize, hard: Option<usize>, f: impl FnOnce() -> R) -> R {
    let _scope = BudgetScope::enter(soft, hard);
    f()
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
            if new_size > current_size {
                THREAD_MEMORY_BUDGET.with(|b| b.charge(new_size - current_size));
            } else {
                THREAD_MEMORY_BUDGET.with(|b| b.release(current_size - new_size));
            }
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
