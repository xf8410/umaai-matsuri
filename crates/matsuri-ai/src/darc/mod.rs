//! # D-ARC 阶段 1：Median-Anchored UCVaR 排序纯函数
//!
//! 设计事实源：`matsuri-darc-experiment` 仓 `docs/00-DARC-design.md` 与
//! `docs/astra/02-stage1.md`（astra 产出规格，逐行对齐）。
//!
//! 本模块只提供**排序口径的纯函数**（统计、目标、护栏、配对 bootstrap），
//! 不改 FlatSearch、不碰引擎、不读运行时状态——接线归 darc-lab 的 bridge/policy。
//!
//! 口径要点（与设计文档一致，冲突以设计文档为准）：
//! - `λ=0` 严格等价原始均值排序；中位数惩罚只在 `λ>0` 分支生效。
//! - `Q*` 为同一完整 seed 集上所有参评动作中位数的最大值；并列同锚、无额外奖励。
//! - `μ` 是**软罚**不是硬约束；要求绝不突破 `δ` 时须在 `λ>0` 时先过滤
//!   `median < best-δ`，不能靠调大 `μ` 代替。
//! - `stats` 用线性插值阈值 `Q(1-α)`，对 `score >= Q` 全纳入（并列全算）；
//!   `Nα < 2` 退化为均值（比 `N < 1/α` 更保守）。
//! - 安全门控（`State`）：未达标等级缺口、待履行比赛数、异常状态，
//!   只剩一个可用回合缓冲即关门（保守时间预算代理，不是达标概率模型）。

pub mod median_ucvar;
pub mod paired_stats;

pub use median_ucvar::*;
pub use paired_stats::*;

pub type Result<T> = std::result::Result<T, &'static str>;
