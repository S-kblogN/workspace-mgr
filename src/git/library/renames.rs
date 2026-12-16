//! Rename and copy detection of `git diff` (`diffcore-rename.c`), with the
//! similarity of two files that `diffcore-delta.c` estimates: exact
//! matches first, then files of the same name that are similar enough,
//! then the most similar pairs of all that are left.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::error::Result;

pub(super) const MAX_SCORE: i64 = 60000;
pub(super) const DEFAULT_SCORE: i64 = 30000;
const CANDIDATES: usize = 4;
const HASHBASE: u32 = 107927;

/// One side of a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Spec {
    pub(super) path: Vec<u8>,
    pub(super) mode: u32,
    pub(super) id: gix::ObjectId,
}

/// A change as `git diff` queues it: an addition has no `one`, a deletion
/// no `two`; an unresolved path has no `two` and the tree's entry as `one`
/// where the tree has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pair {
    /// The path the change is listed by: the new side's.
    pub(super) path: Vec<u8>,
    pub(super) one: Option<Spec>,
    pub(super) two: Option<Spec>,
    pub(super) unmerged: bool,
}

/// What the detection reads of the files.
pub(super) trait Contents {
    fn size(&mut self, spec: &Spec) -> Result<u64>;
    fn bytes(&mut self, spec: &Spec) -> Result<Vec<u8>>;
    /// Whether `git` takes the file for binary, which keeps a carriage
    /// return before a line feed in the count.
    fn is_binary(&mut self, spec: &Spec, bytes: &[u8]) -> Result<bool>;
}

pub(super) struct Settings {
    /// Copies as well as renames (`diff.renames=copies`).
    pub(super) copies: bool,
    /// `diff.renameLimit`: no more than this many sources times this
    /// many destinations are compared; none at all for zero or less.
    pub(super) limit: i64,
    pub(super) minimum: i64,
    /// How much of the way from `minimum` to an exact match two files of
    /// the same name have to be similar, in hundredths.
    pub(super) basename_factor: i64,
}

fn is_regular(mode: u32) -> bool {
    mode & 0o170000 == 0o100000
}

/// `basename_same`.
fn basename_same(one: &[u8], two: &[u8]) -> bool {
    let (mut a, mut b) = (one.len(), two.len());
    while a > 0 && b > 0 {
        a -= 1;
        b -= 1;
        if one[a] != two[b] {
            return false;
        }
        if one[a] == b'/' {
            return true;
        }
    }
    (a == 0 || one[a - 1] == b'/') && (b == 0 || two[b - 1] == b'/')
}

fn basename(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|byte| *byte == b'/') {
        Some(at) => &path[at + 1..],
        None => path,
    }
}

/// `hash_chars`: how many bytes of `data` fall in each span hash, a span
/// ending at a line feed or after 64 bytes.
fn spans(data: &[u8], is_text: bool) -> HashMap<u32, u64> {
    let mut counts = HashMap::new();
    let (mut accum1, mut accum2): (u32, u32) = (0, 0);
    let mut n: u64 = 0;
    let mut at = 0;
    while at < data.len() {
        let c = u32::from(data[at]);
        at += 1;
        let old1 = accum1;
        if is_text && c == u32::from(b'\r') && at < data.len() && data[at] == b'\n' {
            continue;
        }
        accum1 = (accum1 << 7) ^ (accum2 >> 25);
        accum2 = (accum2 << 7) ^ (old1 >> 25);
        accum1 = accum1.wrapping_add(c);
        n += 1;
        if n < 64 && c != u32::from(b'\n') {
            continue;
        }
        let hash = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *counts.entry(hash).or_insert(0) += n;
        n = 0;
        accum1 = 0;
        accum2 = 0;
    }
    if n > 0 {
        let hash = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *counts.entry(hash).or_insert(0) += n;
    }
    counts
}

#[derive(Clone, Copy, Debug)]
struct Score {
    score: i64,
    name_score: bool,
    /// The destination, or -1 for a place not filled.
    dst: i64,
    src: usize,
}

/// `score_compare`: the better first, places not filled last.
fn compared(a: &Score, b: &Score) -> Ordering {
    if a.dst < 0 {
        return if b.dst >= 0 {
            Ordering::Greater
        } else {
            Ordering::Equal
        };
    }
    if b.dst < 0 {
        return Ordering::Less;
    }
    if a.score == b.score {
        return b.name_score.cmp(&a.name_score);
    }
    b.score.cmp(&a.score)
}

/// `record_if_better`.
fn record_if_better(places: &mut [Score], candidate: Score) {
    let mut worst = 0;
    for at in 1..places.len() {
        if compared(&places[at], &places[worst]) == Ordering::Greater {
            worst = at;
        }
    }
    if compared(&places[worst], &candidate) == Ordering::Greater {
        places[worst] = candidate;
    }
}

struct Destination {
    pair: usize,
    /// The pair of the source it was matched with.
    source: Option<usize>,
}

struct Detection<'c> {
    pairs: Vec<Pair>,
    settings: &'c Settings,
    contents: &'c mut dyn Contents,
    /// How often the `one` of each pair has been used as a source.
    used: Vec<u32>,
    sources: Vec<usize>,
    destinations: Vec<Destination>,
    spans: HashMap<(usize, bool), HashMap<u32, u64>>,
}

impl Detection<'_> {
    fn one(&self, pair: usize) -> &Spec {
        self.pairs[pair]
            .one
            .as_ref()
            .expect("a source has an old side")
    }

    fn two(&self, pair: usize) -> &Spec {
        self.pairs[pair]
            .two
            .as_ref()
            .expect("a destination has a new side")
    }

    fn record(&mut self, destination: usize, source: usize) {
        let pair = self.sources[source];
        self.destinations[destination].source = Some(pair);
        self.used[pair] += 1;
    }

    fn ensure_spans(&mut self, pair: usize, new: bool) -> Result<()> {
        if !self.spans.contains_key(&(pair, new)) {
            let spec = match new {
                true => self.two(pair).clone(),
                false => self.one(pair).clone(),
            };
            let bytes = self.contents.bytes(&spec)?;
            let is_text = !self.contents.is_binary(&spec, &bytes)?;
            self.spans.insert((pair, new), spans(&bytes, is_text));
        }
        Ok(())
    }

    /// `estimate_similarity` of the source `source` and the destination
    /// `destination`, both pairs.
    fn similarity(&mut self, source: usize, destination: usize, minimum: i64) -> Result<i64> {
        let (one, two) = (self.one(source).clone(), self.two(destination).clone());
        if !is_regular(one.mode) || !is_regular(two.mode) {
            return Ok(0);
        }
        let (size1, size2) = (self.contents.size(&one)?, self.contents.size(&two)?);
        let most = u128::from(size1.max(size2));
        let delta = most - u128::from(size1.min(size2));
        if most * ((MAX_SCORE - minimum) as u128) < delta * MAX_SCORE as u128 {
            return Ok(0);
        }
        self.ensure_spans(source, false)?;
        self.ensure_spans(destination, true)?;
        let (old, new) = (
            &self.spans[&(source, false)],
            &self.spans[&(destination, true)],
        );
        let copied: u64 = old
            .iter()
            .map(|(hash, count)| (*count).min(new.get(hash).copied().unwrap_or(0)))
            .sum();
        if size2 == 0 {
            return Ok(0);
        }
        Ok((u128::from(copied) * MAX_SCORE as u128 / most) as i64)
    }

    fn renamed(&self, destination: usize) -> bool {
        self.destinations[destination].source.is_some()
    }

    /// `find_exact_renames`.
    fn exact(&mut self) {
        let mut by_id: HashMap<gix::ObjectId, Vec<usize>> = HashMap::new();
        for (at, pair) in self.sources.iter().enumerate() {
            by_id.entry(self.one(*pair).id).or_default().push(at);
        }
        for destination in 0..self.destinations.len() {
            let target = self.two(self.destinations[destination].pair).clone();
            let Some(candidates) = by_id.get(&target.id) else {
                continue;
            };
            let mut best = None;
            let mut best_score = -1;
            let mut left = 100;
            for source in candidates {
                let spec = self.one(self.sources[*source]);
                if (!is_regular(spec.mode) || !is_regular(target.mode)) && spec.mode != target.mode
                {
                    continue;
                }
                let used = self.used[self.sources[*source]] > 0;
                if used && !self.settings.copies {
                    continue;
                }
                let score = i32::from(!used) + i32::from(basename_same(&spec.path, &target.path));
                if score > best_score {
                    best = Some(*source);
                    best_score = score;
                    if score == 2 {
                        break;
                    }
                }
                left -= 1;
                if left == 0 {
                    break;
                }
            }
            if let Some(source) = best {
                self.record(destination, source);
            }
        }
    }

    /// `remove_unneeded_paths_from_src` when renames alone are detected.
    fn cull(&mut self) {
        let used = &self.used;
        self.sources.retain(|pair| used[*pair] == 0);
    }

    /// `find_basename_matches`.
    fn by_name(&mut self, minimum: i64) -> Result<()> {
        let mut sources: HashMap<Vec<u8>, i64> = HashMap::new();
        for (at, pair) in self.sources.iter().enumerate() {
            let name = basename(&self.one(*pair).path).to_vec();
            let unique = !sources.contains_key(&name);
            sources.insert(name, if unique { at as i64 } else { -1 });
        }
        let mut destinations: HashMap<Vec<u8>, i64> = HashMap::new();
        for (at, destination) in self.destinations.iter().enumerate() {
            if destination.source.is_some() {
                continue;
            }
            let name = basename(&self.two(destination.pair).path).to_vec();
            let unique = !destinations.contains_key(&name);
            destinations.insert(name, if unique { at as i64 } else { -1 });
        }
        for at in 0..self.sources.len() {
            let name = basename(&self.one(self.sources[at]).path).to_vec();
            let source = sources[&name];
            let Some(&destination) = destinations.get(&name) else {
                continue;
            };
            if source == -1 || destination == -1 {
                continue;
            }
            let (source, destination) = (source as usize, destination as usize);
            if self.renamed(destination) {
                continue;
            }
            let score = self.similarity(
                self.sources[source],
                self.destinations[destination].pair,
                minimum,
            )?;
            if score < minimum {
                continue;
            }
            self.record(destination, source);
        }
        Ok(())
    }

    /// The comparison of every source with every destination left, and the
    /// best pairs taken first.
    fn inexact(&mut self) -> Result<()> {
        let minimum = self.settings.minimum;
        let mut scores = Vec::new();
        for destination in 0..self.destinations.len() {
            if self.renamed(destination) {
                continue;
            }
            let mut places = [Score {
                score: 0,
                name_score: false,
                dst: -1,
                src: 0,
            }; CANDIDATES];
            for source in 0..self.sources.len() {
                let (pair, target) = (self.sources[source], self.destinations[destination].pair);
                let score = self.similarity(pair, target, minimum)?;
                let name_score = basename_same(&self.one(pair).path, &self.two(target).path);
                record_if_better(
                    &mut places,
                    Score {
                        score,
                        name_score,
                        dst: destination as i64,
                        src: source,
                    },
                );
            }
            scores.extend(places);
        }
        scores.sort_by(compared);
        for copies in [false, true] {
            if copies && !self.settings.copies {
                break;
            }
            for score in &scores {
                if score.dst < 0 || score.score < minimum {
                    break;
                }
                let destination = score.dst as usize;
                if self.renamed(destination) {
                    continue;
                }
                if !copies && self.used[self.sources[score.src]] > 0 {
                    continue;
                }
                self.record(destination, score.src);
            }
        }
        Ok(())
    }
}

/// The changes after rename and copy detection, in the order `git` keeps
/// them: a destination found takes the place of its addition with the
/// source as its old side, and a source that was deleted and found goes.
pub(super) fn detected(
    pairs: Vec<Pair>,
    settings: &Settings,
    contents: &mut dyn Contents,
) -> Result<Vec<Pair>> {
    Ok(detected_with_uses(pairs, settings, contents)?.0)
}

/// How many changes each source of a rename or copy became, by its path.
pub(super) type Uses = HashMap<Vec<u8>, usize>;

/// [`detected`], with how often each source was used by the path it
/// left: once for each change it became and, where copies are looked
/// for, once for staying; Git's `rename_used`, which then tells copies
/// from renames. A source taken by an unresolved path, which stays as it
/// was, counts too.
pub(super) fn detected_with_uses(
    pairs: Vec<Pair>,
    settings: &Settings,
    contents: &mut dyn Contents,
) -> Result<(Vec<Pair>, Uses)> {
    let count = pairs.len();
    let mut detection = Detection {
        pairs,
        settings,
        contents,
        used: vec![0; count],
        sources: Vec::new(),
        destinations: Vec::new(),
        spans: HashMap::new(),
    };
    for (at, pair) in detection.pairs.iter().enumerate() {
        match (&pair.one, &pair.two) {
            (None, None) => {}
            (None, Some(_)) => detection.destinations.push(Destination {
                pair: at,
                source: None,
            }),
            (Some(_), None) if !pair.unmerged => detection.sources.push(at),
            (Some(_), _) if settings.copies => {
                detection.used[at] += 1;
                detection.sources.push(at);
            }
            _ => {}
        }
    }
    if !detection.destinations.is_empty() && !detection.sources.is_empty() {
        detection.exact();
        if settings.minimum < MAX_SCORE {
            if !settings.copies {
                let by_name = settings.minimum
                    + ((settings.basename_factor as f64 / 100.0)
                        * (MAX_SCORE - settings.minimum) as f64) as i64;
                detection.cull();
                detection.by_name(by_name)?;
                detection.cull();
            }
            let renamed = (0..detection.destinations.len())
                .filter(|at| detection.renamed(*at))
                .count();
            let destinations = (detection.destinations.len() - renamed) as u128;
            let sources = detection.sources.len() as u128;
            let limit = settings.limit;
            let within = limit <= 0 || destinations * sources <= (limit as u128) * (limit as u128);
            if destinations > 0 && sources > 0 && within {
                detection.inexact()?;
            }
        }
    }
    let mut found: HashMap<usize, usize> = HashMap::new();
    for destination in &detection.destinations {
        if let Some(source) = destination.source {
            found.insert(destination.pair, source);
        }
    }
    let mut out = Vec::with_capacity(count);
    for (at, pair) in detection.pairs.iter().enumerate() {
        if pair.unmerged {
            out.push(pair.clone());
            continue;
        }
        match (&pair.one, &pair.two) {
            (None, Some(_)) => match found.get(&at) {
                Some(source) => out.push(Pair {
                    path: pair.path.clone(),
                    one: detection.pairs[*source].one.clone(),
                    two: pair.two.clone(),
                    unmerged: false,
                }),
                None => out.push(pair.clone()),
            },
            (Some(_), None) if detection.used[at] > 0 => {}
            _ => out.push(pair.clone()),
        }
    }
    let uses = detection
        .pairs
        .iter()
        .zip(&detection.used)
        .filter(|(_, used)| **used > 0)
        .filter_map(|(pair, used)| Some((pair.one.as_ref()?.path.clone(), *used as usize)))
        .collect();
    Ok((out, uses))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_alike_as_git_finds_them() {
        assert!(basename_same(b"a/b", b"c/b"));
        assert!(basename_same(b"b", b"c/b"));
        assert!(!basename_same(b"a/xb", b"c/b"));
        assert!(basename_same(b"b", b"b"));
    }

    #[test]
    fn spans_end_at_line_feeds_and_after_64_bytes() {
        let counted = spans(b"a\nb\r\n", true);
        assert_eq!(counted.values().sum::<u64>(), 4);
        let counted = spans(b"a\nb\r\n", false);
        assert_eq!(counted.values().sum::<u64>(), 5);
        let long = vec![b'x'; 130];
        assert_eq!(spans(&long, true).values().sum::<u64>(), 130);
    }
}
