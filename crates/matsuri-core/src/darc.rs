//! D-ARC 排序层：中位数锚定的非对称风险约束（Distributional Asymmetric Risk-Constrained Control）
//!
//! 设计文档：`docs/darc.md`。本模块只做**一件事**——把「候选 × 配对 CRN 原始分」
//! 换成排序分，替换引擎的 `weighted_mean(argmax)`；它不碰模拟器、不碰随机流、
//! 不碰 rollout 策略，因此可以在同一批搜索输出上做严格的 A/B。
//!
//! ```text
//! 配对样本 → Stats{mean, median, ucv(α)} → λ(z_t) 门控 → 目标 J（λ=0 走引擎首选）
//! J = (1−λ)·mean + λ·UCVaR_α − μ·max(0, best_median − median − δ)   (λ > 0)
//! ```
//!
//! 三条口径纪律（改动前先读）：
//!
//! 1. **`λ = 0` 必须等于 `mean` 排序**：此时目标函数直接返回引擎首选，罚项不参与，
//!    否则「关掉风险预算 = 基线」这条等价性不成立，A/B 无法归因。
//! 2. **`UCVaR_α` 是最高 `α` 概率质量上的条件均值**（按质量加权，边界样本按比例取），
//!    不是「取分位数以上的样本直接平均」——样本少时后者会被单个极值主导。
//! 3. **中位数差只产生软罚，不淘汰候选**：`μ·max(0, best_median − median − δ)` 就是公式的整项；
//!    是否容忍越界由 `μ` 与上尾收益的相对大小决定，排序器不做额外硬过滤。
//! 4. **目标函数严格按分段定义**（评审 #2 的公式）：
//!    ```text
//!    J = E[Z],                                              λ(s_t) = 0
//!    J = (1−λ)E[Z] + λ·UCVaR_α − μ·max(0, Q*0.5 − Q0.5 − δ),  λ(s_t) > 0
//!    ```
//!    `λ = 0` 时罚项不存在，直接早返回引擎均值 argmax（不做分布比较），
//!    否则「偏态动作均值更高、中位数略低」会被罚项改写选择，等价性失效。
//!    判据是精确的 `λ == 0`（门控关闭 / `lambda_max = 0` / 无 `z` 时直接返回 0.0）；
//!    sigmoid 深负尾部给出的 `1e-66` 量级仍是 `λ > 0`，进入第二支，由罚项自身收敛，不另设死区。

use serde::Deserialize;

/// D-ARC 排序配置（`matsuri_config [search.darc]`；缺省整段 = 关闭）
///
/// 关闭时排序仍是引擎 `weighted_mean(argmax)`，逐位不变。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DarcConfig {
    /// 是否用 D-ARC 排序替换均值排序（`false` = 完全走引擎口径）
    pub enabled: bool,
    /// 上尾质量 `α`：`UCVaR_α` 取最高 `α` 概率质量上的条件均值（建议 0.10–0.20）
    pub alpha: f64,
    /// 风险预算上限 `λ_max`（`λ = λ_max·sigmoid(k·(z−z0))·g_safe`）
    pub lambda_max: f64,
    /// 门控陡度 `k`
    pub k: f64,
    /// 门控中点 `z0`：`z = z0` 时开一半风险预算
    pub z0: f64,
    /// 中位数护栏容差 `δ`（分）：允许比最优稳健候选低多少中位数
    pub delta: f64,
    /// 护栏软罚系数 `μ`
    pub mu: f64,
    /// 计算 `z_t` 所需的最少历史决策数（不足时 `z = None` → `λ = 0`）
    pub min_history: usize,
}

impl Default for DarcConfig {
    /// 缺省值 = 关闭 + 设计文档建议档（`α=0.15, λ_max=0.4, k=3, z0=0.5, δ=200, μ=8`）
    fn default() -> Self {
        Self {
            enabled: false,
            alpha: 0.15,
            lambda_max: 0.4,
            k: 3.0,
            z0: 0.5,
            delta: 200.0,
            mu: 8.0,
            min_history: 3,
        }
    }
}

impl DarcConfig {
    /// 校验参数域；非法即报错（不静默降级，避免线上用错档还不知道）
    pub fn validate(&self) -> Result<(), String> {
        if !self.alpha.is_finite() || self.alpha <= 0.0 || self.alpha > 1.0 {
            return Err(format!("darc.alpha 必须落在 (0,1]，实际 {}", self.alpha));
        }
        if !(0.0..=1.0).contains(&self.lambda_max) {
            return Err(format!(
                "darc.lambda_max 必须落在 [0,1]，实际 {}",
                self.lambda_max
            ));
        }
        if !self.k.is_finite() || self.k <= 0.0 {
            return Err(format!("darc.k 必须为正有限值，实际 {}", self.k));
        }
        if !self.z0.is_finite() {
            return Err(format!("darc.z0 必须有限，实际 {}", self.z0));
        }
        if !self.delta.is_finite() || self.delta < 0.0 {
            return Err(format!("darc.delta 必须为非负有限值，实际 {}", self.delta));
        }
        if !self.mu.is_finite() || self.mu < 0.0 {
            return Err(format!("darc.mu 必须为非负有限值，实际 {}", self.mu));
        }
        if self.min_history < 2 {
            return Err(format!(
                "darc.min_history 至少 2（样本标准差需要两个点），实际 {}",
                self.min_history
            ));
        }
        Ok(())
    }

    /// 风险预算 `λ = λ_max · sigmoid(k·(z − z0)) · g_safe`
    ///
    /// `z` 为 `None`（首回合 / 历史不足 / 基线无波动）或安全门关闭时返回 0：
    /// 此时策略退化为纯均值排序，中位数与均值回归不受影响。
    #[must_use]
    pub fn lambda(&self, z: Option<f64>, gate: Gate) -> f64 {
        let (Some(z), true) = (z, gate.open()) else {
            return 0.0;
        };
        if !z.is_finite() || self.lambda_max <= 0.0 {
            return 0.0;
        }
        // 溢出安全的形式：|x| 上取 exp，负半轴用 e/(1+e)，不出现 inf/inf
        let x = self.k * (z - self.z0);
        let e = (-x.abs()).exp();
        let sigmoid = if x >= 0.0 {
            1.0 / (1.0 + e)
        } else {
            e / (1.0 + e)
        };
        self.lambda_max * sigmoid
    }
}

/// 安全门控 `g_safe` 的输入（三项任一为真 → 风险预算归零）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gate {
    /// 本回合存在义务赛（自选赛截止 / 强制参赛）：不搏命
    pub obligation_pending: bool,
    /// 下一次発表会 / 本番的达标余量已耗尽（`need_act_num` 个演目未达 `need_act_level`）
    pub checkpoint_tight: bool,
    /// 身上带异常状态（本仓首版未接，见 `docs/darc.md` 待接项）
    pub ill: bool,
}

impl Gate {
    /// 安全门是否打开（`true` 才允许非零风险预算）
    #[must_use]
    pub fn open(&self) -> bool {
        !(self.obligation_pending || self.checkpoint_tight || self.ill)
    }
}

/// 一个候选在配对样本上的分布摘要
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    /// 配对样本均值（与引擎 `weighted_mean(0)` 同口径的样本均值）
    pub mean: f64,
    /// 配对样本中位数（P50）
    pub median: f64,
    /// 上尾条件均值 `UCVaR_α`（最高 `α` 概率质量上的加权平均）
    pub ucv: f64,
    /// 样本数
    pub n: usize,
}

/// 排序结果（`chosen` 供调用方写诊断日志，不在生产路径上分配）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pick {
    /// 中选候选下标
    pub index: usize,
    /// 中选候选的分布摘要
    pub stats: Stats,
    /// 中选候选的目标值 `J`
    pub objective: f64,
    /// 本次使用的 `λ`
    pub lambda: f64,
    /// 引擎均值排序会选的候选（用于「D-ARC 是否翻盘」的诊断）
    pub mean_pick: usize,
}

/// 线性插值分位点（`type 7`，与常用统计软件一致）
///
/// `sorted` 必须已升序；`p ∈ [0,1]`。空切片返回 `NaN`（调用方先判空）。
#[must_use]
pub fn quantile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let p = p.clamp(0.0, 1.0);
    let h = (sorted.len() - 1) as f64 * p;
    let lower = h.floor() as usize;
    let upper = (lower + 1).min(sorted.len() - 1);
    let frac = h - lower as f64;
    if frac == 0.0 {
        sorted[lower]
    } else if frac == 0.5 {
        sorted[lower].midpoint(sorted[upper])
    } else if sorted[lower].is_sign_negative() != sorted[upper].is_sign_negative() {
        (1.0 - frac) * sorted[lower] + frac * sorted[upper]
    } else {
        sorted[lower] + (sorted[upper] - sorted[lower]) * frac
    }
}

/// 上尾条件均值：从最高分开始按质量 `1/n` 累加到 `α`，边界样本按剩余质量比例计入
///
/// `sorted` 必须已升序且非空；`alpha ∈ (0,1]`。这是「最高 `α` 概率质量」的实现，
/// 理论上覆盖最高的 `ceil(α·n)` 个样本；`α·n <= 1` 时结果就是最大值。
#[must_use]
pub fn upper_tail_mean(sorted: &[f64], alpha: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let n = sorted.len();
    let w = 1.0 / n as f64;
    if alpha > 0.0 && alpha <= w {
        return sorted[n - 1];
    }
    let mut left = alpha.clamp(0.0, 1.0);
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
    if mass > 0.0 {
        acc / mass
    } else {
        sorted[n - 1]
    }
}

/// 计算一个候选的分布摘要；`scores` 为同一批配对种子的终局分
#[must_use]
pub fn stats(scores: &[f64], alpha: f64) -> Option<Stats> {
    if scores.is_empty() || scores.iter().any(|s| !s.is_finite()) {
        return None;
    }
    let mut sorted = scores.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let mean = scores.iter().sum::<f64>() / n as f64;
    let median = quantile(&sorted, 0.5);
    let ucv = upper_tail_mean(&sorted, alpha);
    if !mean.is_finite() || !median.is_finite() || !ucv.is_finite() {
        return None;
    }
    Some(Stats {
        mean,
        median,
        ucv,
        n,
    })
}

/// 按 D-ARC 目标选一个候选
///
/// - `rows[i]` = 候选 `i` 在**同一批配对种子**上的终局分（各候选等长、且已剔除不完整行）；
/// - `engine_pick` = 引擎均值排序的选择，只在目标值并列时用于打破平局；
/// - 返回 `None` = 样本不可用（空 / 不等长 / 含非有限值），调用方应回落到 `engine_pick`。
///
/// `λ = 0` 分支直接返回 `engine_pick`（目标值 = 该候选的样本均值，动作下标与引擎一致）；
/// 罚项只存在于 `λ > 0` 分支，不存在「风险预算关了但罚项还在扣」的路径。
/// 注意：这里保证的是**动作下标相同**；`objective` 是按原始样本累加的诊断值，
/// 不宣称与引擎内部归约顺序逐位一致。
#[must_use]
pub fn pick(
    rows: &[Vec<f64>],
    engine_pick: usize,
    cfg: &DarcConfig,
    z: Option<f64>,
    gate: Gate,
) -> Option<Pick> {
    if engine_pick >= rows.len() || rows[0].is_empty() {
        return None;
    }
    let n = rows[0].len();
    if rows
        .iter()
        .any(|r| r.len() != n || r.iter().any(|v| !v.is_finite()))
    {
        return None;
    }
    let lambda = if cfg.enabled {
        cfg.lambda(z, gate)
    } else {
        0.0
    };
    // λ = 0 分支：J = E[Z]，直接返回引擎均值 argmax，逐位与基线一致。
    // 这里必须早返回而不是"把两项都乘 0"：先算再乘会引入重排/舍入差，A1 对照立刻失真。
    if lambda == 0.0 {
        let index = engine_pick;
        let selected = stats(&rows[index], cfg.alpha)?;
        return Some(Pick {
            index,
            stats: selected,
            objective: selected.mean,
            lambda: 0.0,
            mean_pick: engine_pick,
        });
    }
    // λ > 0 分支：中位数差只产生软罚，不淘汰候选（公式里没有硬过滤）
    let stats: Vec<Stats> = rows
        .iter()
        .map(|r| stats(r, cfg.alpha))
        .collect::<Option<Vec<_>>>()?;
    let best_median = stats
        .iter()
        .map(|s| s.median)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut best: Option<(usize, f64)> = None;
    for (index, s) in stats.iter().enumerate() {
        let penalty = cfg.mu * (best_median - s.median - cfg.delta).max(0.0);
        let objective = (1.0 - lambda) * s.mean + lambda * s.ucv - penalty;
        if !objective.is_finite() {
            return None;
        }
        let better = match best {
            None => true,
            Some((prev_index, prev)) => {
                if objective > prev {
                    true
                } else if objective < prev {
                    false
                } else {
                    index == engine_pick && prev_index != engine_pick
                }
            }
        };
        if better {
            best = Some((index, objective));
        }
    }
    let (index, objective) = best?;
    Some(Pick {
        index,
        stats: stats[index],
        objective,
        lambda,
        mean_pick: engine_pick,
    })
}

/// 跨回合基线历史：给出「本回合相对自身历史」的标准化偏离 `z_t`
///
/// `z_t = (V_t − mean(历史)) / sd(历史)`，历史为空 / 点数不足 / 标准差为 0 时返回 `None`
/// （→ `λ = 0`）。用**同一局内的历史基线**而不是外部常数表，保证与打分口径同分制。
#[derive(Debug, Clone, Default)]
pub struct BaselineHistory {
    values: Vec<f64>,
}

impl BaselineHistory {
    /// 空历史
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 已记录的点数
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// 是否还没有任何历史
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// 计算 `z_t`（**不含**调用方随后 `push` 的当前值）
    ///
    /// 样本标准差（`n−1` 分母）；标准差小于 1e-9 视为「无波动」返回 `None`。
    #[must_use]
    pub fn z(&self, current: f64, min_history: usize) -> Option<f64> {
        if !current.is_finite() || self.values.len() < min_history.max(2) {
            return None;
        }
        let n = self.values.len() as f64;
        let mean = self.values.iter().sum::<f64>() / n;
        let var = self.values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let sd = var.sqrt();
        if !sd.is_finite() || sd <= 1e-9 {
            return None;
        }
        let z = (current - mean) / sd;
        z.is_finite().then_some(z)
    }

    /// 追加一个基线点（一般 = 本回合各候选按样本数加权的均值）
    pub fn push(&mut self, current: f64) {
        if current.is_finite() {
            self.values.push(current);
        }
    }

    /// 清空（换局 / 换种子重跑时调用）
    pub fn clear(&mut self) {
        self.values.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> DarcConfig {
        DarcConfig {
            enabled: true,
            ..DarcConfig::default()
        }
    }

    #[test]
    fn invalid_config_rejected() {
        let mut c = cfg();
        c.alpha = 0.0;
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.min_history = 1;
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.delta = -1.0;
        assert!(c.validate().is_err());
        assert!(cfg().validate().is_ok());
    }

    #[test]
    fn lambda_zero_on_closed_gate_or_missing_z() {
        let c = cfg();
        let gate = Gate {
            obligation_pending: true,
            ..Gate::default()
        };
        assert_eq!(c.lambda(Some(5.0), gate), 0.0);
        assert_eq!(c.lambda(None, Gate::default()), 0.0);
        // z = z0 时恰为 λ_max / 2
        let half = c.lambda(Some(0.5), Gate::default());
        assert!((half - 0.2).abs() < 1e-12, "half = {half}");
        // z 远高于 z0 时收敛到 λ_max
        assert!(c.lambda(Some(50.0), Gate::default()) > 0.39);
        // 溢出安全：z 取到 f64 量级也不产生 NaN / inf
        assert!(c.lambda(Some(1e300), Gate::default()).is_finite());
    }

    #[test]
    fn quantile_matches_type7() {
        let v = [10.0, 20.0, 30.0, 40.0];
        assert!((quantile(&v, 0.5) - 25.0).abs() < 1e-12);
        assert!((quantile(&v, 0.0) - 10.0).abs() < 1e-12);
        assert!((quantile(&v, 1.0) - 40.0).abs() < 1e-12);
        // h = 3 × 0.9 = 2.7 → 30 + 0.7 × 10
        assert!((quantile(&v, 0.9) - 37.0).abs() < 1e-12);
        // 单点不改变中位数
        assert!((quantile(&[0.0, 0.0, 1000.0], 0.5) - 0.0).abs() < 1e-12);
    }

    #[test]
    fn tail_uses_mass_not_threshold() {
        // α = 0.15, n = 10 → 覆盖 1 + 0.5 个样本：最高 0.1 权 + 次高 0.05 权
        let mut v: Vec<f64> = (0..9).map(|i| f64::from(i) * 10.0).collect();
        v.push(1000.0);
        let ucv = upper_tail_mean(&v, 0.15);
        assert!((ucv - 104.0 / 0.15).abs() < 1e-9, "ucv = {ucv}");
        // 最高分翻倍时上尾不会翻倍（质量加权吸收单点）
        let mut w = v.clone();
        w[9] = 2000.0;
        assert!((upper_tail_mean(&w, 0.15) - 204.0 / 0.15).abs() < 1e-9);
        // α·n <= 1 时直接取最大值
        assert_eq!(upper_tail_mean(&w, 0.05), 2000.0);
        // α = 1 退化为全样本均值
        let mean: f64 = v.iter().sum::<f64>() / v.len() as f64;
        assert!((upper_tail_mean(&v, 1.0) - mean).abs() < 1e-9);
    }

    #[test]
    fn lambda_zero_defers_to_engine_pick() {
        let c = DarcConfig {
            lambda_max: 0.0,
            ..cfg()
        };
        // 候选 0 均值 110 > 候选 1 均值 103.33；引擎均值 argmax = 0
        let rows = vec![vec![100.0, 110.0, 120.0], vec![80.0, 100.0, 130.0]];
        let p = pick(&rows, 0, &c, Some(10.0), Gate::default()).expect("pick");
        assert_eq!(p.lambda, 0.0);
        assert_eq!(p.index, 0, "λ=0 必须原样交给引擎均值 argmax");
        assert!((p.objective - 110.0).abs() < 1e-12);
    }

    #[test]
    fn lambda_zero_is_pure_mean_even_with_skew() {
        // 评审 #2 的回归测试：偏态动作均值更高、中位数低 300 分（> δ=200）。
        // 候选 1 均值 433.33 > 候选 0 均值 400，引擎 argmax = 1。
        let rows = vec![vec![400.0, 400.0, 400.0], vec![100.0, 100.0, 1100.0]];
        let off = DarcConfig {
            lambda_max: 0.0,
            ..cfg()
        };
        let zero = pick(&rows, 1, &off, Some(99.0), Gate::default()).expect("pick");
        assert_eq!(zero.lambda, 0.0);
        assert_eq!(zero.index, 1, "λ=0 时罚项/护栏都不得生效");
        assert!(
            (zero.objective - 1300.0 / 3.0).abs() < 1e-9,
            "objective = {}",
            zero.objective
        );
        // λ 打开后同一条偏态动作因扣罚而落后（不是被过滤）
        let on = pick(&rows, 1, &cfg(), Some(99.0), Gate::default()).expect("pick");
        assert!(on.lambda > 0.0);
        assert_eq!(on.index, 0, "低中位数搏命必须被护栏剔除");
    }

    #[test]
    fn positive_budget_still_activates_penalty() {
        // 深负尾仍给出严格正的 lambda：进 λ > 0 分支，罚项生效（没有死区）
        let c = cfg();
        let tiny = c.lambda(Some(-50.0), Gate::default());
        assert!(tiny > 0.0, "lambda = {tiny}");
        assert!(tiny < 1e-9);
        let rows = vec![vec![400.0, 400.0, 400.0], vec![100.0, 100.0, 1100.0]];
        let p = pick(&rows, 1, &c, Some(-50.0), Gate::default()).expect("pick");
        assert!(p.lambda > 0.0);
        assert_eq!(
            p.index, 0,
            "极小 lambda 下罚项仍把低中位数候选压到均值冠军之下"
        );
    }

    #[test]
    fn low_median_can_win_after_paying_penalty() {
        let c = cfg();
        // 候选 1：均值 3036.67、中位数 100（比候选 0 的 400 低 300 > δ=200）、上尾 9000
        // J1 = 0.6×3036.67 + 0.4×9000 − 8×100 = 4622，仍高于候选 0 的 400
        let rows = vec![vec![400.0, 400.0, 400.0], vec![10.0, 100.0, 9000.0]];
        let p = pick(&rows, 1, &c, Some(99.0), Gate::default()).expect("pick");
        assert!(p.lambda > 0.39);
        assert_eq!(p.index, 1, "中位数差只扣分，不淘汰");
        assert!((p.objective - 4622.0).abs() < 1e-9);
    }

    #[test]
    fn within_delta_has_no_penalty() {
        // 中位数差在 δ 以内的候选罚项为 0；这条只验证容差内不扣分，不是「所有候选恒无罚」
        let c = cfg();
        let rows = vec![vec![400.0, 400.0, 400.0], vec![250.0, 300.0, 350.0]];
        let p = pick(&rows, 0, &c, Some(99.0), Gate::default()).expect("pick");
        let penalty = c.mu * (400.0 - p.stats.median - c.delta).max(0.0);
        assert_eq!(penalty, 0.0);
        let expected = (1.0 - p.lambda) * p.stats.mean + p.lambda * p.stats.ucv;
        assert!((p.objective - expected).abs() < 1e-9);
    }

    #[test]
    fn tail_candidate_wins_when_guard_passes() {
        let c = cfg();
        // 两者中位数相同（都 100），候选 1 右尾更厚 → λ>0 时目标更高
        let rows = vec![vec![100.0, 100.0, 100.0], vec![0.0, 100.0, 400.0]];
        let p = pick(&rows, 0, &c, Some(99.0), Gate::default()).expect("pick");
        assert_eq!(p.index, 1);
    }

    #[test]
    fn ragged_or_invalid_rows_fall_back() {
        let c = cfg();
        assert!(pick(&[], 0, &c, None, Gate::default()).is_none());
        assert!(pick(&[vec![1.0], vec![1.0, 2.0]], 0, &c, None, Gate::default()).is_none());
        assert!(pick(&[vec![f64::NAN]], 0, &c, None, Gate::default()).is_none());
        assert!(pick(&[Vec::new()], 0, &c, None, Gate::default()).is_none());
    }

    #[test]
    fn tie_prefers_engine_pick() {
        let c = cfg();
        let rows = vec![vec![10.0, 10.0, 10.0], vec![10.0, 10.0, 10.0]];
        let p = pick(&rows, 1, &c, Some(c.z0), Gate::default()).expect("pick");
        assert!(p.lambda > 0.0);
        assert_eq!(p.index, 1);
    }

    #[test]
    fn history_z_requires_variation() {
        let mut h = BaselineHistory::new();
        assert_eq!(h.z(100.0, 3), None);
        h.push(100.0);
        h.push(100.0);
        h.push(100.0);
        assert_eq!(h.z(100.0, 3), None, "标准差 0 时 z 无定义");
        h.push(140.0);
        // 历史 [100,100,100,140]：mean 110、样本 sd 20 → z = 1.5
        let z = h.z(140.0, 3).expect("z");
        assert!((z - 1.5).abs() < 1e-9, "z = {z}");
        h.clear();
        assert!(h.is_empty());
    }

    #[test]
    fn stats_rejects_nan_sample() {
        assert!(stats(&[1.0, f64::INFINITY], 0.15).is_none());
        let s = stats(&[0.0, 10.0], 0.5).expect("stats");
        assert_eq!(s.n, 2);
        assert!((s.median - 5.0).abs() < 1e-12);
    }
}
