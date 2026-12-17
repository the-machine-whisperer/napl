use std::collections::HashMap;

use super::fingerprint::{indent_of, LineMap};

const TAIL_BLOCK: usize = 1024;
const MAX_EQLIMIT: u32 = 1024;
const MAX_COST_MIN: i64 = 256;
const HEUR_MIN_COST: i64 = 256;
const SNAKE_CNT: i64 = 20;
const K_HEUR: i64 = 4;
const SIMSCAN_WINDOW: i64 = 100;
const KPDIS_RUN: i64 = 4;
const LINE_MAX: i64 = i64::MAX;
const MAX_BLANKS: i64 = 20;
const MAX_SLIDING: i64 = 100;

const START_OF_FILE_PENALTY: i64 = 1;
const END_OF_FILE_PENALTY: i64 = 21;
const TOTAL_BLANK_WEIGHT: i64 = -30;
const POST_BLANK_WEIGHT: i64 = 6;
const RELATIVE_INDENT_PENALTY: i64 = -4;
const RELATIVE_INDENT_WITH_BLANK_PENALTY: i64 = 10;
const RELATIVE_OUTDENT_PENALTY: i64 = 24;
const RELATIVE_OUTDENT_WITH_BLANK_PENALTY: i64 = 17;
const RELATIVE_DEDENT_PENALTY: i64 = 23;
const RELATIVE_DEDENT_WITH_BLANK_PENALTY: i64 = 17;
const INDENT_WEIGHT: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub old: Vec<bool>,
    pub new: Vec<bool>,
}

struct Side {
    class: Vec<u32>,
    changed: Vec<bool>,
    kept: Vec<usize>,
    kept_class: Vec<u32>,
}

struct Split {
    i1: i64,
    i2: i64,
    min_lo: bool,
    min_hi: bool,
}

struct Env {
    mxcost: i64,
    offset: i64,
}

fn bogosqrt(mut n: i64) -> i64 {
    let mut i = 1;
    while n > 0 {
        n >>= 2;
        i <<= 1;
    }
    i
}

fn common_suffix(old: &[u8], new: &[u8]) -> usize {
    old.iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(left, right)| left == right)
        .count()
}

fn line_start(bytes: &[u8], line: usize) -> usize {
    if line == 0 {
        return 0;
    }
    bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .nth(line - 1)
        .map_or(bytes.len(), |(index, _)| index + 1)
}

fn common_tail_bytes(old: &LineMap, new: &LineMap, new_bytes: &[u8]) -> usize {
    if let Some(old_bytes) = old.source() {
        return common_suffix(old_bytes, new_bytes);
    }
    let lines = old
        .prints
        .iter()
        .rev()
        .zip(new.prints.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    new_bytes.len() - line_start(new_bytes, new.prints.len() - lines)
}

fn lines_in(bytes: &[u8]) -> usize {
    let terminated = bytes.iter().filter(|byte| **byte == b'\n').count();
    terminated + usize::from(bytes.last().is_some_and(|byte| *byte != b'\n'))
}

pub fn trimmed_tail_lines(old: &LineMap, new: &LineMap) -> usize {
    let Some(new_bytes) = new.source() else {
        return 0;
    };
    let trimmed = common_tail_bytes(old, new, new_bytes) / TAIL_BLOCK * TAIL_BLOCK;
    let region = &new_bytes[new_bytes.len() - trimmed..];
    region
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(0, |first| lines_in(&region[first + 1..]))
}

pub fn changed_between(old: &LineMap, new: &LineMap) -> Changed {
    let away = trimmed_tail_lines(old, new);
    let mut changed = changed_lines(
        &old.prints[..old.prints.len() - away],
        &new.prints[..new.prints.len() - away],
    );
    changed.old.resize(old.prints.len(), false);
    changed.new.resize(new.prints.len(), false);
    changed
}

pub fn changed_lines(old: &[u32], new: &[u32]) -> Changed {
    let (old_class, new_class, old_count, new_count) = classify(old, new);
    let (n1, n2) = (old.len(), new.len());
    let lim = n1.min(n2);
    let mut start = 0;
    while start < lim && old_class[start] == new_class[start] {
        start += 1;
    }
    let tail_lim = lim - start;
    let mut tail = 0;
    while tail < tail_lim && old_class[n1 - 1 - tail] == new_class[n2 - 1 - tail] {
        tail += 1;
    }
    let old_end = n1 as i64 - tail as i64 - 1;
    let new_end = n2 as i64 - tail as i64 - 1;
    let mut a = Side {
        class: old_class,
        changed: vec![false; n1],
        kept: Vec::new(),
        kept_class: Vec::new(),
    };
    let mut b = Side {
        class: new_class,
        changed: vec![false; n2],
        kept: Vec::new(),
        kept_class: Vec::new(),
    };
    cleanup(&mut a, start, old_end, &new_count, n1);
    cleanup(&mut b, start, new_end, &old_count, n2);
    let ndiags = (a.kept.len() + b.kept.len() + 3) as i64;
    let env = Env {
        mxcost: bogosqrt(ndiags).max(MAX_COST_MIN),
        offset: b.kept.len() as i64 + 1,
    };
    let mut forward = vec![0i64; ndiags as usize];
    let mut backward = vec![0i64; ndiags as usize];
    let (kept_old, kept_new) = (a.kept.len() as i64, b.kept.len() as i64);
    recs_cmp(
        &mut a,
        0,
        kept_old,
        &mut b,
        0,
        kept_new,
        &mut forward,
        &mut backward,
        false,
        &env,
    );
    let old_indent: Vec<i32> = old.iter().map(|print| indent_of(*print)).collect();
    let new_indent: Vec<i32> = new.iter().map(|print| indent_of(*print)).collect();
    compact(&mut a.changed, &a.class, &old_indent, &b.changed);
    compact(&mut b.changed, &b.class, &new_indent, &a.changed);
    Changed {
        old: a.changed,
        new: b.changed,
    }
}

fn classify(old: &[u32], new: &[u32]) -> (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>) {
    let mut ids: HashMap<u32, u32> = HashMap::new();
    let mut old_count: Vec<u32> = Vec::new();
    let mut new_count: Vec<u32> = Vec::new();
    let mut class_of = |print: u32, counts: &mut Vec<u32>, other: &mut Vec<u32>| -> u32 {
        let next = ids.len() as u32;
        let id = *ids.entry(print).or_insert(next);
        if id as usize >= counts.len() {
            counts.push(0);
            other.push(0);
        }
        id
    };
    let mut old_class = Vec::with_capacity(old.len());
    for print in old {
        let id = class_of(*print, &mut old_count, &mut new_count);
        old_count[id as usize] += 1;
        old_class.push(id);
    }
    let mut new_class = Vec::with_capacity(new.len());
    for print in new {
        let id = class_of(*print, &mut new_count, &mut old_count);
        new_count[id as usize] += 1;
        new_class.push(id);
    }
    (old_class, new_class, old_count, new_count)
}

fn cleanup(side: &mut Side, start: usize, end: i64, other_count: &[u32], nrec: usize) {
    let mlim = bogosqrt(nrec as i64).min(i64::from(MAX_EQLIMIT));
    let mut dis = vec![0u8; nrec];
    let mut i = start as i64;
    while i <= end {
        let matches = i64::from(other_count[side.class[i as usize] as usize]);
        dis[i as usize] = if matches == 0 {
            0
        } else if matches >= mlim {
            2
        } else {
            1
        };
        i += 1;
    }
    let mut i = start as i64;
    while i <= end {
        let keep = dis[i as usize] == 1
            || (dis[i as usize] == 2 && !clean_mmatch(&dis, i, start as i64, end));
        if keep {
            side.kept.push(i as usize);
            side.kept_class.push(side.class[i as usize]);
        } else {
            side.changed[i as usize] = true;
        }
        i += 1;
    }
}

fn clean_mmatch(dis: &[u8], i: i64, s: i64, e: i64) -> bool {
    let s = if i - s > SIMSCAN_WINDOW {
        i - SIMSCAN_WINDOW
    } else {
        s
    };
    let e = if e - i > SIMSCAN_WINDOW {
        i + SIMSCAN_WINDOW
    } else {
        e
    };
    let mut r = 1;
    let mut rdis0 = 0;
    let mut rpdis0 = 1;
    while i - r >= s {
        match dis[(i - r) as usize] {
            0 => rdis0 += 1,
            2 => rpdis0 += 1,
            _ => break,
        }
        r += 1;
    }
    if rdis0 == 0 {
        return false;
    }
    let mut r = 1;
    let mut rdis1 = 0;
    let mut rpdis1 = 1;
    while i + r <= e {
        match dis[(i + r) as usize] {
            0 => rdis1 += 1,
            2 => rpdis1 += 1,
            _ => break,
        }
        r += 1;
    }
    if rdis1 == 0 {
        return false;
    }
    rdis1 += rdis0;
    rpdis1 += rpdis0;
    rpdis1 * KPDIS_RUN < rpdis1 + rdis1
}

#[allow(clippy::too_many_arguments)]
fn recs_cmp(
    a: &mut Side,
    mut off1: i64,
    mut lim1: i64,
    b: &mut Side,
    mut off2: i64,
    mut lim2: i64,
    forward: &mut [i64],
    backward: &mut [i64],
    need_min: bool,
    env: &Env,
) {
    while off1 < lim1 && off2 < lim2 && a.kept_class[off1 as usize] == b.kept_class[off2 as usize] {
        off1 += 1;
        off2 += 1;
    }
    while off1 < lim1
        && off2 < lim2
        && a.kept_class[(lim1 - 1) as usize] == b.kept_class[(lim2 - 1) as usize]
    {
        lim1 -= 1;
        lim2 -= 1;
    }
    if off1 == lim1 {
        while off2 < lim2 {
            let original = b.kept[off2 as usize];
            b.changed[original] = true;
            off2 += 1;
        }
    } else if off2 == lim2 {
        while off1 < lim1 {
            let original = a.kept[off1 as usize];
            a.changed[original] = true;
            off1 += 1;
        }
    } else {
        let split = find_split(
            &a.kept_class,
            off1,
            lim1,
            &b.kept_class,
            off2,
            lim2,
            forward,
            backward,
            need_min,
            env,
        );
        recs_cmp(
            a,
            off1,
            split.i1,
            b,
            off2,
            split.i2,
            forward,
            backward,
            split.min_lo,
            env,
        );
        recs_cmp(
            a,
            split.i1,
            lim1,
            b,
            split.i2,
            lim2,
            forward,
            backward,
            split.min_hi,
            env,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn find_split(
    ha1: &[u32],
    off1: i64,
    lim1: i64,
    ha2: &[u32],
    off2: i64,
    lim2: i64,
    kvdf: &mut [i64],
    kvdb: &mut [i64],
    need_min: bool,
    env: &Env,
) -> Split {
    let at = |d: i64| (d + env.offset) as usize;
    let dmin = off1 - lim2;
    let dmax = lim1 - off2;
    let fmid = off1 - off2;
    let bmid = lim1 - lim2;
    let odd = (fmid - bmid) & 1 != 0;
    let mut fmin = fmid;
    let mut fmax = fmid;
    let mut bmin = bmid;
    let mut bmax = bmid;
    kvdf[at(fmid)] = off1;
    kvdb[at(bmid)] = lim1;
    let mut ec: i64 = 1;
    loop {
        let mut got_snake = false;
        if fmin > dmin {
            fmin -= 1;
            kvdf[at(fmin - 1)] = -1;
        } else {
            fmin += 1;
        }
        if fmax < dmax {
            fmax += 1;
            kvdf[at(fmax + 1)] = -1;
        } else {
            fmax -= 1;
        }
        let mut d = fmax;
        while d >= fmin {
            let mut i1 = if kvdf[at(d - 1)] >= kvdf[at(d + 1)] {
                kvdf[at(d - 1)] + 1
            } else {
                kvdf[at(d + 1)]
            };
            let prev1 = i1;
            let mut i2 = i1 - d;
            while i1 < lim1 && i2 < lim2 && ha1[i1 as usize] == ha2[i2 as usize] {
                i1 += 1;
                i2 += 1;
            }
            if i1 - prev1 > SNAKE_CNT {
                got_snake = true;
            }
            kvdf[at(d)] = i1;
            if odd && bmin <= d && d <= bmax && kvdb[at(d)] <= i1 {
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
            kvdb[at(bmin - 1)] = LINE_MAX;
        } else {
            bmin += 1;
        }
        if bmax < dmax {
            bmax += 1;
            kvdb[at(bmax + 1)] = LINE_MAX;
        } else {
            bmax -= 1;
        }
        let mut d = bmax;
        while d >= bmin {
            let mut i1 = if kvdb[at(d - 1)] < kvdb[at(d + 1)] {
                kvdb[at(d - 1)]
            } else {
                kvdb[at(d + 1)] - 1
            };
            let prev1 = i1;
            let mut i2 = i1 - d;
            while i1 > off1 && i2 > off2 && ha1[(i1 - 1) as usize] == ha2[(i2 - 1) as usize] {
                i1 -= 1;
                i2 -= 1;
            }
            if prev1 - i1 > SNAKE_CNT {
                got_snake = true;
            }
            kvdb[at(d)] = i1;
            if !odd && fmin <= d && d <= fmax && i1 <= kvdf[at(d)] {
                return Split {
                    i1,
                    i2,
                    min_lo: true,
                    min_hi: true,
                };
            }
            d -= 2;
        }
        if !need_min {
            if got_snake && ec > HEUR_MIN_COST {
                if let Some(split) = forward_heuristic(
                    ha1, off1, lim1, ha2, off2, lim2, kvdf, fmin, fmax, fmid, ec, env,
                ) {
                    return split;
                }
                if let Some(split) = backward_heuristic(
                    ha1, off1, lim1, ha2, off2, lim2, kvdb, bmin, bmax, bmid, ec, env,
                ) {
                    return split;
                }
            }
            if ec >= env.mxcost {
                return furthest(
                    off1, lim1, off2, lim2, kvdf, kvdb, fmin, fmax, bmin, bmax, env,
                );
            }
        }
        ec += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn forward_heuristic(
    ha1: &[u32],
    off1: i64,
    lim1: i64,
    ha2: &[u32],
    off2: i64,
    lim2: i64,
    kvdf: &[i64],
    fmin: i64,
    fmax: i64,
    fmid: i64,
    ec: i64,
    env: &Env,
) -> Option<Split> {
    let mut best = 0;
    let mut found = None;
    let mut d = fmax;
    while d >= fmin {
        let dd = (d - fmid).abs();
        let i1 = kvdf[(d + env.offset) as usize];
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
            while ha1[(i1 - k) as usize] == ha2[(i2 - k) as usize] {
                if k == SNAKE_CNT {
                    best = v;
                    found = Some((i1, i2));
                    break;
                }
                k += 1;
            }
        }
        d -= 2;
    }
    found.map(|(i1, i2)| Split {
        i1,
        i2,
        min_lo: true,
        min_hi: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn backward_heuristic(
    ha1: &[u32],
    off1: i64,
    lim1: i64,
    ha2: &[u32],
    off2: i64,
    lim2: i64,
    kvdb: &[i64],
    bmin: i64,
    bmax: i64,
    bmid: i64,
    ec: i64,
    env: &Env,
) -> Option<Split> {
    let mut best = 0;
    let mut found = None;
    let mut d = bmax;
    while d >= bmin {
        let dd = (d - bmid).abs();
        let i1 = kvdb[(d + env.offset) as usize];
        let i2 = i1 - d;
        let v = (lim1 - i1) + (lim2 - i2) - dd;
        if v > K_HEUR * ec
            && v > best
            && i1 <= lim1 - SNAKE_CNT
            && off1 < i1
            && i2 <= lim2 - SNAKE_CNT
            && off2 < i2
        {
            let mut k = 0;
            while ha1[(i1 + k) as usize] == ha2[(i2 + k) as usize] {
                if k == SNAKE_CNT - 1 {
                    best = v;
                    found = Some((i1, i2));
                    break;
                }
                k += 1;
            }
        }
        d -= 2;
    }
    found.map(|(i1, i2)| Split {
        i1,
        i2,
        min_lo: false,
        min_hi: true,
    })
}

#[allow(clippy::too_many_arguments)]
fn furthest(
    off1: i64,
    lim1: i64,
    off2: i64,
    lim2: i64,
    kvdf: &[i64],
    kvdb: &[i64],
    fmin: i64,
    fmax: i64,
    bmin: i64,
    bmax: i64,
    env: &Env,
) -> Split {
    let mut fbest = -1;
    let mut fbest1 = -1;
    let mut d = fmax;
    while d >= fmin {
        let mut i1 = kvdf[(d + env.offset) as usize].min(lim1);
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
    let mut bbest = LINE_MAX;
    let mut bbest1 = LINE_MAX;
    let mut d = bmax;
    while d >= bmin {
        let mut i1 = off1.max(kvdb[(d + env.offset) as usize]);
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
    if (lim1 + lim2) - bbest < fbest - (off1 + off2) {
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
    }
}

#[derive(Clone, Copy)]
struct Group {
    start: i64,
    end: i64,
}

fn flag(changed: &[bool], index: i64) -> bool {
    index >= 0 && (index as usize) < changed.len() && changed[index as usize]
}

fn group_init(changed: &[bool]) -> Group {
    let mut group = Group { start: 0, end: 0 };
    while flag(changed, group.end) {
        group.end += 1;
    }
    group
}

fn group_next(changed: &[bool], group: &mut Group) -> bool {
    if group.end == changed.len() as i64 {
        return true;
    }
    group.start = group.end + 1;
    group.end = group.start;
    while flag(changed, group.end) {
        group.end += 1;
    }
    false
}

fn group_previous(changed: &[bool], group: &mut Group) -> bool {
    if group.start == 0 {
        return true;
    }
    group.end = group.start - 1;
    group.start = group.end;
    while flag(changed, group.start - 1) {
        group.start -= 1;
    }
    false
}

fn slide_down(changed: &mut [bool], class: &[u32], group: &mut Group) -> bool {
    if group.end < changed.len() as i64 && class[group.start as usize] == class[group.end as usize]
    {
        changed[group.start as usize] = false;
        group.start += 1;
        changed[group.end as usize] = true;
        group.end += 1;
        while flag(changed, group.end) {
            group.end += 1;
        }
        false
    } else {
        true
    }
}

fn slide_up(changed: &mut [bool], class: &[u32], group: &mut Group) -> bool {
    if group.start > 0 && class[(group.start - 1) as usize] == class[(group.end - 1) as usize] {
        group.start -= 1;
        changed[group.start as usize] = true;
        group.end -= 1;
        changed[group.end as usize] = false;
        while flag(changed, group.start - 1) {
            group.start -= 1;
        }
        false
    } else {
        true
    }
}

struct Measure {
    end_of_file: bool,
    indent: i64,
    pre_blank: i64,
    pre_indent: i64,
    post_blank: i64,
    post_indent: i64,
}

fn measure_split(indents: &[i32], split: i64) -> Measure {
    let nrec = indents.len() as i64;
    let (end_of_file, indent) = if split >= nrec {
        (true, -1)
    } else {
        (false, i64::from(indents[split as usize]))
    };
    let mut pre_blank = 0;
    let mut pre_indent = -1;
    let mut i = split - 1;
    while i >= 0 {
        pre_indent = i64::from(indents[i as usize]);
        if pre_indent != -1 {
            break;
        }
        pre_blank += 1;
        if pre_blank == MAX_BLANKS {
            pre_indent = 0;
            break;
        }
        i -= 1;
    }
    let mut post_blank = 0;
    let mut post_indent = -1;
    let mut i = split + 1;
    while i < nrec {
        post_indent = i64::from(indents[i as usize]);
        if post_indent != -1 {
            break;
        }
        post_blank += 1;
        if post_blank == MAX_BLANKS {
            post_indent = 0;
            break;
        }
        i += 1;
    }
    Measure {
        end_of_file,
        indent,
        pre_blank,
        pre_indent,
        post_blank,
        post_indent,
    }
}

#[derive(Clone, Copy, Default)]
struct Score {
    effective_indent: i64,
    penalty: i64,
}

fn score_add(m: &Measure, score: &mut Score) {
    if m.pre_indent == -1 && m.pre_blank == 0 {
        score.penalty += START_OF_FILE_PENALTY;
    }
    if m.end_of_file {
        score.penalty += END_OF_FILE_PENALTY;
    }
    let post_blank = if m.indent == -1 { 1 + m.post_blank } else { 0 };
    let total_blank = m.pre_blank + post_blank;
    score.penalty += TOTAL_BLANK_WEIGHT * total_blank;
    score.penalty += POST_BLANK_WEIGHT * post_blank;
    let indent = if m.indent != -1 {
        m.indent
    } else {
        m.post_indent
    };
    let any_blanks = total_blank != 0;
    score.effective_indent += indent;
    if indent == -1 || m.pre_indent == -1 {
    } else if indent > m.pre_indent {
        score.penalty += if any_blanks {
            RELATIVE_INDENT_WITH_BLANK_PENALTY
        } else {
            RELATIVE_INDENT_PENALTY
        };
    } else if indent == m.pre_indent {
    } else if m.post_indent != -1 && m.post_indent > indent {
        score.penalty += if any_blanks {
            RELATIVE_OUTDENT_WITH_BLANK_PENALTY
        } else {
            RELATIVE_OUTDENT_PENALTY
        };
    } else {
        score.penalty += if any_blanks {
            RELATIVE_DEDENT_WITH_BLANK_PENALTY
        } else {
            RELATIVE_DEDENT_PENALTY
        };
    }
}

fn score_cmp(a: &Score, b: &Score) -> i64 {
    let cmp_indents = (a.effective_indent > b.effective_indent) as i64
        - (a.effective_indent < b.effective_indent) as i64;
    INDENT_WEIGHT * cmp_indents + (a.penalty - b.penalty)
}

fn compact(changed: &mut [bool], class: &[u32], indents: &[i32], other: &[bool]) {
    let mut group = group_init(changed);
    let mut other_group = group_init(other);
    loop {
        if group.end != group.start {
            let mut earliest_end;
            let mut end_matching_other;
            let mut group_size;
            loop {
                group_size = group.end - group.start;
                end_matching_other = -1;
                while !slide_up(changed, class, &mut group) {
                    if group_previous(other, &mut other_group) {
                        return;
                    }
                }
                earliest_end = group.end;
                if other_group.end > other_group.start {
                    end_matching_other = group.end;
                }
                while !slide_down(changed, class, &mut group) {
                    if group_next(other, &mut other_group) {
                        return;
                    }
                    if other_group.end > other_group.start {
                        end_matching_other = group.end;
                    }
                }
                if group_size == group.end - group.start {
                    break;
                }
            }
            if group.end == earliest_end {
            } else if end_matching_other != -1 {
                while other_group.end == other_group.start {
                    if slide_up(changed, class, &mut group)
                        || group_previous(other, &mut other_group)
                    {
                        return;
                    }
                }
            } else {
                let mut shift = earliest_end;
                if group.end - group_size - 1 > shift {
                    shift = group.end - group_size - 1;
                }
                if group.end - MAX_SLIDING > shift {
                    shift = group.end - MAX_SLIDING;
                }
                let mut best_shift = -1;
                let mut best_score = Score::default();
                while shift <= group.end {
                    let mut score = Score::default();
                    score_add(&measure_split(indents, shift), &mut score);
                    score_add(&measure_split(indents, shift - group_size), &mut score);
                    if best_shift == -1 || score_cmp(&score, &best_score) <= 0 {
                        best_score = score;
                        best_shift = shift;
                    }
                    shift += 1;
                }
                while group.end > best_shift {
                    if slide_up(changed, class, &mut group)
                        || group_previous(other, &mut other_group)
                    {
                        return;
                    }
                }
            }
        }
        if group_next(changed, &mut group) {
            break;
        }
        if group_next(other, &mut other_group) {
            return;
        }
    }
}
