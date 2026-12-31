#![cfg_attr(verus_keep_ghost, feature(proc_macro_hygiene))]
//! Each half-open range must precede *all* later ranges. A single forward
//! pass is sufficient, even when discovery handed us unsorted input.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_spec(ok =>
    ensures ok == (
        (forall |i: int| 0 <= i < spans.len() ==>
            (#[trigger] spans[i]).0 < spans[i].1 <= length)
        && (forall |i: int, j: int| 0 <= i < j < spans.len() ==>
            (#[trigger] spans[i]).1 <= (#[trigger] spans[j]).0)
    )
))]
pub(crate) fn ordered(spans: &[(u64, u64)], length: u64) -> bool {
    let mut i = 0;
    let mut upper = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            i <= spans.len(),
            i == 0 ==> upper == 0,
            i > 0 ==> upper == spans[i - 1].1,
            forall |j: int| 0 <= j < i ==> (#[trigger] spans[j]).0 < spans[j].1 <= length,
            forall |j: int| 0 <= j < i ==> (#[trigger] spans[j]).1 <= upper,
            forall |j: int, k: int| 0 <= j < k < i ==> (#[trigger] spans[j]).1 <= (#[trigger] spans[k]).0,
        decreases spans.len() - i,
    ))]
    while i < spans.len() {
        let (start, end) = spans[i];
        if start < upper || start >= end || end > length {
            return false;
        }
        upper = end;
        i += 1;
    }
    true
}

/// Reject overflow before constructing the exclusive endpoint.
#[cfg_attr(verus_keep_ghost, verus_spec(end =>
    ensures
        end.is_some() == (start as int + size <= u64::MAX),
        end matches Some(value) ==> value as int == start as int + size,
))]
pub(crate) fn endpoint(start: u64, size: u64) -> Option<u64> {
    start.checked_add(size)
}
