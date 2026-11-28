//! Byte-range arithmetic shared by the planners: lists of [`Extent`]s that are sorted by offset and
//! disjoint unless a function says otherwise.

use crate::fs::Extent;

/// `x` rounded up to a multiple of `to`.
pub(crate) fn round_up(x: u64, to: u64) -> u64 {
    x.div_ceil(to) * to
}

/// Sort `ranges` and merge overlapping and adjacent ones; empty ranges are dropped.
pub(crate) fn merge(mut ranges: Vec<Extent>) -> Vec<Extent> {
    ranges.retain(|e| e.len > 0);
    ranges.sort_unstable_by_key(|e| (e.offset, e.len));
    let mut out: Vec<Extent> = Vec::with_capacity(ranges.len());
    for e in ranges {
        match out.last_mut() {
            Some(last) if e.offset <= last.offset + last.len => {
                last.len = (e.offset + e.len).max(last.offset + last.len) - last.offset;
            }
            _ => out.push(e),
        }
    }
    out
}

/// `a` minus `b`; both sorted and disjoint.
pub(crate) fn subtract(a: &[Extent], b: &[Extent]) -> Vec<Extent> {
    let mut out = Vec::new();
    let mut j = 0;
    for e in a {
        let (mut start, end) = (e.offset, e.offset + e.len);
        while j < b.len() && b[j].offset + b[j].len <= start {
            j += 1;
        }
        let mut k = j;
        while k < b.len() && b[k].offset < end {
            if b[k].offset > start {
                out.push(Extent {
                    offset: start,
                    len: b[k].offset - start,
                });
            }
            start = start.max(b[k].offset + b[k].len);
            k += 1;
        }
        if start < end {
            out.push(Extent {
                offset: start,
                len: end - start,
            });
        }
    }
    out
}

/// True when `offset..offset + len` lies inside one extent of `sorted` (sorted and disjoint, as
/// [`merge`] returns them).
pub(crate) fn covers(sorted: &[Extent], offset: u64, len: u64) -> bool {
    let Some(end) = offset.checked_add(len) else {
        return false;
    };
    let i = sorted.partition_point(|e| e.offset + e.len <= offset);
    sorted
        .get(i)
        .is_some_and(|e| e.offset <= offset && end <= e.offset + e.len)
}

/// The gaps between `covered` (sorted and disjoint) within a device of `size` bytes.
pub(crate) fn complement(covered: &[Extent], size: u64) -> Vec<Extent> {
    let mut out = Vec::new();
    let mut pos = 0;
    for e in covered {
        if e.offset > pos {
            out.push(Extent {
                offset: pos,
                len: e.offset - pos,
            });
        }
        pos = pos.max(e.offset + e.len);
    }
    if pos < size {
        out.push(Extent {
            offset: pos,
            len: size - pos,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(list: &[(u64, u64)]) -> Vec<Extent> {
        list.iter().map(|&(offset, len)| Extent { offset, len }).collect()
    }

    #[test]
    fn extent_lists_combine() {
        let a = ex(&[(0, 100), (200, 100)]);
        let b = ex(&[(50, 200)]);
        assert_eq!(
            merge(ex(&[(200, 100), (0, 100), (100, 50)])),
            ex(&[(0, 150), (200, 100)])
        );
        assert_eq!(subtract(&a, &b), ex(&[(0, 50), (250, 50)]));
        assert_eq!(complement(&a, 400), ex(&[(100, 100), (300, 100)]));
        assert_eq!(round_up(4097, 4096), 8192);
        assert!(covers(&a, 0, 100) && covers(&a, 250, 50) && covers(&a, 99, 1));
        assert!(!covers(&a, 50, 200) && !covers(&a, 100, 1) && !covers(&a, 290, 20));
        assert!(!covers(&a, u64::MAX, 2) && !covers(&[], 0, 1));
    }
}
