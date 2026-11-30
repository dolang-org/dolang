//! Slice sorts compiled once, for every element type.
//!
//! Each element type, and each closure passed to [`slice::sort_by`] or
//! [`slice::sort_by_key`], instantiates the whole sort again. These sort a
//! permutation of indices through a `dyn` comparison instead, then apply it to
//! the slice, so the sort itself is compiled once.
//!
//! Every sort here is stable: indices that compare equal are ordered by
//! themselves. The unstable forms are spelled out to say that the caller
//! doesn't need it.

use std::cmp::Ordering;

/// Slices at most this long sort their indices on the stack
const INLINE: usize = 64;

/// Sorts of a slice through a `dyn` comparison
pub trait SortDyn<T> {
    /// [`slice::sort_by`], compiled once
    fn sort_by_dyn(&mut self, compare: &mut dyn FnMut(&T, &T) -> Ordering);

    /// [`slice::sort_unstable_by`], compiled once
    fn sort_unstable_by_dyn(&mut self, compare: &mut dyn FnMut(&T, &T) -> Ordering) {
        self.sort_by_dyn(compare);
    }

    /// [`slice::sort_by_key`], compiled once
    fn sort_by_key_dyn<K: Ord>(&mut self, key: &mut dyn FnMut(&T) -> K) {
        self.sort_by_dyn(&mut |a, b| key(a).cmp(&key(b)));
    }

    /// [`slice::sort_unstable_by_key`], compiled once
    fn sort_unstable_by_key_dyn<K: Ord>(&mut self, key: &mut dyn FnMut(&T) -> K) {
        self.sort_by_key_dyn(key);
    }

    /// [`slice::sort`], compiled once
    fn sort_dyn(&mut self)
    where
        T: Ord,
    {
        self.sort_by_dyn(&mut T::cmp);
    }

    /// [`slice::sort_unstable`], compiled once
    fn sort_unstable_dyn(&mut self)
    where
        T: Ord,
    {
        self.sort_dyn();
    }
}

impl<T> SortDyn<T> for [T] {
    fn sort_by_dyn(&mut self, compare: &mut dyn FnMut(&T, &T) -> Ordering) {
        let len = self.len();
        if len < 2 {
            return;
        }
        let mut inline = [0u32; INLINE];
        let mut heap = Vec::new();
        let permutation = if len <= INLINE {
            &mut inline[..len]
        } else {
            heap.resize(len, 0);
            &mut heap[..]
        };
        sort_indices(permutation, &mut |a, b| compare(&self[a], &self[b]));
        permute(self, permutation);
    }
}

/// Fill `permutation` with the indices of its length, in the order `compare`
/// puts them, which is stable
fn sort_indices(permutation: &mut [u32], compare: &mut dyn FnMut(usize, usize) -> Ordering) {
    let len = u32::try_from(permutation.len()).expect("slice too long to sort");
    for (slot, index) in permutation.iter_mut().zip(0..len) {
        *slot = index;
    }
    permutation.sort_unstable_by(|&a, &b| compare(a as usize, b as usize).then(a.cmp(&b)));
}

/// Move the element at `permutation[i]` to `i`, for each `i`, leaving
/// `permutation` the identity
fn permute<T>(slice: &mut [T], permutation: &mut [u32]) {
    for start in 0..slice.len() {
        // Follow the cycle through `start`: each step moves the element that
        // belongs at `current` there, carrying the one it displaces onward
        let mut current = start;
        loop {
            let next = permutation[current] as usize;
            permutation[current] = current as u32;
            if next == start {
                break;
            }
            slice.swap(current, next);
            current = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_by_key() {
        let mut items = [(2, 'a'), (1, 'b'), (2, 'c'), (1, 'd')];
        items.sort_by_key_dyn(&mut |&(key, _)| key);
        assert_eq!(items, [(1, 'b'), (1, 'd'), (2, 'a'), (2, 'c')]);
    }

    #[test]
    fn unstable_by() {
        let mut items = [3, 1, 2];
        items.sort_unstable_by_dyn(&mut |a, b| b.cmp(a));
        assert_eq!(items, [3, 2, 1]);
    }

    #[test]
    fn matches_std_on_and_past_the_inline_length() {
        for len in [0, 1, 2, 7, INLINE - 1, INLINE, INLINE + 1, 1000] {
            // A deterministic scramble with many equal keys
            let items: Vec<(u32, usize)> = (0..len)
                .map(|i| ((i as u32).wrapping_mul(2_654_435_761) % 17, i))
                .collect();
            let mut expected = items.clone();
            expected.sort_by_key(|&(key, _)| key);
            let mut actual = items;
            actual.sort_by_key_dyn(&mut |&(key, _)| key);
            assert_eq!(actual, expected, "length {len}");
        }
    }

    #[test]
    fn moves_owned_elements() {
        let mut items: Vec<String> = ["d", "b", "a", "c"].map(String::from).into();
        items.sort_dyn();
        assert_eq!(items, ["a", "b", "c", "d"]);
    }
}
