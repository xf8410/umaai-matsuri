//! FlatSearch 搜索训练员（ramen 式集成层）。
//!
//! Train 搜索完整候选集，教诲分配先剪到 top-16，事件选项使用 dummy token
//! 复用 FlatSearch。`search_n` 是每候选 rollout 次数。
//! D-ARC 使用每实例独立的开局基线历史和整局决策统计。

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Result, bail};
use rand::SeedableRng;
use rand::rngs::StdRng;
use umaai_core::Data;
use umaai_core::gamedata::{EventChoice, EventData};
use umasim::game::{Game, Trainer, UmaFlagsExt};
use umasim::search::{
    FlatSearch, FlatSearchGame, OrderedRollouts, RolloutOutcome, SearchConfig, SearchOutput,
    SearchProbe,
};

use crate::config::{MatsuriConfig, SearchScopeConfig};
use crate::darc::{self, BaselineHistory, DarcConfig, Gate as DarcGate, Pick, RunStats};
use crate::diag;
use crate::game::{Action, MatsuriGame};
use crate::trainer::MatsuriTrainer;

const ADVICE_TOPK: usize = 16;
const DARC_GATE_HORIZON: i64 = 6;
const EVENT_MAX_CHOICES: usize = 10;

umasim::define_terminal_record!(
    /// 一次 rollout 的终局五维 / PT（只做展示，不参与搜索排序）
    MatsuriTerminal,
    /// 逐候选终局统计
    MatsuriTerminalStats {
        speed => { key: "speed", label: "速度", unit: "status" },
        stamina => { key: "stamina", label: "耐力", unit: "status" },
        power => { key: "power", label: "力量", unit: "status" },
        guts => { key: "guts", label: "根性", unit: "status" },
        wisdom => { key: "wisdom", label: "智力", unit: "status" },
        pt => { key: "pt", label: "PT", unit: "pt" },
        career_failed => { key: "career_failed", label: "育成失败", unit: "flag" },
    }
);

impl MatsuriTerminal {
    fn of(game: &MatsuriGame) -> Self {
        let five = game.uma().five_status;
        Self {
            speed: f64::from(five[0]),
            stamina: f64::from(five[1]),
            power: f64::from(five[2]),
            guts: f64::from(five[3]),
            wisdom: f64::from(five[4]),
            pt: f64::from(game.uma().total_pt().unwrap_or(0)),
            career_failed: if game.career_failed { 1.0 } else { 0.0 },
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// offset 已含此前各段的累计值；位于段起点时，本段经历了零回合。
fn progress_at(turn: usize, segments: &[[f64; 4]]) -> f64 {
    let t = turn as f64;
    let end = segments.partition_point(|segment| segment[0] <= t);
    match end.checked_sub(1) {
        Some(index) => {
            let [start, last, slope, offset] = segments[index];
            offset + (t.min(last) - start) * slope
        }
        None => 0.0,
    }
}

/// 同回合可有多个决策；BaselineHistory 只写入该回合首个有效点。
/// 中途才开始搜索时不能用第一个中途基线冒充开局。
fn observe_baseline(
    history: &mut BaselineHistory,
    turn: usize,
    baseline: f64,
    progress: f64,
    min_history: usize,
) -> Option<f64> {
    if turn != 0 && history.is_empty() {
        return None;
    }
    let z = history.z(turn, baseline, progress, min_history);
    history.push(turn, baseline, progress);
    z
}

fn weighted_baseline(candidates: &[SearchCandidate]) -> f64 {
    let (sum_score, sum_score_n, total_n) = candidates.iter().fold((0.0, 0.0, 0u32), |acc, c| {
        (
            acc.0 + c.score,
            acc.1 + c.score * f64::from(c.n),
            acc.2 + c.n,
        )
    });
    if candidates.is_empty() {
        return 0.0;
    }
    if total_n == 0 {
        sum_score / candidates.len() as f64
    } else {
        sum_score_n / f64::from(total_n)
    }
}

/// 单局终局分的合并标准差，不是均值估计的标准误差。
fn pooled_stdev(candidates: &[SearchCandidate]) -> f64 {
    let total_n: f64 = candidates.iter().map(|c| f64::from(c.n)).sum();
    if total_n <= 0.0 {
        return 0.0;
    }
    let variance: f64 = candidates
        .iter()
        .map(|c| f64::from(c.n) * c.stdev * c.stdev)
        .sum();
    (variance / total_n).sqrt()
}

fn weighted_pt(candidates: &[SearchCandidate]) -> f64 {
    let total_n: f64 = candidates.iter().map(|c| f64::from(c.n)).sum();
    if total_n <= 0.0 {
        return 0.0;
    }
    candidates
        .iter()
        .map(|c| c.pt * f64::from(c.n))
        .sum::<f64>()
        / total_n
}

/// 叶子估值器接口（预留，当前不进入搜索路径）。
pub trait LeafEvaluator: Send + Sync {
    fn evaluate(&self, game: &MatsuriGame) -> Result<f64>;
}

/// 占位实现：返回 pt_favor = 1.0 时的搜索分。
pub struct ScoreLeaf;

impl LeafEvaluator for ScoreLeaf {
    fn evaluate(&self, game: &MatsuriGame) -> Result<f64> {
        game.search_score(1.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchCandidate {
    pub index: usize,
    pub description: String,
    pub score: f64,
    pub stdev: f64,
    pub n: u32,
    pub five: [f64; 5],
    pub pt: f64,
}

/// chosen 和 candidates[].index 都使用调用方的完整候选空间。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchSummary {
    pub candidates: Vec<SearchCandidate>,
    pub chosen: usize,
    pub baseline: f64,
    pub baseline_stdev: f64,
    pub expected_score: f64,
    pub expected_rank: String,
}

/// rollout 报错与合法终局中的育成失败分别统计。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RolloutHealth {
    pub planned: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub career_failed_rate: Vec<f64>,
}

impl RolloutHealth {
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.failed == 0 && self.max_career_failed_rate() <= f64::EPSILON
    }

    #[must_use]
    pub fn max_career_failed_rate(&self) -> f64 {
        self.career_failed_rate
            .iter()
            .copied()
            .fold(0.0f64, f64::max)
    }
}

/// 一次实际决策的最终结果。无 D-ARC pick 时三个统计字段保持默认值。
#[derive(Debug, Default)]
struct Decision {
    index: usize,
    triggered: bool,
    changed: bool,
    high_failure_training: Option<bool>,
}

impl Decision {
    fn fallback(index: usize) -> Self {
        Self {
            index,
            ..Self::default()
        }
    }

    /// 先在同一搜索候选表内比较，再把最终下标映射到调用方空间。
    fn from_pick(
        pick: Option<Pick>,
        engine_pick: usize,
        index_map: impl FnOnce(usize) -> usize,
        risk_at: impl FnOnce(usize) -> Option<bool>,
    ) -> Self {
        match pick {
            Some(pick) => Self {
                index: index_map(pick.index),
                triggered: pick.lambda > 0.0,
                changed: pick.index != engine_pick,
                high_failure_training: risk_at(pick.index),
            },
            None => Self::fallback(index_map(engine_pick)),
        }
    }
}

/// 没有引擎的实际训练失败率及其阈值时，不从终局育成失败率反推。
fn action_risk(action: &Action) -> Option<bool> {
    match action {
        Action::Train(_) | Action::ActTrain(_) => None,
        _ => Some(false),
    }
}

pub struct MatsuriSearchTrainer {
    search: FlatSearch<MatsuriGame>,
    fallback: MatsuriTrainer,
    scope: SearchScopeConfig,
    pt_favor_rate: f64,
    last: Mutex<Option<SearchSummary>>,
    probe: Arc<Mutex<Vec<SearchProbe>>>,
    last_ordered: Mutex<Option<OrderedRollouts>>,
    last_health: Mutex<Option<RolloutHealth>>,
    darc: DarcConfig,
    baselines: Mutex<BaselineHistory>,
    run_stats: Mutex<RunStats>,
}

impl MatsuriSearchTrainer {
    pub fn new(config: MatsuriConfig, mut search: SearchConfig) -> Result<Self> {
        if config.search.search_n == 0 {
            bail!("search.search_n 必须大于 0（0 = 手写档，不应构造搜索训练员）");
        }
        if search.max_depth != 0 {
            bail!("叶子估值器接口已预留，截断搜索未接；max_depth 必须为 0");
        }
        search.search_n = config.search.search_n;
        search.pt_favor_rate = config
            .search
            .pt_favor_rate
            .unwrap_or(config.deck.trainer.pt_favor_rate);
        let pt_favor_rate = search.pt_favor_rate;
        let scope = config.search.clone();
        let darc = config.search.darc.clone();
        if let Err(error) = darc.validate() {
            bail!("[search.darc] 配置非法：{error}");
        }
        if darc.enabled {
            // 配对排序需要等量原始样本；右尾只由 D-ARC 加权一次。
            search.record_ordered_rollouts = true;
            search.radical_factor_max = 0.0;
            search.use_ucb = false;
        }
        let fallback = MatsuriTrainer::new(config.clone());
        let probe = Arc::new(Mutex::new(Vec::new()));
        let searcher = FlatSearch::<MatsuriGame>::new(search)
            .with_rollout_trainer(MatsuriTrainer::new(config))
            .with_parallel(true)
            .with_probe(Arc::clone(&probe));
        Ok(Self {
            search: searcher,
            fallback,
            scope,
            pt_favor_rate,
            last: Mutex::new(None),
            probe,
            last_ordered: Mutex::new(None),
            last_health: Mutex::new(None),
            darc,
            baselines: Mutex::new(BaselineHistory::new()),
            run_stats: Mutex::new(RunStats::default()),
        })
    }

    #[must_use]
    pub fn last_search(&self) -> Option<SearchSummary> {
        lock(&self.last).clone()
    }

    #[must_use]
    pub fn last_health(&self) -> Option<RolloutHealth> {
        lock(&self.last_health).clone()
    }

    #[must_use]
    pub fn last_ordered(&self) -> Option<OrderedRollouts> {
        lock(&self.last_ordered).clone()
    }

    fn set_last(&self, summary: SearchSummary) {
        *lock(&self.last) = Some(summary);
    }

    fn clear_last(&self) {
        *lock(&self.last) = None;
        *lock(&self.last_ordered) = None;
        *lock(&self.last_health) = None;
    }

    /// 只从 Trainer 的实际决策出口调用；搜索内部和事件错误恢复不分别计数。
    fn finish_decision(&self, game: &MatsuriGame, decision: Decision) -> usize {
        let turn = game.turn() as usize;
        let mut stats = lock(&self.run_stats);
        stats.record(
            turn,
            decision.triggered,
            decision.changed,
            decision.high_failure_training,
        );
        diag!("【D-ARC】T{} 整局统计：{}", turn, &*stats);
        if stats.over_triggered(&self.darc) {
            diag!(
                "【D-ARC 告警】T{} 触发回合占比 {:.1}% 超过配置阈值 {:.1}%（上限 30%）",
                turn,
                stats.trigger_ratio().unwrap_or_default() * 100.0,
                self.darc.max_trigger_ratio * 100.0
            );
        }
        decision.index
    }

    fn record_rollout(&self, out: &SearchOutput<Action, MatsuriTerminalStats>) {
        *lock(&self.last_ordered) = out.ordered_rollouts.clone();
        let probe = self.probe.lock().ok().and_then(|mut list| list.pop());
        let career_failed_rate = out
            .terminal_results
            .iter()
            .map(|stats| stats.career_failed.mean())
            .collect();
        let health = match probe {
            Some(probe) => RolloutHealth {
                planned: probe.total_planned(),
                succeeded: probe.total_succeeded(),
                failed: probe.total_failed(),
                career_failed_rate,
            },
            None => RolloutHealth {
                career_failed_rate,
                ..RolloutHealth::default()
            },
        };
        *lock(&self.last_health) = Some(health);
    }

    fn darc_pick(
        &self,
        game: &MatsuriGame,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        obligation_pending: bool,
    ) -> Option<Pick> {
        let turn = game.turn() as usize;
        let engine_pick = out.best_action_idx;
        let candidates = out.action_results.len();
        let progress = progress_at(turn, &game.config.deck.luck.segments);

        // 使用搜索已有的基线，不依赖是否采集 ordered_rollouts。
        // 空候选或完全无样本没有真实基线，不以 0 分伪造开局。
        let mut n = 0u64;
        let mut sum = 0.0;
        for result in &out.action_results {
            let count = result.count();
            if count != 0 {
                sum += result.weighted_mean(out.radical_factor) * f64::from(count);
                n += u64::from(count);
            }
        }
        let baseline = if n == 0 { f64::NAN } else { sum / n as f64 };
        let z = {
            let mut history = lock(&self.baselines);
            observe_baseline(
                &mut history,
                turn,
                baseline,
                progress,
                self.darc.min_history,
            )
        };

        let mut depth = 0;
        let pick = (|| {
            if !self.darc.enabled || candidates == 0 {
                return None;
            }
            let per = &out.ordered_rollouts.as_ref()?.per_candidate;
            if per.len() != candidates {
                return None;
            }
            depth = per.first()?.len();
            if depth == 0 || per.iter().any(|row| row.len() != depth) {
                return None;
            }
            // 不能把失败槽过滤掉后再排序，否则会改变配对关系和动作分布。
            let rows = per
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|&slot| slot.filter(|v| v.is_finite()))
                        .collect::<Option<Vec<f64>>>()
                })
                .collect::<Option<Vec<_>>>()?;
            darc::pick(
                &rows,
                engine_pick,
                &self.darc,
                z,
                self.darc_gate(game, obligation_pending),
            )
        })();

        if std::env::var_os("MATSURI_DARC_AUDIT").is_some() {
            let cfg = self.search.config();
            eprintln!(
                "【D-ARC】 turn={} z={:?} triggered={} radical_factor_max={} use_ucb={} \
                 ordered={} candidates={} samples_each={} lambda={}",
                turn,
                z,
                pick.is_some_and(|p| p.lambda > 0.0),
                cfg.radical_factor_max,
                cfg.use_ucb,
                cfg.record_ordered_rollouts,
                candidates,
                depth,
                pick.map_or(0.0, |p| p.lambda)
            );
        }
        if let Some(p) = pick
            && p.index != engine_pick
        {
            diag!(
                "【D-ARC】T{} 均值首选 #{} → 分布首选 #{} \
                 λ={:.2} 引擎首选均值={} 中选P50={:.0} UCVaR={:.0} J={:.0}",
                turn,
                engine_pick,
                p.index,
                p.lambda,
                out.action_results[engine_pick].mean().round(),
                p.stats.median,
                p.stats.ucv,
                p.objective
            );
        }
        pick
    }

    fn darc_gate(&self, game: &MatsuriGame, obligation_pending: bool) -> DarcGate {
        let turn = i64::from(game.turn());
        let checkpoint_tight = game.data.schedule.iter().any(|schedule| {
            let left = i64::from(schedule.turn) - turn;
            if !(0..=DARC_GATE_HORIZON).contains(&left) {
                return false;
            }
            let reached = game
                .acts
                .level
                .iter()
                .filter(|level| **level >= schedule.need_act_level)
                .count() as i32;
            reached < schedule.need_act_num
        });
        DarcGate {
            turn: game.turn() as usize,
            obligation_pending,
            checkpoint_tight,
            ill: false,
        }
    }

    fn summary_of(
        &self,
        game: &MatsuriGame,
        out: &SearchOutput<Action, MatsuriTerminalStats>,
        index_map: impl Fn(usize) -> usize,
        describe: impl Fn(usize) -> String,
        chosen: usize,
    ) -> SearchSummary {
        let candidates: Vec<SearchCandidate> = out
            .action_results
            .iter()
            .enumerate()
            .map(|(position, result)| {
                let terminal = out
                    .terminal_results
                    .get(position)
                    .copied()
                    .unwrap_or_default();
                let index = index_map(position);
                SearchCandidate {
                    index,
                    description: describe(index),
                    score: result.weighted_mean(out.radical_factor),
                    stdev: result.stdev(),
                    n: result.count(),
                    five: [
                        terminal.speed.mean(),
                        terminal.stamina.mean(),
                        terminal.power.mean(),
                        terminal.guts.mean(),
                        terminal.wisdom.mean(),
                    ],
                    pt: terminal.pt.mean(),
                }
            })
            .collect();
        let baseline = weighted_baseline(&candidates);
        let baseline_stdev = pooled_stdev(&candidates);
        let pt_mean = weighted_pt(&candidates);
        let data = Data::get().ok();
        let pt_rate = data
            .as_ref()
            .map_or(2.0, |data| f64::from(data.consts.pt_score_rate));
        let pt_factor = f64::from(game.uma().flags.pt_score_rate_factor());
        let expected_score = baseline - pt_mean * pt_rate * pt_factor * (self.pt_favor_rate - 1.0);
        let expected_rank = data
            .map(|data| {
                data.consts
                    .get_rank_name(expected_score.round() as i32)
                    .to_string()
            })
            .unwrap_or_default();
        SearchSummary {
            candidates,
            chosen,
            baseline,
            baseline_stdev,
            expected_score,
            expected_rank,
        }
    }

    /// 教诲按手写分剪枝，并保留手写首选。
    fn prune(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        topk: usize,
    ) -> Result<(Vec<Action>, Vec<usize>)> {
        let mut scored = self.fallback.score_actions(game, actions)?;
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        let hand = scored.first().map_or(0, |(index, _)| *index);
        let mut keep: Vec<usize> = scored
            .into_iter()
            .filter(|(_, value)| value.is_finite())
            .take(topk)
            .map(|(i, _)| i)
            .collect();
        if !keep.contains(&hand)
            && let Some(last) = keep.last_mut()
        {
            *last = hand;
        }
        keep.sort_unstable();
        keep.dedup();
        let subset = keep.iter().map(|&index| actions[index].clone()).collect();
        Ok((subset, keep))
    }

    fn search_train(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<Decision> {
        // 期限回合只搜比赛，必败候选不占预算也不进入基线。
        let forced = game.forced_race(actions);
        let keep: Vec<usize> = match forced {
            Some(index) => vec![index],
            None => (0..actions.len()).collect(),
        };
        let subset: Vec<Action> = keep.iter().map(|&index| actions[index].clone()).collect();
        let started = Instant::now();
        let out =
            self.search
                .search::<MatsuriTerminal, _>(game, &subset, rng, MatsuriTerminal::of)?;
        let pick = self.darc_pick(game, &out, forced.is_some());
        let picked = pick.map_or(out.best_action_idx, |p| p.index);
        let decision = Decision::from_pick(
            pick,
            out.best_action_idx,
            |i| keep[i],
            |i| action_risk(&subset[i]),
        );
        let chosen = decision.index;
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        self.set_last(self.summary_of(
            game,
            &out,
            |position| keep[position],
            |index| actions[index].decision_label(),
            chosen,
        ));
        self.record_rollout(&out);
        diag!(
            "【搜索】T{} Train 候选 {} × {} → #{} {} 均值={:.0} 耗时={}ms",
            game.turn(),
            subset.len(),
            self.search.config().search_n,
            chosen,
            actions[chosen],
            mean,
            started.elapsed().as_millis()
        );
        Ok(decision)
    }

    fn search_advice(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<Decision> {
        let (subset, map) = self.prune(game, actions, ADVICE_TOPK)?;
        if subset.len() < 2 {
            return self
                .fallback
                .select_action(game, actions, rng)
                .map(Decision::fallback);
        }
        let started = Instant::now();
        let out =
            self.search
                .search::<MatsuriTerminal, _>(game, &subset, rng, MatsuriTerminal::of)?;
        let pick = self.darc_pick(game, &out, false);
        let picked = pick.map_or(out.best_action_idx, |p| p.index);
        let decision = Decision::from_pick(pick, out.best_action_idx, |i| map[i], |_| Some(false));
        let chosen = decision.index;
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        self.set_last(self.summary_of(
            game,
            &out,
            |position| map[position],
            |index| match &actions[index] {
                Action::AssignAdvice(assign) => {
                    assign.describe(&game.advice_slots(), &game.advice_fused())
                }
                other => other.decision_label(),
            },
            chosen,
        ));
        self.record_rollout(&out);
        diag!(
            "【搜索】T{} 教诲 候选 {}→{} × {} → 方案{} 均值={:.0} 耗时={}ms",
            game.turn(),
            actions.len(),
            subset.len(),
            self.search.config().search_n,
            chosen,
            mean,
            started.elapsed().as_millis()
        );
        Ok(decision)
    }

    fn search_event(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<Decision> {
        let tokens: Vec<Action> = (0..choices.len()).map(event_token).collect();
        let started = Instant::now();
        let pt = self.pt_favor_rate;
        let fallback = &self.fallback;
        let out = self
            .search
            .search_with_terminal(game, &tokens, rng, |g, token, seed| {
                let choice = choice_of_token(token)?;
                let mut sim = g.fork_for_rollout(seed);
                if !sim.has_pending_event() {
                    bail!("事件搜索缺少事件队列游标");
                }
                let mut streams = sim.base.take_rule_streams()?;
                sim.apply_event(event, choice, &mut streams.event)?;
                sim.event_cursor += 1;
                let mut sim_rng = StdRng::seed_from_u64(seed);
                while sim.has_pending_event() {
                    let next = sim
                        .take_event_at_cursor()
                        .ok_or_else(|| anyhow::anyhow!("事件队列游标越界"))?;
                    sim.run_event(&next, fallback, &mut sim_rng, &mut streams.event)?;
                    sim.event_cursor += 1;
                }
                sim.reset_event_queue();
                sim.base.put_rule_streams(streams);
                sim.finish_root_stage(token, fallback, &mut sim_rng)?;
                while sim.next() {
                    sim.run_stage(fallback, &mut sim_rng)?;
                }
                sim.on_simulation_end(fallback, &mut sim_rng)?;
                let score = sim.search_score(pt)?;
                Ok(RolloutOutcome {
                    score,
                    terminal: MatsuriTerminal::of(&sim),
                })
            })?;
        let pick = self.darc_pick(game, &out, false);
        // dummy token 的 Train / ActTrain 不是实际训练。
        let decision = Decision::from_pick(pick, out.best_action_idx, |i| i, |_| Some(false));
        let picked = decision.index;
        let mean = out.action_results[picked].weighted_mean(out.radical_factor);
        self.set_last(self.summary_of(
            game,
            &out,
            |position| position,
            |index| format!("选项{}", index + 1),
            picked,
        ));
        self.record_rollout(&out);
        diag!(
            "【搜索】T{} 事件#{} {} 选项{} × {} → 第{}项 均值={:.0} 耗时={}ms",
            game.turn(),
            event.id,
            event.name,
            choices.len(),
            self.search.config().search_n,
            picked,
            mean,
            started.elapsed().as_millis()
        );
        Ok(decision)
    }
}

impl Trainer<MatsuriGame> for MatsuriSearchTrainer {
    fn select_action(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.clear_last();
        if actions.is_empty() {
            bail!("候选动作为空，无法选择");
        }
        let advice = actions.iter().all(|a| matches!(a, Action::AssignAdvice(_)));
        let decision = if actions.len() > 1 && advice && self.scope.advice {
            self.search_advice(game, actions, rng)?
        } else if actions.len() > 1 && !advice && self.scope.train {
            self.search_train(game, actions, rng)?
        } else {
            Decision::fallback(self.fallback.select_action(game, actions, rng)?)
        };
        Ok(self.finish_decision(game, decision))
    }

    fn select_choice(
        &self,
        game: &MatsuriGame,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.clear_last();
        let index = self.fallback.select_choice(game, choices, rng)?;
        Ok(self.finish_decision(game, Decision::fallback(index)))
    }

    fn select_event_choice(
        &self,
        game: &MatsuriGame,
        event: &EventData,
        choices: &[Vec<EventChoice>],
        rng: &mut StdRng,
    ) -> Result<usize> {
        self.clear_last();
        let decision = if self.scope.event
            && (2..=EVENT_MAX_CHOICES).contains(&choices.len())
            && game.has_pending_event()
        {
            match self.search_event(game, event, choices, rng) {
                Ok(decision) => decision,
                Err(err) => {
                    diag!(
                        "【搜索】T{} 事件#{} 搜索失败，回退手写：{err:#}",
                        game.turn(),
                        event.id
                    );
                    self.clear_last();
                    Decision::fallback(
                        self.fallback
                            .select_event_choice(game, event, choices, rng)?,
                    )
                }
            }
        } else {
            Decision::fallback(
                self.fallback
                    .select_event_choice(game, event, choices, rng)?,
            )
        };
        Ok(self.finish_decision(game, decision))
    }
}

fn event_token(index: usize) -> Action {
    if index < 5 {
        Action::Train(index as u8)
    } else {
        Action::ActTrain((index - 5) as u8)
    }
}

fn choice_of_token(token: &Action) -> Result<usize> {
    match token {
        Action::Train(index) => Ok(usize::from(*index)),
        Action::ActTrain(index) => Ok(usize::from(*index) + 5),
        other => bail!("非法事件搜索 token: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use rand::RngCore;

    use super::*;
    use crate::game::Stage;

    #[test]
    fn default_progress_at_segment_boundary() {
        let cfg = MatsuriConfig::default();
        for (turn, expected) in [(0, 0.0), (69, 3307.86), (70, 3355.86), (71, 3378.68)] {
            let actual = progress_at(turn, &cfg.deck.luck.segments);
            assert!(
                (actual - expected).abs() < 1e-8,
                "T{turn}: {actual} != {expected}"
            );
        }
    }

    #[test]
    fn opening_is_recorded_without_z_and_never_synthesized_midgame() {
        let mut h = BaselineHistory::new();
        assert_eq!(observe_baseline(&mut h, 4, 142.0, 40.0, 3), None);
        assert!(h.is_empty());
        assert_eq!(observe_baseline(&mut h, 0, 100.0, 0.0, 3), None);
        assert_eq!(h.len(), 1);
        assert_eq!(observe_baseline(&mut h, 0, 999.0, 0.0, 3), None);
        assert_eq!(observe_baseline(&mut h, 4, 142.0, 40.0, 3), None);
        assert_eq!(observe_baseline(&mut h, 8, 164.0, 60.0, 3), None);
        assert_eq!(observe_baseline(&mut h, 10, 178.0, 70.0, 3), Some(4.0));
    }

    #[test]
    fn decision_compares_local_indices_and_preserves_unknown_risk() {
        let cfg = DarcConfig {
            enabled: true,
            delta: 0.0,
            ..Default::default()
        };
        let gate = DarcGate {
            turn: 24,
            ..Default::default()
        };
        let rows = [vec![0.0; 3], vec![10.0; 3]];
        let map = [4, 9];

        let pick = darc::pick(&rows, 0, &cfg, Some(2.0), gate);
        let d = Decision::from_pick(pick, 0, |i| map[i], |_| None);
        assert_eq!(
            (d.index, d.triggered, d.changed, d.high_failure_training),
            (9, true, true, None)
        );

        let pick = darc::pick(&rows, 0, &cfg, None, gate);
        let d = Decision::from_pick(pick, 0, |i| map[i], |_| Some(false));
        assert_eq!((d.index, d.triggered, d.changed), (4, false, false));

        let d = Decision::from_pick(None, 0, |i| map[i], |_| panic!("回退不应判定风险"));
        assert_eq!(
            (d.index, d.triggered, d.changed, d.high_failure_training),
            (4, false, false, None)
        );
    }

    #[test]
    fn baseline_and_stdev_weight_by_samples() {
        let candidate = |score: f64, stdev: f64, n: u32| SearchCandidate {
            index: 0,
            description: String::new(),
            score,
            stdev,
            n,
            five: [0.0; 5],
            pt: score,
        };
        let candidates = [candidate(100.0, 10.0, 3), candidate(200.0, 20.0, 1)];
        assert!((weighted_baseline(&candidates) - 125.0).abs() < 1e-9);
        assert!((pooled_stdev(&candidates) - 175f64.sqrt()).abs() < 1e-9);
        assert_eq!(pooled_stdev(&[]), 0.0);
        assert_eq!(pooled_stdev(&[candidate(1.0, 5.0, 0)]), 0.0);
        assert_eq!(weighted_baseline(&[]), 0.0);
        assert!((weighted_pt(&candidates) - 125.0).abs() < 1e-9);
        assert_eq!(weighted_pt(&[]), 0.0);
    }

    #[test]
    fn event_token_roundtrip() {
        for index in 0..EVENT_MAX_CHOICES {
            assert_eq!(choice_of_token(&event_token(index)).expect("token"), index);
        }
    }

    #[test]
    fn score_leaf_returns_search_score() {
        let game = crate::testing::sample_game();
        assert_eq!(
            ScoreLeaf.evaluate(&game).expect("叶估"),
            game.search_score(1.0).expect("搜索分")
        );
    }

    #[test]
    fn darc_forces_paired_recording_zero_radical_and_uniform_alloc() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 4;
        cfg.search.darc.enabled = true;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default()).expect("搜索训练员");
        let search = trainer.search.config();
        assert!(search.record_ordered_rollouts);
        assert_eq!(search.radical_factor_max, 0.0);
        assert!(!search.use_ucb);
    }

    #[test]
    fn search_summary_matches_selected_candidate() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        cfg.search.darc.enabled = false;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
            .expect("搜索训练员");
        let mut game = crate::testing::sample_game();
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];

        let actions = vec![Action::Train(0), Action::Rest];
        let mut rng = StdRng::seed_from_u64(42);
        let chosen = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("搜索决策");
        let summary = trainer.last_search().expect("搜索路径应留下摘要");
        assert_eq!(summary.chosen, chosen);
        assert_eq!(summary.candidates.len(), actions.len());
        assert!(summary.baseline.is_finite());
        for (position, candidate) in summary.candidates.iter().enumerate() {
            assert_eq!(candidate.index, position);
            assert!(candidate.score.is_finite());
            assert!(candidate.n > 0);
            assert!(candidate.stdev >= 0.0);
            assert!(candidate.five.iter().all(|value| value.is_finite()));
            assert!(candidate.pt.is_finite());
            assert_eq!(candidate.description, actions[position].decision_label());
        }

        let single = vec![Action::Race];
        trainer
            .select_action(&game, &single, &mut rng)
            .expect("单候选决策");
        assert!(trainer.last_search().is_none());

        let mut expected = RunStats::default();
        for _ in 0..2 {
            expected.record(game.turn() as usize, false, false, None);
        }
        assert_eq!(lock(&trainer.run_stats).to_string(), expected.to_string());
    }

    #[test]
    fn search_consumes_one_decision_draw() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
            .expect("搜索训练员");
        let mut game = crate::testing::sample_game();
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];
        let actions = vec![Action::Train(0), Action::Rest];
        let mut rng = StdRng::seed_from_u64(123);
        let mut probe = StdRng::seed_from_u64(123);
        trainer
            .select_action(&game, &actions, &mut rng)
            .expect("搜索决策");
        probe.next_u64();
        assert_eq!(rng.next_u64(), probe.next_u64());
    }

    #[test]
    fn deadline_turn_searches_race_only() {
        let mut cfg = MatsuriConfig::default();
        cfg.search.search_n = 1;
        let trainer = MatsuriSearchTrainer::new(cfg, SearchConfig::default().with_search_n(1))
            .expect("搜索训练员");
        let mut game = crate::testing::sample_game_with_uma(102102);
        game.turn = (29..=48)
            .rev()
            .find(|turn| game.base.uma.free_races[1].mask.contains_turn(*turn))
            .expect("第二区间应有可赛回合");
        game.stage = Stage::Train;
        game.plan = game.derive_plan();
        game.base.distribution = vec![Vec::new(); 5];
        let actions = game.list_actions().expect("候选动作");
        let race = game
            .forced_race(&actions)
            .expect("期限回合只剩比赛可避免育成失败");
        assert!(actions.len() > 1);

        let mut rng = StdRng::seed_from_u64(123);
        let mut probe = StdRng::seed_from_u64(123);
        let chosen = trainer
            .select_action(&game, &actions, &mut rng)
            .expect("搜索决策");
        assert_eq!(chosen, race);
        let summary = trainer.last_search().expect("仍走搜索、留下摘要");
        assert_eq!(summary.candidates.len(), 1);
        assert_eq!(summary.candidates[0].index, race);
        assert_eq!(summary.chosen, race);
        assert!((summary.baseline - summary.candidates[0].score).abs() < 1e-9);
        probe.next_u64();
        assert_eq!(rng.next_u64(), probe.next_u64());
    }
}
