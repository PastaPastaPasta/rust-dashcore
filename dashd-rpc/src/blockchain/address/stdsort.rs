//! A port of libstdc++'s `std::sort`, which dashd's Linux and Windows release builds (GCC builds)
//! use. macOS dashd builds with clang against libc++ (Core v24.0.3 `depends/hosts/darwin.mk:78-81`:
//! `darwin_CXX`, `-iwithsysroot/usr/include/c++/v1`), whose `std::sort` orders ties differently,
//! so this matches the Linux and Windows releases. The DIFF tests' recorded runs compare against
//! the Linux release; their one-height `getaddressutxos` cases hold only against a libstdc++
//! dashd, not the macOS release that setup-dashd installs on Darwin.

const THRESHOLD: usize = 16;

/// Sorts `v` with the less-than comparison `less` exactly as libstdc++'s `std::sort` does,
/// including the order it leaves equal elements in.
// libstdc++ 15: bits/stl_algo.h `__sort`
pub(super) fn std_sort<T>(v: &mut [T], mut less: impl FnMut(&T, &T) -> bool) {
    if v.is_empty() {
        return;
    }
    let depth_limit = (usize::BITS - 1 - v.len().leading_zeros()) * 2;
    introsort_loop(v, depth_limit, &mut less);
    final_insertion_sort(v, &mut less);
}

// libstdc++ 15: bits/stl_algo.h `__introsort_loop`
fn introsort_loop<T, F: FnMut(&T, &T) -> bool>(
    mut v: &mut [T],
    mut depth_limit: u32,
    less: &mut F,
) {
    while v.len() > THRESHOLD {
        if depth_limit == 0 {
            heap_sort(v, less);
            return;
        }
        depth_limit -= 1;
        let cut = unguarded_partition_pivot(v, less);
        let (left, right) = v.split_at_mut(cut);
        introsort_loop(right, depth_limit, less);
        v = left;
    }
}

// libstdc++ 15: bits/stl_algo.h `__unguarded_partition_pivot`, `__move_median_to_first`,
// `__unguarded_partition`
fn unguarded_partition_pivot<T, F: FnMut(&T, &T) -> bool>(v: &mut [T], less: &mut F) -> usize {
    let (a, b, c) = (1, v.len() / 2, v.len() - 1);
    let median = if less(&v[a], &v[b]) {
        if less(&v[b], &v[c]) {
            b
        } else if less(&v[a], &v[c]) {
            c
        } else {
            a
        }
    } else if less(&v[a], &v[c]) {
        a
    } else if less(&v[b], &v[c]) {
        c
    } else {
        b
    };
    v.swap(0, median);
    let (mut first, mut last) = (1, v.len());
    loop {
        while less(&v[first], &v[0]) {
            first += 1;
        }
        last -= 1;
        while less(&v[0], &v[last]) {
            last -= 1;
        }
        if first >= last {
            return first;
        }
        v.swap(first, last);
        first += 1;
    }
}

// libstdc++ 15: bits/stl_algo.h `__partial_sort` over the whole range, which is `__heap_select`
// (only `__make_heap` when the middle is the end) then `__sort_heap`; bits/stl_heap.h
fn heap_sort<T, F: FnMut(&T, &T) -> bool>(v: &mut [T], less: &mut F) {
    let len = v.len();
    if len >= 2 {
        let mut parent = (len - 2) / 2;
        loop {
            adjust_heap(v, parent, len, less);
            if parent == 0 {
                break;
            }
            parent -= 1;
        }
    }
    let mut last = len;
    while last > 1 {
        last -= 1;
        v.swap(0, last);
        adjust_heap(v, 0, last, less);
    }
}

// libstdc++ 15: bits/stl_heap.h `__adjust_heap`, `__push_heap`; the moved value stays in the
// hole, so each move into the hole is a swap with it.
fn adjust_heap<T, F: FnMut(&T, &T) -> bool>(
    v: &mut [T],
    mut hole: usize,
    len: usize,
    less: &mut F,
) {
    let top = hole;
    let mut second_child = hole;
    while second_child < (len - 1) / 2 {
        second_child = 2 * (second_child + 1);
        if less(&v[second_child], &v[second_child - 1]) {
            second_child -= 1;
        }
        v.swap(hole, second_child);
        hole = second_child;
    }
    if len & 1 == 0 && second_child == (len - 2) / 2 {
        second_child = 2 * (second_child + 1);
        v.swap(hole, second_child - 1);
        hole = second_child - 1;
    }
    while hole > top {
        let parent = (hole - 1) / 2;
        if !less(&v[parent], &v[hole]) {
            break;
        }
        v.swap(hole, parent);
        hole = parent;
    }
}

// libstdc++ 15: bits/stl_algo.h `__final_insertion_sort`, `__insertion_sort`,
// `__unguarded_insertion_sort`
fn final_insertion_sort<T, F: FnMut(&T, &T) -> bool>(v: &mut [T], less: &mut F) {
    let guarded = v.len().min(THRESHOLD);
    for i in 1..guarded {
        if less(&v[i], &v[0]) {
            v[..=i].rotate_right(1);
        } else {
            unguarded_linear_insert(v, i, less);
        }
    }
    for i in guarded..v.len() {
        unguarded_linear_insert(v, i, less);
    }
}

// libstdc++ 15: bits/stl_algo.h `__unguarded_linear_insert`
fn unguarded_linear_insert<T, F: FnMut(&T, &T) -> bool>(
    v: &mut [T],
    mut last: usize,
    less: &mut F,
) {
    while less(&v[last], &v[last - 1]) {
        v.swap(last, last - 1);
        last -= 1;
    }
}

#[cfg(test)]
mod tests;
