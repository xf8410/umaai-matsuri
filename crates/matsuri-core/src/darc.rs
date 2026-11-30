//! D-ARC 排序层。`rows[a][i]` 必须是动作 `a` 在第 `i` 个公共种子上的分数。
//!
//! 接入 `search.rs`：每局持有一个 `BaselineHistory` 和一个 `RunStats`。
//! 在每个决策点计算 `progress`：从开局到当前回合，按 luck 分段斜率累计的
//! 期望增分（每段斜率乘该段已经历的回合数；不能用当前段斜率乘总回合数）。
//! 在同一次历史锁内先 `history.z(turn, current_baseline, progress, cfg.min_history)`，
//! 再 `history.push(turn, current_baseline, progress)`。开局必须先记录真实起点。
//! `Gate.turn` 传入实际游戏回合，不用历史长度代替。
//!
//! 淘汰阶段可以多次调用 `rank`，但只在最终动作确定后调用一次
//! `RunStats::record`。比较的是同一动作空间中的最终动作与引擎均值首选。
//! 结束时打印 `RunStats`（实现了 `Display`），并可用 `over_triggered` 告警。
//! 本模块不打印、不持有全局计数器，也不按已用预算动态改变排序。

use serde::Deserialize;
use std::{collections::BTreeSet, fmt};

/// `[search.darc]`；缺省整段时关闭。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DarcConfig {
    pub enabled: bool,
    /// 上尾概率质量，(0, 1]。
    pub alpha: f64,
    /// 非零预算的上限，[0.15, 0.25]；关闭使用 enabled。
    pub lambda_max: f64,
    /// sigmoid 陡度和中点；硬门槛独立于这两个参数。
    pub k: f64,
    pub z0: f64,
    /// 挑战者免罚所需的最小配对中位增益（分），不是可容忍的损失。
    pub delta: f64,
    pub mu: f64,
    /// 估算残差样本标准差所需的不同历史回合数，含开局，不含当前回合。
    pub min_history: usize,
    pub min_turn: usize,
    pub z_trigger: f64,
    /// 触发回合占比的告警线；只用于诊断，可收紧但不能放宽到 30% 以上。
    pub max_trigger_ratio: f64,
}

impl Default for DarcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            alpha: 0.15,
            lambda_max: 0.20,
            k: 3.0,
            z0: 0.8,
            delta: 200.0,
            mu: 8.0,
            min_history: 3,
            min_turn: 24,
            z_trigger: 0.8,
            max_trigger_ratio: 0.30,
        }
    }
}

impl DarcConfig {
    /// 配置加载时调用。非法参数报错，不做静默截断。
    pub fn validate(&self) -> Result<(), String> {
        let checks = [
            (self.alpha > 0.0 && self.alpha <= 1.0, "alpha 必须在 (0,1]"),
            (
                self.lambda_max == 0.0 || (0.15..=0.25).contains(&self.lambda_max),
                if self.lambda_max > 0.0 && self.lambda_max < 0.15 {
                    "lambda_max 在 (0,0.15) 内无效；A1 对照请用 0"
                } else {
                    "lambda_max 必须为 0（A1 对照）或在 [0.15,0.25] 内"
                },
            ),
            (self.k.is_finite() && self.k > 0.0, "k 必须为正有限值"),
            (self.z0.is_finite(), "z0 必须有限"),
            (
                self.delta.is_finite() && self.delta >= 0.0,
                "delta 必须为非负有限值",
            ),
            (self.mu.is_finite() && self.mu >= 0.0, "mu 必须为非负有限值"),
            (self.min_history >= 2, "min_history 必须至少为 2"),
            (self.min_turn >= 24, "min_turn 不能早于 24"),
            (
                self.z_trigger.is_finite() && self.z_trigger >= 0.8,
                "z_trigger 必须有限且至少为 0.8",
            ),
            (
                self.max_trigger_ratio > 0.0 && self.max_trigger_ratio <= 0.30,
                "max_trigger_ratio 必须在 (0,0.30]",
            ),
        ];
        for (ok, msg) in checks {
            if !ok {
                return Err(format!("darc.{msg}"));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn lambda(&self, z: Option<f64>, gate: Gate) -> f64 {
        let Some(z) = z else { return 0.0 };
        if !self.enabled
            || !gate.open()
            || gate.turn < self.min_turn
            || !z.is_finite()
            || z < self.z_trigger
        {
            return 0.0;
        }
        let x = self.k * (z - self.z0);
        let e = (-x.abs()).exp();
        self.lambda_max
            * if x >= 0.0 {
                1.0 / (1.0 + e)
            } else {
                e / (1.0 + e)
            }
    }
}

/// `turn` 与配置的 `min_turn` 使用相同回合编号。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gate {
    pub turn: usize,
    pub obligation_pending: bool,
    pub checkpoint_tight: bool,
    pub ill: bool,
}

impl Gate {
    #[must_use]
    pub fn open(&self) -> bool {
        !(self.obligation_pending || self.checkpoint_tight || self.ill)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    pub mean: f64,
    pub median: f64,
    pub ucv: f64,
    pub n: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick {
    pub index: usize,
    pub stats: Stats,
    pub objective: f64,
    pub lambda: f64,
    pub mean_pick: usize,
}

/// Type 7 分位点；输入须已升序。
#[must_use]
pub fn quantile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() || p.is_nan() {
        return f64::NAN;
    }
    let h = (sorted.len() - 1) as f64 * p.clamp(0.0, 1.0);
    let lower = h.floor() as usize;
    let a = sorted[lower];
    let frac = h - lower as f64;
    if frac == 0.0 {
        return a;
    }
    let b = sorted[lower + 1];
    if frac == 0.5 {
        a.midpoint(b)
    } else if a.is_sign_negative() != b.is_sign_negative() {
        (1.0 - frac) * a + frac * b
    } else {
        a + (b - a) * frac
    }
}

/// 输入须已升序；边界样本仅按剩余质量计入。
#[must_use]
pub fn upper_tail_mean(sorted: &[f64], alpha: f64) -> f64 {
    if sorted.is_empty() || !(alpha > 0.0 && alpha <= 1.0) {
        return f64::NAN;
    }
    let w = 1.0 / sorted.len() as f64;
    if alpha <= w {
        return sorted[sorted.len() - 1];
    }
    let mut left = alpha;
    let mut acc = 0.0;
    let mut mass = 0.0;
    for &score in sorted.iter().rev() {
        if left <= 0.0 {
            break;
        }
        let take = w.min(left);
        acc += score * take;
        mass += take;
        left -= take;
    }
    acc / mass
}

#[must_use]
pub fn stats(scores: &[f64], alpha: f64) -> Option<Stats> {
    if scores.is_empty() || scores.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut sorted = scores.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let mean = scores.iter().sum::<f64>() / n as f64;
    let median = quantile(&sorted, 0.5);
    let ucv = upper_tail_mean(&sorted, alpha);
    (mean.is_finite() && median.is_finite() && ucv.is_finite()).then_some(Stats {
        mean,
        median,
        ucv,
        n,
    })
}

/// 输入或排序计算非法时整次返回 None。正预算下，参考动作固定为引擎首选；
/// 对每个挑战者按 `mu * max(0, delta - median(candidate_i - engine_i))`
/// 软罚。引擎首选不需要证明自己优于自己。
#[must_use]
pub fn rank(
    rows: &[Vec<f64>],
    engine_pick: usize,
    cfg: &DarcConfig,
    z: Option<f64>,
    gate: Gate,
) -> Option<Vec<Pick>> {
    let reference = rows.get(engine_pick)?;
    if reference.is_empty() || rows.iter().any(|row| row.len() != reference.len()) {
        return None;
    }
    let lambda = cfg.lambda(z, gate);
    let mut diffs = Vec::new();
    let mut picks = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let s = stats(row, cfg.alpha)?;
        let objective = if lambda == 0.0 {
            s.mean
        } else {
            let penalty = if index == engine_pick {
                0.0
            } else {
                diffs.clear();
                for (&a, &b) in row.iter().zip(reference) {
                    let d = a - b;
                    if !d.is_finite() {
                        return None;
                    }
                    diffs.push(d);
                }
                diffs.sort_unstable_by(f64::total_cmp);
                let shortfall = cfg.delta - quantile(&diffs, 0.5);
                if !shortfall.is_finite() {
                    return None;
                }
                cfg.mu * shortfall.max(0.0)
            };
            (1.0 - lambda) * s.mean + lambda * s.ucv - penalty
        };
        if !objective.is_finite() {
            return None;
        }
        picks.push(Pick {
            index,
            stats: s,
            objective,
            lambda,
            mean_pick: engine_pick,
        });
    }
    let ranked = if lambda == 0.0 {
        picks.swap(0, engine_pick);
        &mut picks[1..]
    } else {
        &mut picks[..]
    };
    ranked.sort_unstable_by(|a, b| {
        b.objective
            .partial_cmp(&a.objective)
            .expect("finite objectives")
            .then_with(|| (b.index == engine_pick).cmp(&(a.index == engine_pick)))
            .then_with(|| a.index.cmp(&b.index))
    });
    Some(picks)
}

#[must_use]
pub fn pick(
    rows: &[Vec<f64>],
    engine_pick: usize,
    cfg: &DarcConfig,
    z: Option<f64>,
    gate: Gate,
) -> Option<Pick> {
    rank(rows, engine_pick, cfg, z, gate)?.into_iter().next()
}

/// 一局一份。首条记录必须是开局；不会把历史点数当作已经过的回合数。
#[derive(Debug, Clone, Default)]
pub struct BaselineHistory {
    anchor: Option<(f64, f64)>,
    residuals: Vec<(usize, f64)>,
}

impl BaselineHistory {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.residuals.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.residuals.is_empty()
    }

    fn residual(&self, baseline: f64, progress: f64) -> Option<f64> {
        let (e0, p0) = self.anchor?;
        let d = (baseline - e0) - (progress - p0);
        d.is_finite().then_some(d)
    }

    /// `progress` 是截至 `turn` 的累计期望增分，不是当前段的斜率。
    /// 分母为本局严格早于当前回合的残差样本标准差；分子不再减历史均值。
    #[must_use]
    pub fn z(&self, turn: usize, baseline: f64, progress: f64, min_history: usize) -> Option<f64> {
        let d = self.residual(baseline, progress)?;
        let end = self.residuals.partition_point(|&(t, _)| t < turn);
        if end < min_history.max(2) {
            return None;
        }
        let prior = &self.residuals[..end];
        let n = end as f64;
        let mean = prior.iter().map(|&(_, v)| v).sum::<f64>() / n;
        let sd = (prior.iter().map(|&(_, v)| (v - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
        if !sd.is_finite() || sd <= 1e-9 {
            return None;
        }
        let z = d / sd;
        z.is_finite().then_some(z)
    }

    /// 记录每回合第一个有效基线；重复回合、乱序调用及非有限输入不写入。
    /// 开局缺失时调用方应停用该局历史，不能拿中途的点补作开局。
    pub fn push(&mut self, turn: usize, baseline: f64, progress: f64) {
        if !baseline.is_finite()
            || !progress.is_finite()
            || self.residuals.last().is_some_and(|&(t, _)| t >= turn)
        {
            return;
        }
        self.anchor.get_or_insert((baseline, progress));
        if let Some(d) = self.residual(baseline, progress) {
            self.residuals.push((turn, d));
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// 每局一个实例。健康参考区间为 5%-15%，不是强制配额。
#[derive(Debug, Clone, Default)]
pub struct RunStats {
    turns: BTreeSet<usize>,
    triggered: BTreeSet<usize>,
    decisions: usize,
    changed: usize,
    high_failure: usize,
    unknown_failure: usize,
}

impl RunStats {
    /// 每个实际决策点调用一次，包括关闭和回退。`triggered` 表示本决策
    /// 有实际采用的非零预算排序（含淘汰阶段）；整次回退按 false 记录。
    /// `changed` 比较最终动作与原引擎动作，不比较不同候选表的局部下标。
    /// `high_failure_training` 使用引擎的真实失败率判定：非训练传 Some(false)，
    /// 高失败率训练传 Some(true)，无法判定传 None，不把未知算作低风险。
    pub fn record(
        &mut self,
        turn: usize,
        triggered: bool,
        changed: bool,
        high_failure_training: Option<bool>,
    ) {
        self.turns.insert(turn);
        self.decisions += 1;
        if triggered {
            self.triggered.insert(turn);
        }
        if changed {
            self.changed += 1;
            match high_failure_training {
                Some(true) => self.high_failure += 1,
                None => self.unknown_failure += 1,
                Some(false) => {}
            }
        }
    }

    /// 分母为出现实际决策的不同回合数；无回合时返回 None。
    pub fn trigger_ratio(&self) -> Option<f64> {
        ratio(self.triggered.len(), self.turns.len())
    }

    pub fn change_ratio(&self) -> Option<f64> {
        ratio(self.changed, self.decisions)
    }

    /// 改判且风险可判定的决策中，最终选了高失败率训练的比例。
    pub fn high_failure_ratio(&self) -> Option<f64> {
        ratio(self.high_failure, self.changed - self.unknown_failure)
    }

    pub fn over_triggered(&self, cfg: &DarcConfig) -> bool {
        self.trigger_ratio()
            .is_some_and(|r| r > cfg.max_trigger_ratio)
    }
}

fn ratio(n: usize, d: usize) -> Option<f64> {
    (d != 0).then(|| n as f64 / d as f64)
}

impl fmt::Display for RunStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn fraction(n: usize, d: usize) -> String {
            match ratio(n, d) {
                Some(r) => format!("{n}/{d} ({:.1}%)", r * 100.0),
                None => format!("{n}/{d} (N/A)"),
            }
        }
        write!(
            f,
            "λ>0 回合={}，改判决策={}，改判中高失败率训练={}，改判风险未知={}",
            fraction(self.triggered.len(), self.turns.len()),
            fraction(self.changed, self.decisions),
            fraction(self.high_failure, self.changed - self.unknown_failure),
            self.unknown_failure
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> DarcConfig {
        DarcConfig {
            enabled: true,
            ..Default::default()
        }
    }

    fn gate(turn: usize) -> Gate {
        Gate {
            turn,
            ..Default::default()
        }
    }

    #[test]
    fn anchored_z_is_offset_invariant_and_uses_segment_progress() {
        for e0 in [100.0, 50_000.0] {
            let mut h = BaselineHistory::new();
            h.push(0, e0, 0.0);
            h.push(4, e0 + 42.0, 40.0);
            h.push(8, e0 + 64.0, 60.0);
            // 历史残差 [0, 2, 4]，样本标准差 2；当前残差 8。
            assert_eq!(h.z(10, e0 + 78.0, 70.0, 3), Some(4.0));
            h.push(10, e0 + 78.0, 70.0);
            h.push(10, e0 + 900.0, 70.0);
            assert_eq!(h.len(), 4);
            assert_eq!(h.z(10, e0 + 78.0, 70.0, 3), Some(4.0));
            h.clear();
            assert!(h.is_empty());
        }
    }

    #[test]
    fn no_z_without_history_or_variation() {
        let mut h = BaselineHistory::new();
        for t in 0..3 {
            assert_eq!(h.z(t, t as f64, t as f64, 3), None);
            h.push(t, t as f64, t as f64);
        }
        assert_eq!(h.z(3, 50.0, 3.0, 3), None);
    }

    #[test]
    fn turn_threshold_is_inclusive() {
        let c = DarcConfig {
            min_turn: 36,
            ..cfg()
        };
        assert_eq!(c.lambda(Some(99.0), gate(35)), 0.0);
        assert!(c.lambda(Some(0.8), gate(36)) > 0.0);
    }

    #[test]
    fn z_threshold_is_inclusive_and_safety_still_wins() {
        let c = cfg();
        for z in [None, Some(0.7999), Some(f64::NAN), Some(f64::INFINITY)] {
            assert_eq!(c.lambda(z, gate(24)), 0.0);
        }
        assert_eq!(c.lambda(Some(0.8), gate(24)), c.lambda_max / 2.0);
        assert_eq!(
            c.lambda(
                Some(2.0),
                Gate {
                    ill: true,
                    ..gate(24)
                }
            ),
            0.0
        );
    }

    #[test]
    fn paired_guard_sees_losses_hidden_by_identical_marginals() {
        // 全部逐对严格为负与两边中位数相同在数学上不相容。
        // 这里两边连边际分布都相同，但逐对差 [-1,-1,2] 的中位数严格为负。
        let rows = [vec![1.0, 2.0, 0.0], vec![0.0, 1.0, 2.0]];
        let c = DarcConfig {
            delta: 0.0,
            mu: 4.0,
            ..cfg()
        };
        let r = rank(&rows, 0, &c, Some(2.0), gate(24)).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].index, 0);
        assert_eq!(r[0].stats, r[1].stats);
        assert!((r[0].objective - r[1].objective - 4.0).abs() < 1e-12);
    }

    #[test]
    fn positive_delta_is_required_gain_but_penalty_is_soft() {
        let c = DarcConfig {
            delta: 2.0,
            mu: 1.0,
            ..cfg()
        };
        let rows = [vec![0.0; 3], vec![1.0, 1.0, 100.0], vec![2.0; 3]];
        let r = rank(&rows, 0, &c, Some(2.0), gate(24)).unwrap();
        assert_eq!(r[0].index, 1);
        let p = r[0];
        let raw = (1.0 - p.lambda) * p.stats.mean + p.lambda * p.stats.ucv;
        assert_eq!(p.objective, raw - 1.0);
        assert_eq!(r[1].objective, 2.0);
        assert_eq!(r[2].objective, 0.0);
    }

    #[test]
    fn trigger_warning_is_strict_and_counts_distinct_turns() {
        let mut s = RunStats::default();
        for t in 24..34 {
            s.record(t, t < 27, t == 24, Some(true));
        }
        s.record(24, true, true, Some(false));
        assert_eq!(s.trigger_ratio(), Some(0.30));
        assert!(!s.over_triggered(&cfg()));
        s.record(33, true, true, None);
        assert!(s.over_triggered(&cfg()));
        assert_eq!(s.trigger_ratio(), Some(0.40));
        assert_eq!(s.change_ratio(), Some(3.0 / 12.0));
        assert_eq!(s.high_failure_ratio(), Some(0.5));
    }

    #[test]
    fn zero_budget_pins_engine_and_preserves_original_sum_order() {
        let rows = [
            vec![0.25; 3],
            vec![1e16, -1e16, 1.0],
            vec![0.25; 3],
            vec![-1.0; 3],
        ];
        let r = rank(&rows, 3, &cfg(), Some(5.0), gate(23)).unwrap();
        assert_eq!(r.iter().map(|p| p.index).collect::<Vec<_>>(), [3, 1, 0, 2]);
        assert_eq!(r[1].objective, 1.0 / 3.0);
        assert!(
            r.iter()
                .all(|p| p.lambda == 0.0 && p.objective == p.stats.mean)
        );
    }

    #[test]
    fn invalid_input_falls_back_in_both_branches() {
        for z in [None, Some(2.0)] {
            for rows in [
                vec![],
                vec![vec![]],
                vec![vec![1.0], vec![2.0; 2]],
                vec![vec![1.0], vec![f64::NAN]],
                vec![vec![f64::INFINITY]],
            ] {
                assert!(rank(&rows, 0, &cfg(), z, gate(24)).is_none());
            }
            assert!(rank(&[vec![0.0]], 1, &cfg(), z, gate(24)).is_none());
        }
    }

    #[test]
    fn nonfinite_pair_or_objective_invalidates_entire_ranking() {
        let c = DarcConfig {
            delta: 0.0,
            mu: f64::MAX,
            ..cfg()
        };
        for rows in [[vec![2.0], vec![0.0]], [vec![f64::MAX], vec![-f64::MAX]]] {
            assert!(rank(&rows, 0, &c, Some(2.0), gate(24)).is_none());
            assert!(pick(&rows, 0, &c, None, gate(24)).is_some());
        }
    }

    #[test]
    fn quantile_and_fractional_tail_mass() {
        let v = [0.0, 10.0, 20.0, 30.0];
        assert_eq!(quantile(&v, 0.5), 15.0);
        assert_eq!(upper_tail_mean(&v, 0.1), 30.0);
        assert!((upper_tail_mean(&v, 0.375) - 10.0 / 0.375).abs() < 1e-12);
    }

    #[test]
    fn config_rejects_relaxed_limits() {
        assert!(cfg().validate().is_ok());
        for c in [
            DarcConfig {
                min_turn: 23,
                ..cfg()
            },
            DarcConfig {
                z_trigger: 0.79,
                ..cfg()
            },
            DarcConfig {
                lambda_max: 0.4,
                ..cfg()
            },
            DarcConfig {
                max_trigger_ratio: 0.31,
                ..cfg()
            },
            DarcConfig {
                alpha: f64::NAN,
                ..cfg()
            },
            DarcConfig {
                min_history: 1,
                ..cfg()
            },
        ] {
            assert!(c.validate().is_err());
        }
    }
}
