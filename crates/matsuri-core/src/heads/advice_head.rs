//! 轻量教诲宏观排序头（Macro Advice Head v3）：纯栈上 `f32` 前向推理（`48 → 32 → 1` ReLU MLP）
//!
//! 仅对 5 演目 × 5 教诲槽共 25 个 `(act, source)` 槽位对计算非线性打分矩阵，120 个排列的最终分由
//! 5 槽相加得到。采用「全局 `G(7)` 1 次 + 演目 `A(14)` 5 次 + 稀疏槽效 `E(15)` 25 次零跳过」
//! 三级预计算，0 次堆分配。v3 新增 12 维效果×演目交互预乘特征（见
//! [`extract_interaction_features`]）：v2 把效果侧与演目侧分开喂 MLP，`is_wit×keiko_drop`
//! / `deyilv×cards` 等乘性门控只能靠分布对照自学，边际估平后 501/201 被残差槽停车
//! （OTHER-BUGS 一）；交互维把门控焊进特征。旧 v2 权重以交互列零填充迁移为 v3，
//! 函数与 v2 逐位等价，交互列待重训填充——迁移本身不宣称任何收益。
//! 权重文件与 `distilled_{darc,apex}.toml` 同风格，置于数据根 `advice_head_{darc,apex}.toml`（按搜索方案加载）。

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::advice_effect::AdviceSlotEffect;

/// D-ARC 搜索方案的教诲宏观排序头文件名（与 `matsuri_config.toml` 同目录；存在才加载）
pub const ADVICE_HEAD_DARC_FILE: &str = "advice_head_darc.toml";

/// APEX（默认）搜索方案的冲顶教诲宏观排序头文件名（与 `matsuri_config.toml` 同目录；开启 APEX 时加载）
pub const ADVICE_HEAD_APEX_FILE: &str = "advice_head_apex.toml";

/// 当前教诲宏观排序头权重格式版本号
pub const ADVICE_HEAD_VERSION: u32 = 3;

/// 槽效果子特征维度（去除了 801 死维与 `status_limit` 共线维，剩余 15 维）
pub const ADVICE_EFFECT_DIM: usize = 15;

/// 演目上下文子特征维度（同一 `act` 下 5 个 `source` 共享）
pub const ADVICE_ACT_DIM: usize = 14;

/// 全局窗口与技能池经济子特征维度（同一教诲窗口 25 格共享，每窗仅预计算 1 次）
pub const ADVICE_GLOBAL_DIM: usize = 7;

/// 效果×演目交互预乘子特征维度（v3 新增，逐维定义见 [`extract_interaction_features`]）
pub const ADVICE_INTER_DIM: usize = 12;

/// 单个 `(act, source)` 槽位对的无量纲输入特征总维度（`15 + 14 + 7 + 12 = 48`）
pub const ADVICE_FEAT_DIM: usize =
    ADVICE_EFFECT_DIM + ADVICE_ACT_DIM + ADVICE_GLOBAL_DIM + ADVICE_INTER_DIM;

/// 隐藏层宽度（总参数 `48×32 + 32 + 32 + 1 = 1,601`）
pub const ADVICE_HIDDEN_DIM: usize = 32;

/// 单个教诲窗口共享的全局与技能池经济输入（每窗口构造 1 次）
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdviceGlobalInputs {
    /// 当前回合（0–77）
    pub(crate) turn: i32,
    /// 距下一教诲窗口或终局的窗口跨度回合数
    pub(crate) horizon: f64,
    /// 窗口内的合宿回合数
    pub(crate) camp_turns: f64,
    /// 当前窗口是否覆盖 URA 决赛（T59 起为 `true`）
    pub(crate) ura_flag: bool,
    /// 两段凹技能池饱和度 `(skill_pt / C_max).clamp(0.0, 1.5)`
    pub(crate) pt_sat: f32,
    /// 折扣均级饱和度 `(h_bar / 5.0).clamp(0.0, 1.0)`
    pub(crate) hint_sat: f32,
    /// 切折扣归一化（无 `0.0` / 小切 `0.4` / 切者 `1.0`）
    pub(crate) qie_norm: f32,
}

/// 单个演目的物理与相对上下文输入（同一 `act` 的 5 个槽共享）
#[derive(Debug, Clone, Copy)]
pub(crate) struct AdviceActInputs {
    /// 当前演目 Lv（1–10）
    pub(crate) act_level: i32,
    /// 当前演目槽进度（0–5）
    pub(crate) act_gauge: i32,
    /// 该演目在窗口生效回合的担当总人数（卡 + 嘉宾；W4 已按 T48 纳入第 2 批神驹）
    pub(crate) persons: f64,
    /// 该演目当前在场的编组支援卡人数
    pub(crate) cards: f64,
    /// 该演目编组卡平均牵绊（0–100）
    pub(crate) avg_friend: f64,
    /// 该演目对应主属性的真实剩余上限占比 `(limit - status).max(0) / limit`（顶满精确为 `0.0`）
    pub(crate) rem_ratio: f64,
    /// 该演目距下一未结算检查点门槛的等级缺口（≥0；W2/W4 已对准下一检查点）
    pub(crate) act_cp_gap: i32,
    /// 是否智力回体位（`act == 4`）
    pub(crate) is_wit: bool,
    /// 该演目在场担当人数占全队总人数的比例
    pub(crate) persons_share: f64,
    /// 该演目未满 80 牵绊的编组支援卡人数
    pub(crate) unbonded_cards: f64,
    /// 该演目本职匹配（`card_type == act`）的编组支援卡人数
    pub(crate) native_cards: f64,
    /// 相对全队最低演目的等级差 `(act_level - min_level) / 5.0`
    pub(crate) act_level_rel: f64,
    /// 相对全队平均剩余上限占比的差 `rem_ratio - mean_rem_ratio`
    pub(crate) headroom_rel: f64,
    /// 当前主属性绝对水位 `five_status[act] / 3200.0`
    pub(crate) status_norm: f64,
}

/// 提取槽效果子特征（15 维；`camp_active = camp_turns > 0.0` 门控合宿分身）
#[inline]
#[must_use]
pub(crate) fn extract_effect_features(
    e: &AdviceSlotEffect,
    camp_active: bool,
) -> [f32; ADVICE_EFFECT_DIM] {
    let fail_cover = e
        .fail_vital_threshold
        .map_or(0.0, |t| (1.0 - f64::from(t) / 50.0).clamp(0.1, 1.0));
    [
        f64::from(e.main_gain) as f32 / 25.0,
        f64::from(e.non_friend_training_effect) as f32 / 40.0,
        f64::from(e.dual_sub_gain) as f32 / 25.0,
        f64::from(e.deyilv) as f32 / 50.0,
        f64::from(e.hint_rate) as f32 / 80.0,
        f64::from(e.keiko_main_bonus) as f32 / 15.0,
        f64::from(e.keiko_training_effect) as f32 / 15.0,
        f64::from(e.keiko_vital_cost_drop) as f32 / 15.0,
        f64::from(e.keiko_friendship) as f32 / 10.0,
        f64::from(e.keiko_hint_level) as f32,
        f64::from(e.relationship_gain) as f32 / 3.0,
        if camp_active {
            f64::from(e.camp_extra_person) as f32
        } else {
            0.0
        },
        f64::from(e.kensan_rate) as f32 / 80.0,
        if e.support_assist { 1.0 } else { 0.0 },
        fail_cover as f32,
    ]
}

/// 提取演目物理与相对上下文子特征（14 维，同一演目下 5 个教诲槽复用）
#[inline]
#[must_use]
pub(crate) fn extract_act_features(inp: &AdviceActInputs) -> [f32; ADVICE_ACT_DIM] {
    [
        f64::from(inp.act_level) as f32 / 10.0,
        inp.persons as f32 / 5.0,
        inp.cards as f32 / 3.0,
        inp.avg_friend as f32 / 100.0,
        inp.rem_ratio as f32,
        f64::from(inp.act_cp_gap.max(0)) as f32 / 5.0,
        f64::from(inp.act_gauge.max(0)) as f32 / 5.0,
        if inp.is_wit { 1.0 } else { 0.0 },
        inp.persons_share as f32,
        inp.unbonded_cards as f32 / 2.0,
        inp.native_cards as f32 / 2.0,
        inp.act_level_rel as f32,
        inp.headroom_rel as f32,
        inp.status_norm as f32,
    ]
}

/// 提取全局窗口与技能池经济子特征（7 维，整窗 25 格共享）
#[inline]
#[must_use]
pub(crate) fn extract_global_features(inp: &AdviceGlobalInputs) -> [f32; ADVICE_GLOBAL_DIM] {
    [
        f64::from(inp.turn.max(0)) as f32 / 77.0,
        inp.horizon as f32 / 18.0,
        inp.camp_turns as f32 / 4.0,
        if inp.ura_flag { 1.0 } else { 0.0 },
        inp.pt_sat,
        inp.hint_sat,
        inp.qie_norm,
    ]
}

/// 提取效果×演目交互预乘子特征（12 维，v3 新增；输入为已归一化的效果/演目特征）
///
/// 逐维（`eff` 下标见 [`extract_effect_features`]、`act` 下标见 [`extract_act_features`]）：
/// 0 `keiko_vital_cost_drop × (1-is_wit)`：501 在负体力稽古位的真实收益通道；
/// 1 `keiko_vital_cost_drop × is_wit`：501 落智力位停车形态（本演目零、仅跨演目溢出）；
/// 2 `deyilv × native_cards`：201 得意率只抬本职卡落位；
/// 3 `deyilv × [cards==0]`：201 落 0 编组卡真零形态；
/// 4 `hint_rate × unbonded_cards`：301 红点只对未满羁绊卡有边际；
/// 5 `hint_rate × [cards==0]`：301 落 0 卡真零形态；
/// 6 `relationship_gain × unbonded_cards`：101 絆增益饱和门控；
/// 7 `main_gain × rem_ratio`：601 主增益吃剩余上限余量（近顶浪费）；
/// 8 `keiko_main_bonus × persons_share`：稽古类收益随担当份额；
/// 9 `fail_cover × is_wit`：901 免失败落智力位近零形态（501 同型）；
/// 10 `kensan_rate × persons_share`：701 研习兑现随担当在场份额；
/// 11 `support_assist × cards`：401 助力只对编组卡所在演目兑现。
#[inline]
#[must_use]
pub(crate) fn extract_interaction_features(
    eff: &[f32; ADVICE_EFFECT_DIM],
    act: &[f32; ADVICE_ACT_DIM],
) -> [f32; ADVICE_INTER_DIM] {
    let is_wit = act[7];
    let zero_cards = if act[2] <= 0.0 { 1.0 } else { 0.0 };
    [
        eff[7] * (1.0 - is_wit),
        eff[7] * is_wit,
        eff[3] * act[10],
        eff[3] * zero_cards,
        eff[4] * act[9],
        eff[4] * zero_cards,
        eff[10] * act[9],
        eff[0] * act[4],
        eff[5] * act[8],
        eff[14] * is_wit,
        eff[12] * act[8],
        eff[13] * act[2],
    ]
}

/// 拼接单个 `(act, source)` 槽位对的 48 维完整无量纲特征（供离线采样导出）
#[inline]
#[must_use]
pub(crate) fn concat_slot_features(
    eff: &[f32; ADVICE_EFFECT_DIM],
    act: &[f32; ADVICE_ACT_DIM],
    global: &[f32; ADVICE_GLOBAL_DIM],
    inter: &[f32; ADVICE_INTER_DIM],
) -> [f32; ADVICE_FEAT_DIM] {
    let mut out = [0.0f32; ADVICE_FEAT_DIM];
    out[..ADVICE_EFFECT_DIM].copy_from_slice(eff);
    out[ADVICE_EFFECT_DIM..ADVICE_EFFECT_DIM + ADVICE_ACT_DIM].copy_from_slice(act);
    let g_start = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM;
    out[g_start..g_start + ADVICE_GLOBAL_DIM].copy_from_slice(global);
    out[g_start + ADVICE_GLOBAL_DIM..].copy_from_slice(inter);
    out
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAdviceHead {
    version: u32,
    hidden: usize,
    w1: Vec<Vec<f32>>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    b2: f32,
}

/// 轻量教诲宏观排序头权重（v3：`48 → 32 → 1` ReLU MLP，转置存储以支持三级预计算与稀疏跳零）
#[derive(Debug, Clone, PartialEq)]
pub struct AdviceHead {
    /// 转置后的首层权重 `[feat_dim][hidden]`（32 宽 SIMD 向量累加友好）
    w1_t: [[f32; ADVICE_HIDDEN_DIM]; ADVICE_FEAT_DIM],
    b1: [f32; ADVICE_HIDDEN_DIM],
    w2: [f32; ADVICE_HIDDEN_DIM],
    b2: f32,
}

impl AdviceHead {
    /// 从 TOML 文件载入并校验权重
    pub fn load_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取教诲宏观头权重失败: {}", path.display()))?;
        Self::parse_toml(&text)
            .with_context(|| format!("解析教诲宏观头权重失败: {}", path.display()))
    }

    /// 解析 TOML 文本并校验版本、维度与有限性
    pub fn parse_toml(text: &str) -> Result<Self> {
        let raw: RawAdviceHead = toml::from_str(text)?;
        ensure!(
            raw.version == ADVICE_HEAD_VERSION,
            "不支持的 advice_head version={}（仅支持 {ADVICE_HEAD_VERSION}）",
            raw.version
        );
        ensure!(
            raw.hidden == ADVICE_HIDDEN_DIM,
            "advice_head hidden={} 不匹配（编译期定长 {ADVICE_HIDDEN_DIM}）",
            raw.hidden
        );
        ensure!(
            raw.w1.len() == ADVICE_HIDDEN_DIM
                && raw.b1.len() == ADVICE_HIDDEN_DIM
                && raw.w2.len() == ADVICE_HIDDEN_DIM,
            "advice_head 隐藏层维度不匹配（期望 {}）",
            ADVICE_HIDDEN_DIM
        );
        let mut w1_t = [[0.0f32; ADVICE_HIDDEN_DIM]; ADVICE_FEAT_DIM];
        let mut b1 = [0.0f32; ADVICE_HIDDEN_DIM];
        let mut w2 = [0.0f32; ADVICE_HIDDEN_DIM];
        for j in 0..ADVICE_HIDDEN_DIM {
            ensure!(
                raw.w1[j].len() == ADVICE_FEAT_DIM,
                "advice_head w1[{j}] 特征维度不匹配（期望 {}，实际 {}）",
                ADVICE_FEAT_DIM,
                raw.w1[j].len()
            );
            for (i, &w) in raw.w1[j].iter().enumerate() {
                w1_t[i][j] = w;
            }
            b1[j] = raw.b1[j];
            w2[j] = raw.w2[j];
        }
        let head = Self {
            w1_t,
            b1,
            w2,
            b2: raw.b2,
        };
        head.validate()?;
        Ok(head)
    }

    /// 校验全部参数均为有限值（防 NaN / Inf 污染搜索与排序）
    pub fn validate(&self) -> Result<()> {
        ensure!(self.b2.is_finite(), "advice_head b2 含非有限值");
        for (j, (&b, &w2)) in self.b1.iter().zip(&self.w2).enumerate() {
            ensure!(
                b.is_finite() && w2.is_finite(),
                "advice_head 隐藏单元 {j} 含非有限值"
            );
        }
        for (i, col) in self.w1_t.iter().enumerate() {
            for (j, &w) in col.iter().enumerate() {
                ensure!(w.is_finite(), "advice_head w1[{j}][{i}] 含非有限值");
            }
        }
        Ok(())
    }

    /// 单槽位完整前向打分（纯栈数组计算，0 次堆分配）
    #[inline]
    #[must_use]
    pub fn eval_slot(&self, x: &[f32; ADVICE_FEAT_DIM]) -> f64 {
        let mut acc = self.b1;
        for (&xi, col) in x.iter().zip(self.w1_t.iter()) {
            if xi == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += xi * w;
            }
        }
        let mut out = f64::from(self.b2);
        for (&a, &w2) in acc.iter().zip(self.w2.iter()) {
            if a > 0.0 {
                out += f64::from(w2) * f64::from(a);
            }
        }
        out
    }

    /// 第 1 级预计算：全局窗口与技能池特征对隐藏层的偏置贡献 `b1 + W_G · global`（每窗口只算 1 次）
    #[inline]
    #[must_use]
    pub(crate) fn precompute_global_bias(
        &self,
        global: &[f32; ADVICE_GLOBAL_DIM],
    ) -> [f32; ADVICE_HIDDEN_DIM] {
        let mut acc = self.b1;
        let g_start = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM;
        for (&gi, col) in global.iter().zip(self.w1_t[g_start..].iter()) {
            if gi == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += gi * w;
            }
        }
        acc
    }

    /// 第 2 级预计算：叠加某演目上下文对隐藏层的偏置贡献（每演目只算 1 次，复用给 5 个槽）
    #[inline]
    #[must_use]
    pub(crate) fn precompute_act_bias(
        &self,
        global_bias: &[f32; ADVICE_HIDDEN_DIM],
        act: &[f32; ADVICE_ACT_DIM],
    ) -> [f32; ADVICE_HIDDEN_DIM] {
        let mut acc = *global_bias;
        let a_end = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM;
        for (&ai, col) in act.iter().zip(self.w1_t[ADVICE_EFFECT_DIM..a_end].iter()) {
            if ai == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += ai * w;
            }
        }
        acc
    }

    /// 第 3 级求值：基于演目偏置对稀疏槽效果与交互维做零跳过乘加与 ReLU 归约
    #[inline]
    #[must_use]
    pub(crate) fn eval_slot_with_act_bias(
        &self,
        eff: &[f32; ADVICE_EFFECT_DIM],
        inter: &[f32; ADVICE_INTER_DIM],
        act_bias: &[f32; ADVICE_HIDDEN_DIM],
    ) -> f64 {
        let mut acc = *act_bias;
        for (&ei, col) in eff.iter().zip(self.w1_t[..ADVICE_EFFECT_DIM].iter()) {
            if ei == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += ei * w;
            }
        }
        let i_start = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM + ADVICE_GLOBAL_DIM;
        for (&ii, col) in inter.iter().zip(self.w1_t[i_start..].iter()) {
            if ii == 0.0 {
                continue;
            }
            for (a, &w) in acc.iter_mut().zip(col.iter()) {
                *a += ii * w;
            }
        }
        let mut out = f64::from(self.b2);
        for (&a, &w2) in acc.iter().zip(self.w2.iter()) {
            if a > 0.0 {
                out += f64::from(w2) * f64::from(a);
            }
        }
        out
    }
}

/// 物理校正边际比例：头分上限 = 物理分 + 该比例 × 同教诲列物理最大值。
///
/// 头分与手写 `slot_value` 物理分量纲接近但未标定（头含行/列 gauge 常数），
/// 边际取列相对量而非绝对点数；0.35 为初始值，须用 `advice-diag` 导出的
/// `matrices.jsonl`（头矩阵 vs 物理矩阵）复核标定后调整，不得当已验证参数。
pub(crate) const ADVICE_PHYS_MARGIN_RATIO: f64 = 0.35;

/// 后处理物理校正 `S' = min(S, phys + margin)`（OTHER-BUGS 真修法 A）
///
/// `slot` 为蒸馏头 5×5 矩阵（`[act][source]`），`phys` 为手写 `slot_value`
/// 物理矩阵（已含 501 溢出感知、201 本职卡、staff 地板等物理化）。只压
/// 超物理格、不抬低估格：头把边际估平后，物理近零格（501 落智力位只剩
/// 0.1 跨演目溢出、201/301 落 0 卡）不得再以与好落位同价的头分参与残差
/// 槽停车竞争。物理严格零格上限为 0（泛化旧版无担当/纯卡效封顶）。
pub(crate) fn apply_physical_correction(slot: &mut [[f64; 5]; 5], phys: &[[f64; 5]; 5]) {
    let col_max: [f64; 5] = std::array::from_fn(|source| {
        phys.iter().map(|row| row[source]).fold(0.0f64, f64::max)
    });
    for (slot_row, phys_row) in slot.iter_mut().zip(phys.iter()) {
        for ((cell, &phys_cell), &col) in slot_row.iter_mut().zip(phys_row).zip(&col_max) {
            let cap = if phys_cell <= 1e-9 {
                0.0
            } else {
                phys_cell + ADVICE_PHYS_MARGIN_RATIO * col
            };
            *cell = cell.min(cap);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_head_toml_roundtrip_and_three_stage_forward() {
        let g_start = ADVICE_EFFECT_DIM + ADVICE_ACT_DIM;
        let w1_rows: Vec<String> = (0..ADVICE_HIDDEN_DIM)
            .map(|j| {
                let row: Vec<String> = (0..ADVICE_FEAT_DIM)
                    .map(|i| {
                        if j == 0 && i == 0 {
                            "2.0"
                        } else if j == 0 && i == ADVICE_EFFECT_DIM {
                            "0.5"
                        } else if j == 0 && i == g_start {
                            "1.0"
                        } else {
                            "0.0"
                        }
                        .to_string()
                    })
                    .collect();
                format!("[{}]", row.join(", "))
            })
            .collect();
        let b1 = vec!["0.0"; ADVICE_HIDDEN_DIM].join(", ");
        let mut w2_v = vec!["0.0"; ADVICE_HIDDEN_DIM];
        w2_v[0] = "3.0";
        let toml_text = format!(
            "version = {ADVICE_HEAD_VERSION}\nhidden = {ADVICE_HIDDEN_DIM}\nw1 = [\n{}\n]\nb1 = [{}]\nw2 = [{}]\nb2 = 1.5\n",
            w1_rows.join(",\n"),
            b1,
            w2_v.join(", ")
        );
        let head = AdviceHead::parse_toml(&toml_text).expect("解析合法 v3 权重");
        let mut eff = [0.0f32; ADVICE_EFFECT_DIM];
        eff[0] = 0.5;
        let mut act = [0.0f32; ADVICE_ACT_DIM];
        act[0] = 0.4;
        let mut global = [0.0f32; ADVICE_GLOBAL_DIM];
        global[0] = 0.3;
        let inter = extract_interaction_features(&eff, &act);
        let x = concat_slot_features(&eff, &act, &global, &inter);
        // relu(2.0 * 0.5 + 0.5 * 0.4 + 1.0 * 0.3) * 3.0 + 1.5 = 1.5 * 3.0 + 1.5 = 6.0
        let full = head.eval_slot(&x);
        assert!((full - 6.0).abs() < 1e-5, "full={full}");
        let g_bias = head.precompute_global_bias(&global);
        let a_bias = head.precompute_act_bias(&g_bias, &act);
        let fast = head.eval_slot_with_act_bias(&eff, &inter, &a_bias);
        assert!((full - fast).abs() < 1e-5, "full={full} fast={fast}");

        let mut x_neg = x;
        x_neg[0] = -1.0;
        // relu(-2.0 + 0.2 + 0.3) * 3.0 + 1.5 = 1.5
        assert!((head.eval_slot(&x_neg) - 1.5).abs() < 1e-6);

        // 旧版本 v2 或不匹配 hidden 必须拒绝（v2 权重须零填充迁移后才可载入）
        let ver_line = format!("version = {ADVICE_HEAD_VERSION}");
        let old_ver = toml_text.replace(&ver_line, "version = 2");
        assert!(AdviceHead::parse_toml(&old_ver).is_err());
        let bad_h = toml_text.replace(&format!("hidden = {ADVICE_HIDDEN_DIM}"), "hidden = 24");
        assert!(AdviceHead::parse_toml(&bad_h).is_err());
    }

    #[test]
    fn interaction_features_gate_501_wit_and_201_zero_cards() {
        // 501 形态：keiko_drop 非零；智力位只亮停车维 1，速度位只亮真实通道维 0
        let mut eff = [0.0f32; ADVICE_EFFECT_DIM];
        eff[7] = 1.0; // keiko_vital_cost_drop
        eff[3] = 0.8; // deyilv
        eff[14] = 0.6; // fail_cover
        let mut wit = [0.0f32; ADVICE_ACT_DIM];
        wit[7] = 1.0; // is_wit，cards=0
        let inter_wit = extract_interaction_features(&eff, &wit);
        assert!((inter_wit[0] - 0.0).abs() < 1e-6);
        assert!((inter_wit[1] - 1.0).abs() < 1e-6);
        assert!((inter_wit[9] - 0.6).abs() < 1e-6);
        // 201 落 0 编组卡：真零维 3 亮、本职维 2 灭
        assert!((inter_wit[3] - 0.8).abs() < 1e-6);
        assert!((inter_wit[2] - 0.0).abs() < 1e-6);

        let mut speed = [0.0f32; ADVICE_ACT_DIM];
        speed[2] = 1.0; // cards=3
        speed[10] = 1.0; // native_cards=2
        let inter_speed = extract_interaction_features(&eff, &speed);
        assert!((inter_speed[0] - 1.0).abs() < 1e-6);
        assert!((inter_speed[1] - 0.0).abs() < 1e-6);
        assert!((inter_speed[2] - 0.8).abs() < 1e-6);
        assert!((inter_speed[3] - 0.0).abs() < 1e-6);
    }

    #[test]
    fn physical_correction_caps_flat_head_at_near_zero_cells() {
        // 头把 501 列估平（五演目同分 100），物理分智力位只剩溢出小正、0 卡列严格零
        let mut slot = [[100.0f64; 5]; 5];
        let mut phys = [[80.0f64; 5]; 5];
        phys[4][0] = 8.0; // 501 落智力位：0.1 溢出量级
        for row in &mut phys {
            row[1] = 0.0; // 物理严格零列
        }
        apply_physical_correction(&mut slot, &phys);
        // 智力位被压到 phys + 0.35*col_max = 8 + 28，远低于好落位上限 80+28
        assert!((slot[4][0] - 36.0).abs() < 1e-9, "slot={}", slot[4][0]);
        assert!((slot[0][0] - 100.0).abs() < 1e-9);
        for row in &slot {
            assert!(row[1].abs() < 1e-9);
        }
        // 只压不抬：头分低于上限的格保持原样
        let mut low = [[1.0f64; 5]; 5];
        apply_physical_correction(&mut low, &phys);
        assert!((low[0][0] - 1.0).abs() < 1e-9);
    }
}
