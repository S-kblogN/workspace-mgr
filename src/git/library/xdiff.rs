//! The line diff of Git's `xdiff` as `git diff --check` runs it: Myers'
//! algorithm with xdiff's own heuristics (`xdiffi.c` and `xprepare.c`),
//! and the groups of changed lines slid as `xdl_change_compact` slides
//! them without the indent heuristic, which `--check` does not ask for.
//! Lines are compared byte for byte, line feed included.

use std::collections::HashMap;

const MAX_COST_MIN: i64 = 256;
const HEUR_MIN_COST: i64 = 256;
const SNAKE_CNT: i64 = 20;
const K_HEUR: i64 = 4;
const MAX_EQLIMIT: i64 = 1024;
const SIMSCAN_WINDOW: i64 = 100;
const KPDIS_RUN: i64 = 4;
const LINE_MAX: i64 = i64::MAX;

/// The largest file `xdiff` compares.
pub(super) const LARGEST: usize = 1024 * 1024 * 1023;

/// The lines of `data`, each with its line feed; the last may have none.
pub(super) fn records(data: &[u8]) -> Vec<&[u8]> {
    let mut records = Vec::new();
    let mut start = 0;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(data.len(), |at| start + at + 1);
        records.push(&data[start..end]);
        start = end;
    }
    records
}

/// `xdl_bogosqrt`.
fn bogosqrt(mut n: i64) -> i64 {
    let mut root = 1;
    while n > 0 {
        root <<= 1;
        n >>= 2;
    }
    root
}

/// One side of the comparison.
struct Side {
    /// The class of each line: equal lines have equal classes.
    class: Vec<usize>,
    /// Whether each line changed, with a line that did not change before
    /// the first and after the last: index `i + 1` is line `i`.
    changed: Vec<bool>,
    /// The lines left to compare after the cleanup, and their classes.
    index: Vec<usize>,
    classes: Vec<usize>,
    start: i64,
    end: i64,
}

impl Side {
    fn new(class: Vec<usize>) -> Self {
        let lines = class.len();
        Side {
            class,
            changed: vec![false; lines + 2],
            index: Vec::new(),
            classes: Vec::new(),
            start: 0,
            end: lines as i64 - 1,
        }
    }

    fn lines(&self) -> i64 {
        self.class.len() as i64
    }

    fn is_changed(&self, line: i64) -> bool {
        self.changed[(line + 1) as usize]
    }

    fn set_changed(&mut self, line: i64, changed: bool) {
        self.changed[(line + 1) as usize] = changed;
    }
}

/// `xdl_clean_mmatch`.
fn clean_mmatch(discard: &[u8], i: i64, mut start: i64, mut end: i64) -> bool {
    if i - start > SIMSCAN_WINDOW {
        start = i - SIMSCAN_WINDOW;
    }
    if end - i > SIMSCAN_WINDOW {
        end = i + SIMSCAN_WINDOW;
    }
    let (mut none_before, mut many_before) = (0, 1);
    let mut r = 1;
    while i - r >= start {
        match discard[(i - r) as usize] {
            0 => none_before += 1,
            2 => many_before += 1,
            _ => break,
        }
        r += 1;
    }
    if none_before == 0 {
        return false;
    }
    let (mut none_after, mut many_after) = (0, 1);
    let mut r = 1;
    while i + r <= end {
        match discard[(i + r) as usize] {
            0 => none_after += 1,
            2 => many_after += 1,
            _ => break,
        }
        r += 1;
    }
    if none_after == 0 {
        return false;
    }
    let none = none_after + none_before;
    let many = many_after + many_before;
    many * KPDIS_RUN < many + none
}

/// `xdl_cleanup_records` for `side`, whose lines occur `other` times each
/// in the other file by class.
fn clean_up(side: &mut Side, other: &[i64]) {
    let lines = side.lines();
    let limit = bogosqrt(lines).min(MAX_EQLIMIT);
    let mut discard = vec![0u8; side.class.len() + 1];
    for line in side.start..=side.end {
        let matches = other[side.class[line as usize]];
        discard[line as usize] = match matches {
            0 => 0,
            n if n >= limit => 2,
            _ => 1,
        };
    }
    for line in side.start..=side.end {
        let kept = match discard[line as usize] {
            1 => true,
            2 => !clean_mmatch(&discard, line, side.start, side.end),
            _ => false,
        };
        if kept {
            side.index.push(line as usize);
            side.classes.push(side.class[line as usize]);
        } else {
            side.set_changed(line, true);
        }
    }
}

struct Split {
    i1: i64,
    i2: i64,
    min_lo: bool,
    min_hi: bool,
}

/// The diagonals of the forward and the backward search, shared by all
/// the boxes as `xdiff` shares them.
struct Diagonals {
    forward: Vec<i64>,
    backward: Vec<i64>,
    offset: i64,
    most_cost: i64,
}

impl Diagonals {
    fn at(&self, diagonal: i64) -> usize {
        (diagonal + self.offset) as usize
    }
}

/// `xdl_split`.
#[allow(clippy::too_many_arguments)]
fn split(
    ha1: &[usize],
    off1: i64,
    lim1: i64,
    ha2: &[usize],
    off2: i64,
    lim2: i64,
    kv: &mut Diagonals,
    need_min: bool,
) -> Split {
    let dmin = off1 - lim2;
    let dmax = lim1 - off2;
    let fmid = off1 - off2;
    let bmid = lim1 - lim2;
    let odd = (fmid - bmid) & 1 != 0;
    let (mut fmin, mut fmax) = (fmid, fmid);
    let (mut bmin, mut bmax) = (bmid, bmid);
    let at = kv.at(fmid);
    kv.forward[at] = off1;
    let at = kv.at(bmid);
    kv.backward[at] = lim1;
    let same = |i1: i64, i2: i64| ha1[i1 as usize] == ha2[i2 as usize];
    let mut ec: i64 = 1;
    loop {
        let mut got_snake = false;
        if fmin > dmin {
            fmin -= 1;
            let at = kv.at(fmin - 1);
            kv.forward[at] = -1;
        } else {
            fmin += 1;
        }
        if fmax < dmax {
            fmax += 1;
            let at = kv.at(fmax + 1);
            kv.forward[at] = -1;
        } else {
            fmax -= 1;
        }
        let mut d = fmax;
        while d >= fmin {
            let (below, above) = (kv.forward[kv.at(d - 1)], kv.forward[kv.at(d + 1)]);
            let mut i1 = if below >= above { below + 1 } else { above };
            let previous = i1;
            let mut i2 = i1 - d;
            while i1 < lim1 && i2 < lim2 && same(i1, i2) {
                i1 += 1;
                i2 += 1;
            }
            if i1 - previous > SNAKE_CNT {
                got_snake = true;
            }
            let at = kv.at(d);
            kv.forward[at] = i1;
            if odd && bmin <= d && d <= bmax && kv.backward[kv.at(d)] <= i1 {
                return Split {
                    i1,
                    i2,
                    min_lo: true,
                    min_hi: true,
                };
            }
            d -= 2;
        }
        if bmin > dmin {
            bmin -= 1;
            let at = kv.at(bmin - 1);
            kv.backward[at] = LINE_MAX;
        } else {
            bmin += 1;
        }
        if bmax < dmax {
            bmax += 1;
            let at = kv.at(bmax + 1);
            kv.backward[at] = LINE_MAX;
        } else {
            bmax -= 1;
        }
        let mut d = bmax;
        while d >= bmin {
            let (below, above) = (kv.backward[kv.at(d - 1)], kv.backward[kv.at(d + 1)]);
            let mut i1 = if below < above { below } else { above - 1 };
            let previous = i1;
            let mut i2 = i1 - d;
            while i1 > off1 && i2 > off2 && same(i1 - 1, i2 - 1) {
                i1 -= 1;
                i2 -= 1;
            }
            if previous - i1 > SNAKE_CNT {
                got_snake = true;
            }
            let at = kv.at(d);
            kv.backward[at] = i1;
            if !odd && fmin <= d && d <= fmax && i1 <= kv.forward[kv.at(d)] {
                return Split {
                    i1,
                    i2,
                    min_lo: true,
                    min_hi: true,
                };
            }
            d -= 2;
        }
        if need_min {
            ec += 1;
            continue;
        }
        if got_snake && ec > HEUR_MIN_COST {
            let mut best = 0;
            let mut found = (0, 0);
            let mut d = fmax;
            while d >= fmin {
                let dd = if d > fmid { d - fmid } else { fmid - d };
                let i1 = kv.forward[kv.at(d)];
                let i2 = i1 - d;
                let v = (i1 - off1) + (i2 - off2) - dd;
                if v > K_HEUR * ec
                    && v > best
                    && off1 + SNAKE_CNT <= i1
                    && i1 < lim1
                    && off2 + SNAKE_CNT <= i2
                    && i2 < lim2
                {
                    let mut k = 1;
                    while same(i1 - k, i2 - k) {
                        if k == SNAKE_CNT {
                            best = v;
                            found = (i1, i2);
                            break;
                        }
                        k += 1;
                    }
                }
                d -= 2;
            }
            if best > 0 {
                return Split {
                    i1: found.0,
                    i2: found.1,
                    min_lo: true,
                    min_hi: false,
                };
            }
            let mut best = 0;
            let mut d = bmax;
            while d >= bmin {
                let dd = if d > bmid { d - bmid } else { bmid - d };
                let i1 = kv.backward[kv.at(d)];
                let i2 = i1 - d;
                let v = (lim1 - i1) + (lim2 - i2) - dd;
                if v > K_HEUR * ec
                    && v > best
                    && off1 < i1
                    && i1 <= lim1 - SNAKE_CNT
                    && off2 < i2
                    && i2 <= lim2 - SNAKE_CNT
                {
                    let mut k = 0;
                    while same(i1 + k, i2 + k) {
                        if k == SNAKE_CNT - 1 {
                            best = v;
                            found = (i1, i2);
                            break;
                        }
                        k += 1;
                    }
                }
                d -= 2;
            }
            if best > 0 {
                return Split {
                    i1: found.0,
                    i2: found.1,
                    min_lo: false,
                    min_hi: true,
                };
            }
        }
        if ec >= kv.most_cost {
            let (mut fbest, mut fbest1) = (-1, -1);
            let mut d = fmax;
            while d >= fmin {
                let mut i1 = kv.forward[kv.at(d)].min(lim1);
                let mut i2 = i1 - d;
                if lim2 < i2 {
                    i1 = lim2 + d;
                    i2 = lim2;
                }
                if fbest < i1 + i2 {
                    fbest = i1 + i2;
                    fbest1 = i1;
                }
                d -= 2;
            }
            let (mut bbest, mut bbest1) = (LINE_MAX, LINE_MAX);
            let mut d = bmax;
            while d >= bmin {
                let mut i1 = off1.max(kv.backward[kv.at(d)]);
                let mut i2 = i1 - d;
                if i2 < off2 {
                    i1 = off2 + d;
                    i2 = off2;
                }
                if i1 + i2 < bbest {
                    bbest = i1 + i2;
                    bbest1 = i1;
                }
                d -= 2;
            }
            return if (lim1 + lim2) - bbest < fbest - (off1 + off2) {
                Split {
                    i1: fbest1,
                    i2: fbest - fbest1,
                    min_lo: true,
                    min_hi: false,
                }
            } else {
                Split {
                    i1: bbest1,
                    i2: bbest - bbest1,
                    min_lo: false,
                    min_hi: true,
                }
            };
        }
        ec += 1;
    }
}

/// `xdl_recs_cmp`, the boxes taken in the order of its recursion.
fn compare(one: &mut Side, two: &mut Side, kv: &mut Diagonals) {
    let mut boxes = vec![(0, one.index.len() as i64, 0, two.index.len() as i64, false)];
    while let Some((mut off1, mut lim1, mut off2, mut lim2, need_min)) = boxes.pop() {
        let (ha1, ha2) = (&one.classes, &two.classes);
        while off1 < lim1 && off2 < lim2 && ha1[off1 as usize] == ha2[off2 as usize] {
            off1 += 1;
            off2 += 1;
        }
        while off1 < lim1 && off2 < lim2 && ha1[(lim1 - 1) as usize] == ha2[(lim2 - 1) as usize] {
            lim1 -= 1;
            lim2 -= 1;
        }
        if off1 == lim1 {
            for at in off2..lim2 {
                let line = two.index[at as usize] as i64;
                two.set_changed(line, true);
            }
        } else if off2 == lim2 {
            for at in off1..lim1 {
                let line = one.index[at as usize] as i64;
                one.set_changed(line, true);
            }
        } else {
            let found = split(ha1, off1, lim1, ha2, off2, lim2, kv, need_min);
            boxes.push((found.i1, lim1, found.i2, lim2, found.min_hi));
            boxes.push((off1, found.i1, off2, found.i2, found.min_lo));
        }
    }
}

/// A group of changed lines, or the place of an empty one.
#[derive(Clone, Copy)]
struct Group {
    start: i64,
    end: i64,
}

impl Side {
    fn first_group(&self) -> Group {
        let mut group = Group { start: 0, end: 0 };
        while self.is_changed(group.end) {
            group.end += 1;
        }
        group
    }

    fn next_group(&self, group: &mut Group) -> bool {
        if group.end == self.lines() {
            return false;
        }
        group.start = group.end + 1;
        group.end = group.start;
        while self.is_changed(group.end) {
            group.end += 1;
        }
        true
    }

    fn previous_group(&self, group: &mut Group) -> bool {
        if group.start == 0 {
            return false;
        }
        group.end = group.start - 1;
        group.start = group.end;
        while self.is_changed(group.start - 1) {
            group.start -= 1;
        }
        true
    }

    fn slide_down(&mut self, group: &mut Group) -> bool {
        if group.end < self.lines()
            && self.class[group.start as usize] == self.class[group.end as usize]
        {
            self.set_changed(group.start, false);
            group.start += 1;
            self.set_changed(group.end, true);
            group.end += 1;
            while self.is_changed(group.end) {
                group.end += 1;
            }
            true
        } else {
            false
        }
    }

    fn slide_up(&mut self, group: &mut Group) -> bool {
        if group.start > 0
            && self.class[(group.start - 1) as usize] == self.class[(group.end - 1) as usize]
        {
            group.start -= 1;
            self.set_changed(group.start, true);
            group.end -= 1;
            self.set_changed(group.end, false);
            while self.is_changed(group.start - 1) {
                group.start -= 1;
            }
            true
        } else {
            false
        }
    }
}

/// `xdl_change_compact` of `side` against `other`, without the indent
/// heuristic.
fn compact(side: &mut Side, other: &Side) {
    let mut group = side.first_group();
    let mut matching = other.first_group();
    loop {
        if group.end != group.start {
            let mut earliest_end;
            let mut end_matching_other;
            loop {
                let size = group.end - group.start;
                end_matching_other = -1;
                while side.slide_up(&mut group) {
                    other.previous_group(&mut matching);
                }
                earliest_end = group.end;
                if matching.end > matching.start {
                    end_matching_other = group.end;
                }
                while side.slide_down(&mut group) {
                    other.next_group(&mut matching);
                    if matching.end > matching.start {
                        end_matching_other = group.end;
                    }
                }
                if size == group.end - group.start {
                    break;
                }
            }
            if group.end != earliest_end && end_matching_other != -1 {
                while matching.end == matching.start {
                    side.slide_up(&mut group);
                    other.previous_group(&mut matching);
                }
            }
        }
        if !side.next_group(&mut group) {
            break;
        }
        other.next_group(&mut matching);
    }
}

/// Which lines of `new` a change from `old` adds, as `git diff` finds
/// them with the options of `--check`.
pub(super) fn added_lines<'a>(old: &'a [u8], new: &'a [u8]) -> Vec<bool> {
    let (old, new) = (records(old), records(new));
    let mut classes: HashMap<&'a [u8], usize> = HashMap::new();
    let mut counts: Vec<[i64; 2]> = Vec::new();
    let mut classified = |lines: &[&'a [u8]], file: usize| -> Vec<usize> {
        let mut found = Vec::with_capacity(lines.len());
        for line in lines {
            let next = classes.len();
            let class = *classes.entry(line).or_insert(next);
            if class == counts.len() {
                counts.push([0, 0]);
            }
            counts[class][file] += 1;
            found.push(class);
        }
        found
    };
    let class1 = classified(&old, 0);
    let class2 = classified(&new, 1);
    let (in1, in2): (Vec<i64>, Vec<i64>) = counts.iter().map(|count| (count[0], count[1])).unzip();
    let mut one = Side::new(class1);
    let mut two = Side::new(class2);
    // `xdl_trim_ends`.
    let limit = one.lines().min(two.lines());
    let mut head = 0;
    while head < limit && one.class[head as usize] == two.class[head as usize] {
        head += 1;
    }
    one.start = head;
    two.start = head;
    let mut tail = 0;
    while tail < limit - head
        && one.class[(one.lines() - 1 - tail) as usize]
            == two.class[(two.lines() - 1 - tail) as usize]
    {
        tail += 1;
    }
    one.end = one.lines() - tail - 1;
    two.end = two.lines() - tail - 1;
    clean_up(&mut one, &in2);
    clean_up(&mut two, &in1);
    let diagonals = one.index.len() as i64 + two.index.len() as i64 + 3;
    let mut kv = Diagonals {
        forward: vec![0; diagonals as usize + 1],
        backward: vec![0; diagonals as usize + 1],
        offset: two.index.len() as i64 + 1,
        most_cost: bogosqrt(diagonals).max(MAX_COST_MIN),
    };
    compare(&mut one, &mut two, &mut kv);
    compact(&mut one, &two);
    compact(&mut two, &one);
    two.changed[1..two.changed.len() - 1].to_vec()
}
