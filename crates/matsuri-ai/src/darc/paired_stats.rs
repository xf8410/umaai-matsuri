//! CRN 配对批量与配对 bootstrap（D-ARC 阶段 1 纯函数）。
//!
//! 规格：`matsuri-darc-experiment/docs/astra/02-stage1.md`（逐行对齐）。
//! 每行是同一 CRN seed 下所有存活动作的**原始终局分**；列按稳定动作 ID 升序。
//! 完整行才参与比较；重复 seed、错列数、非有限分数报错，不按线程完成顺序配对。

use super::{Config, Result, State, Stats, lambda, objective, stats};
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::collections::BTreeMap;

pub struct Batch {
    n: usize,
    rows: BTreeMap<u64, Vec<Option<f64>>>,
}

impl Batch {
    pub fn new(actions: usize) -> Result<Self> {
        if actions == 0 {
            Err("no actions")
        } else {
            Ok(Self {
                n: actions,
                rows: BTreeMap::new(),
            })
        }
    }

    pub fn push(&mut self, seed: u64, row: Vec<Option<f64>>) -> Result<()> {
        if row.len() != self.n
            || self.rows.contains_key(&seed)
            || row
                .iter()
                .flatten()
                .any(|v| !v.is_finite() || v.abs() > 1e12)
        {
            return Err("invalid CRN row");
        }
        self.rows.insert(seed, row);
        Ok(())
    }

    /// 只保留完整行（全部动作都存活的 seed）；`planned / complete` 记账归调用方。
    pub fn complete(&self) -> Vec<Vec<f64>> {
        self.rows
            .values()
            .filter_map(|r| r.iter().copied().collect::<Option<Vec<_>>>())
            .collect()
    }
}

#[derive(Debug)]
pub struct Ranked {
    pub id: usize,
    pub s: Stats,
    pub j: f64,
}

/// 全候选重排序：`best` 锚 = 全体中位数最大值；`J` 相等按动作 ID。
pub fn rank(rows: &[&[f64]], c: Config, state: State) -> Result<Vec<Ranked>> {
    let l = lambda(c, state)?;
    let n = rows.first().ok_or("no complete CRN seeds")?.len();
    if n == 0 || rows.iter().any(|r| r.len() != n) {
        return Err("ragged or empty action set");
    }
    let ss = (0..n)
        .map(|i| stats(rows.iter().map(|r| r[i]).collect(), c.alpha))
        .collect::<Result<Vec<_>>>()?;
    let best = ss
        .iter()
        .map(|s| s.median)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut out: Vec<_> = ss
        .into_iter()
        .enumerate()
        .map(|(id, s)| Ranked {
            id,
            s,
            j: objective(s, best, c, l),
        })
        .collect();
    if out.iter().any(|a| !a.j.is_finite()) {
        return Err("objective overflow");
    }
    out.sort_by(|a, b| b.j.total_cmp(&a.j).then(a.id.cmp(&b.id)));
    Ok(out)
}

/// Percentile 95% CIs for A-B: mean, marginal median, marginal UCVaR, J.
/// 每次抽整行再重算锚——估计的是两个边际量之差，不是逐 seed 分位数。
/// 离线诊断用；不作为反复查看后仍有 95% 覆盖保证的淘汰规则。
#[allow(clippy::type_complexity)]
pub fn paired_ci(
    rows: &[&[f64]],
    c: Config,
    s: State,
    a: usize,
    b: usize,
    reps: usize,
    seed: u64,
) -> Result<[(f64, f64); 4]> {
    let base = rank(rows, c, s)?;
    if a == b || a.max(b) >= base.len() || !(200..=100_000).contains(&reps) {
        return Err("invalid bootstrap request");
    }
    let mut rng = StdRng::seed_from_u64(seed);
    let mut d: [Vec<f64>; 4] = std::array::from_fn(|_| Vec::with_capacity(reps));
    for _ in 0..reps {
        let r: Vec<_> = (0..rows.len())
            .map(|_| rows[rng.random_range(0..rows.len())])
            .collect();
        let mut v = rank(&r, c, s)?;
        v.sort_by_key(|x| x.id);
        let (x, y) = (&v[a], &v[b]);
        for (col, val) in d.iter_mut().zip([
            x.s.mean - y.s.mean,
            x.s.median - y.s.median,
            x.s.tail - y.s.tail,
            x.j - y.j,
        ]) {
            if !val.is_finite() {
                return Err("contrast overflow");
            }
            col.push(val)
        }
    }
    Ok(d.map(|mut v| {
        v.sort_by(f64::total_cmp);
        (v[reps.div_ceil(40) - 1], v[(39 * reps).div_ceil(40) - 1])
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired() {
        let r: &[&[f64]] = &[&[17., 10.], &[107., 100.], &[37., 30.]];
        assert_eq!(
            paired_ci(r, Config::default(), State::default(), 0, 1, 200, 7).unwrap(),
            [(7., 7.); 4]
        );
    }
}
