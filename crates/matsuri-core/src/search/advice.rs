//! 教诲候选剪枝与两阶段粗筛（拆分自 `search::trainer`）
//!
//! 负责手写预剪（`prune`）、全 120 教诲阶段 1 粗筛（原 120×16 路径与 P0-2 48×40 UCB/IF-UCB 路径）
//! 以及供离线评测审计粗筛召回率的公开入口 `filter_advice_coarse_indices`。

use super::*;

/// 教诲两阶段粗筛结果：候选子集、原下标映射、SAU 审计用 Top-48 影子集合（非 SAU 为 `None`）
pub(crate) type AdviceCoarseFilter = (Vec<Action>, Vec<usize>, Option<Vec<usize>>);

/// 应用 801 硬约束后的有效分配（与 `apply_assignment` / 估值层同口径）
///
/// 801 槽强制落在担当人数最多的演目（并列取下标小者），与被换下槽交换。
pub(crate) fn advice_effective_slots(game: &MatsuriGame, assign: &[u8; 5]) -> [u8; 5] {
    let mut effective = *assign;
    let Some(source) = (0..5).find(|slot| game.advice_fused()[*slot] == 801) else {
        return effective;
    };
    let counts: [usize; 5] = std::array::from_fn(|act| {
        game.persons
            .iter()
            .filter(|person| person.act == Some(act))
            .count()
    });
    let Some(target) = (0..5).max_by_key(|act| (counts[*act], usize::MAX - *act)) else {
        return effective;
    };
    if usize::from(effective[target]) == source {
        return effective;
    }
    let Some(position) = (0..5).find(|act| usize::from(effective[*act]) == source) else {
        return effective;
    };
    effective.swap(target, position);
    effective
}

/// 方案是否满足教诲硬约束（判定口径在 game 层 `advice_hard_constraints`：
/// 201 零编组卡位（501 智力位软封顶不禁），按 801 交换后的有效落位；非教诲动作恒合规）
pub(crate) fn advice_hard_compliant(game: &MatsuriGame, action: &Action) -> bool {
    match action {
        Action::AssignAdvice(assign) => !game.advice_hard_constraints().forbids(assign),
        _ => true,
    }
}

/// route 预设方案在候选中的原下标（无窗口 / 路线已偏离 / 预设不在候选内时 `None`）
///
/// 预设写基础 id 按演目落位，与候选的有效布局（801 换位后）比对。
pub(crate) fn route_preset_index(game: &MatsuriGame, actions: &[Action]) -> Option<usize> {
    if game.is_route_deviated() {
        return None;
    }
    let prior = game
        .plan
        .advice_window
        .and_then(|window| game.config.deck.advice.window(window))?;
    let base_slots = game.advice_slots();
    actions.iter().position(|action| {
        let Action::AssignAdvice(assign) = action else {
            return false;
        };
        if assign.0.iter().any(|slot| *slot >= 5) {
            return false;
        }
        let effective = advice_effective_slots(game, &assign.0);
        effective
            .iter()
            .enumerate()
            .all(|(act, source)| base_slots[usize::from(*source)] == prior[act])
    })
}

/// 粗筛保送集合：手写 argmax + route 预设（均须硬约束合规；预设违规时硬约束优先）
pub(crate) fn advice_protected_indices(
    game: &MatsuriGame,
    actions: &[Action],
    hand_index: usize,
) -> Vec<usize> {
    let mut protected = Vec::new();
    if let Some(hand) = actions.get(hand_index)
        && advice_hard_compliant(game, hand)
    {
        protected.push(hand_index);
    }
    if let Some(preset) = route_preset_index(game, actions)
        && !protected.contains(&preset)
        && advice_hard_compliant(game, &actions[preset])
    {
        protected.push(preset);
    }
    protected
}

/// 从手写打分表取 argmax 原下标：有合规方案时只在合规方案中取（保送方案本身须合规）
pub(crate) fn compliant_hand_index(
    game: &MatsuriGame,
    actions: &[Action],
    scored: &[(usize, f64)],
) -> usize {
    let compliant = |index: &usize| {
        actions
            .get(*index)
            .is_some_and(|action| advice_hard_compliant(game, action))
    };
    scored
        .iter()
        .filter(|(index, _)| compliant(index))
        .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .or_else(|| {
            scored
                .iter()
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        })
        .map_or(0, |(index, _)| *index)
}

/// 把保送下标并入已按分降序的存活表并截到 `keep`：保送不得被粗筛淘汰，
/// 缺席的保送替换表尾最低分的非保送者（保持 Top-K 规模不变）。
pub(crate) fn ensure_protected(alive: &mut Vec<usize>, protected: &[usize], keep: usize) {
    alive.truncate(keep.max(protected.len()));
    for &index in protected {
        if alive.contains(&index) {
            continue;
        }
        if let Some(last) = alive
            .iter_mut()
            .rev()
            .find(|slot| !protected.contains(slot))
        {
            *last = index;
        } else {
            alive.push(index);
        }
    }
}

/// 教诲硬约束过滤后的候选**原下标**（201→0 编组卡担当演目不进搜索）
///
/// 过滤后为空时回落原候选集（fail-open 防死锁：如 801 把 201 钉在
/// 0 卡演目时所有方案都被禁，此时仍须能决策）。
pub(crate) fn allowed_advice_indices(game: &MatsuriGame, actions: &[Action]) -> Vec<usize> {
    let constraints = game.advice_hard_constraints();
    let allowed: Vec<usize> = actions
        .iter()
        .enumerate()
        .filter(|(_, action)| match action {
            Action::AssignAdvice(assign) => !constraints.forbids(assign),
            _ => true,
        })
        .map(|(index, _)| index)
        .collect();
    if allowed.is_empty() {
        (0..actions.len()).collect()
    } else {
        allowed
    }
}

impl MatsuriSearchTrainer {
    /// 候选剪枝：手写分排序取前 K，并强制并入手写 argmax；返回 `(子集动作, 原下标表, 手写 argmax 原下标)`
    pub(crate) fn prune(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        topk: usize,
    ) -> Result<(Vec<Action>, Vec<usize>, usize)> {
        // 硬约束先行：被禁方案（201→0 卡演目）不进剪枝子集，
        // 手写 argmax 也只在允许集内取（全被禁时 allowed 回落原集，fail-open）
        let allowed = allowed_advice_indices(game, actions);
        let mut is_allowed = vec![false; actions.len()];
        for index in allowed {
            is_allowed[index] = true;
        }
        let mut scored = self.fallback.score_actions(game, actions)?;
        scored.retain(|(index, _)| is_allowed[*index]);
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        // 保证搜索空间不劣于「本点走纯手写」：手写 argmax 必须在子集里。
        // 本函数只用于教诲分配（候选全是分配方案），手写分支就是同一批方案分取最大，
        // 直接复用排序首项，省掉第二次 Model 与 120 次方案打分。
        // 先取 hand 再滤非有限值，与 choose_action 在未过滤表上取首项的语义一致。
        let hand = scored.first().map_or(0, |(index, _)| *index);
        let mut keep: Vec<usize> = scored
            .into_iter()
            .filter(|(_, value)| value.is_finite())
            .map(|(i, _)| i)
            .collect();
        // 保送手写 argmax + route 预设（合规者）：预筛不得把预设方案淘汰，
        // 否则粗筛 / 精搜再无机会纠正蒸馏头偏离预设的落位。
        let protected = advice_protected_indices(game, actions, hand);
        ensure_protected(&mut keep, &protected, topk);
        if keep.is_empty() {
            keep.push(hand);
        }
        keep.sort_unstable();
        keep.dedup();
        let subset = keep.iter().map(|&index| actions[index].clone()).collect();
        Ok((subset, keep, hand))
    }

    /// 全 120 教诲两阶段引擎 Race 阶段 1：
    /// - 关闭 `[search.advice_coarse]` 时沿用全 120 × `n=16` 均匀粗筛 → Top-24 + 保送 `hand_index`；
    /// - 启用 `[search.advice_coarse]` 时先手写预剪至 `prefilter_topk`，再以 `coarse_n` 次 CRN rollout
    ///   按 UCB（效用/均值）或 IF-UCB（D-ARC）筛出 `keep_topk` 并保送 `hand_index`。
    pub(crate) fn coarse_filter_advice_full(
        &self,
        coarse: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        actions: &[Action],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<AdviceCoarseFilter> {
        if self.scope.advice_coarse.is_enabled() {
            return self.coarse_filter_advice_ucb(coarse, game, actions, hand_index, rng);
        }
        // 硬约束先行：被禁方案不进粗筛 rollout（粗筛 n=16 的噪声盖不过单槽
        // 零效果，必须在候选层挡住，不能只靠估值排名）。`orig` 为允许集的
        // 原下标表，粗筛内部用局部下标，返回前映射回原下标；全被禁时
        // allowed 回落原集（fail-open）。hand_index 被禁时不保送。
        let orig = allowed_advice_indices(game, actions);
        let cand: Vec<Action> = orig.iter().map(|&idx| actions[idx].clone()).collect();
        let (mut alive, shadow): (Vec<usize>, Option<Vec<usize>>) = if self.is_utility_mode() {
            let out = coarse.search_with_terminal(game, &cand, rng, |g, a, seed| {
                let out = coarse.simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)?;
                Ok(self.with_utility_score(out))
            })?;
            let mut alive: Vec<usize> = (0..cand.len())
                .filter(|&idx| out.action_results[idx].count() > 0)
                .collect();
            if alive.is_empty() {
                bail!("全 120 粗筛阶段所有候选 rollout 均失败，搜索结果不可用");
            }
            sort_alive_by_score(&out, &mut alive);
            let shadow = self.scope.sau.is_enabled().then(|| {
                alive
                    .iter()
                    .take(ADVICE_RACE_COARSE_SHADOW)
                    .map(|&local| orig[local])
                    .collect()
            });
            (alive, shadow)
        } else {
            let out = coarse.search_with(game, &cand, rng, |g, a, seed| {
                coarse.simulate_common(g, a, seed)
            })?;
            let mut alive: Vec<usize> = (0..cand.len())
                .filter(|&idx| out.action_results[idx].count() > 0)
                .collect();
            if alive.is_empty() {
                bail!("全 120 粗筛阶段所有候选 rollout 均失败，搜索结果不可用");
            }
            sort_alive_by_score(&out, &mut alive);
            (alive, None)
        };
        // 保送手写 argmax + route 预设（合规且粗筛有样本者）：n=16 噪声不得
        // 把预设 / 手写方案淘汰出 Top-24，精搜才有机会与蒸馏头偏离方案配对比较。
        let protected_local: Vec<usize> = advice_protected_indices(game, actions, hand_index)
            .into_iter()
            .filter_map(|orig_index| {
                let local = orig.iter().position(|&idx| idx == orig_index)?;
                // alive 此时未截断，含 local 即粗筛有样本（与原 hand_ok 同口径）
                alive.contains(&local).then_some(local)
            })
            .collect();
        ensure_protected(&mut alive, &protected_local, ADVICE_RACE_COARSE_KEEP);
        alive.sort_unstable();
        let subset = alive.iter().map(|&local| cand[local].clone()).collect();
        let map = alive.iter().map(|&local| orig[local]).collect();
        Ok((subset, map, shadow))
    }

    /// 增强两阶段教诲粗筛（P0-2）：手写预剪 `prefilter_topk` → `coarse_n` CRN rollout → UCB / IF-UCB 保留 `keep_topk`
    fn coarse_filter_advice_ucb(
        &self,
        coarse: &FlatSearch<MatsuriGame>,
        game: &MatsuriGame,
        actions: &[Action],
        hand_index: usize,
        rng: &mut StdRng,
    ) -> Result<AdviceCoarseFilter> {
        let cfg = &self.scope.advice_coarse;
        // prune 已按硬约束过滤；hand 保送同样不得把被禁方案塞回来
        // （全被禁时 allowed 回落原集，hand 仍可保送，fail-open）
        let allowed = allowed_advice_indices(game, actions);
        let (mut pre_subset, mut pre_map, _) = self.prune(game, actions, cfg.prefilter_topk)?;
        if hand_index < actions.len()
            && allowed.contains(&hand_index)
            && !pre_map.contains(&hand_index)
        {
            let pos = pre_map.partition_point(|&orig| orig < hand_index);
            pre_map.insert(pos, hand_index);
            pre_subset.insert(pos, actions[hand_index].clone());
        }
        let out = coarse.search_with_terminal(game, &pre_subset, rng, |g, a, seed| {
            let out = coarse.simulate_common_extract(g, a, seed, seed, MatsuriTerminal::of)?;
            Ok(self.with_utility_score(out))
        })?;
        let use_darc = !self.is_utility_mode() && self.scope.darc.is_enabled();
        let lambda = if use_darc {
            let z_luck = self.peek_current_z_luck(game.turn());
            risk::effective_lambda(&self.scope.darc.risk(), z_luck, self.build_gate(game))
        } else {
            0.0
        };
        let ordered = out
            .ordered_rollouts
            .as_ref()
            .map(|o| o.per_candidate.as_slice());
        let mut scored: Vec<(usize, f64)> = (0..pre_subset.len())
            .filter(|&local| out.action_results[local].count() > 0)
            .map(|local| {
                let rank_score = if use_darc
                    && let Some(row) = ordered.and_then(|rows| rows.get(local))
                {
                    let finite: Vec<f64> = row
                        .iter()
                        .filter_map(|v| (*v).filter(|x| x.is_finite()))
                        .collect();
                    risk::objective_estimate_with_se(&finite, self.scope.darc.alpha, lambda)
                        .filter(|(_, j_hat, _)| j_hat.is_finite())
                        .map_or_else(
                            || mean_ucb(&out.action_results[local], out.radical_factor, cfg.ucb_z),
                            |(_, j_hat, se_if)| {
                                j_hat + cfg.ucb_z * if se_if.is_finite() { se_if } else { 0.0 }
                            },
                        )
                } else {
                    mean_ucb(&out.action_results[local], out.radical_factor, cfg.ucb_z)
                };
                (pre_map[local], rank_score)
            })
            .collect();
        if scored.is_empty() {
            bail!("教诲粗筛阶段所有候选 rollout 均失败，搜索结果不可用");
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut alive: Vec<usize> = scored.into_iter().map(|(orig, _)| orig).collect();
        let shadow = self.scope.sau.is_enabled().then(|| {
            alive
                .iter()
                .take(ADVICE_RACE_COARSE_SHADOW)
                .copied()
                .collect()
        });
        // 保送手写 argmax + route 预设（合规且粗筛有样本者；预设已由 prune
        // 保送进预剪集，这里再保证它不被 UCB 粗筛淘汰出 keep_topk）
        let protected: Vec<usize> = advice_protected_indices(game, actions, hand_index)
            .into_iter()
            .filter(|index| alive.contains(index))
            .collect();
        ensure_protected(&mut alive, &protected, cfg.keep_topk);
        alive.sort_unstable();
        let subset = alive.iter().map(|&idx| actions[idx].clone()).collect();
        Ok((subset, alive, shadow))
    }

    /// 对教诲候选执行当前配置的粗筛阶段，返回晋级候选在 `actions` 中的原始下标（供评测工具审计召回率）
    ///
    /// 在 `Race + advice_full_race` 且 `search_n` 大于粗筛样本数时运行阶段 1 粗筛；
    /// 否则按当前方案返回全量下标或手写预剪下标。
    pub fn filter_advice_coarse_indices(
        &self,
        game: &MatsuriGame,
        actions: &[Action],
        rng: &mut StdRng,
    ) -> Result<Vec<usize>> {
        if self.scope.scheme == SearchSchemeKind::Race
            && self.scope.advice_full_race
            && actions.len() > ADVICE_COARSE_TOPK
        {
            if let Some(coarse) = &self.advice_full_coarse {
                let scored = self.fallback.score_actions(game, actions)?;
                let hand = compliant_hand_index(game, actions, &scored);
                let (_, map, _) =
                    self.coarse_filter_advice_full(coarse, game, actions, hand, rng)?;
                return Ok(map);
            }
            // 无粗筛器时精搜直接吃全集，审计口径同样只报硬约束允许集
            return Ok(allowed_advice_indices(game, actions));
        }
        let topk = match self.scope.scheme {
            SearchSchemeKind::Sh | SearchSchemeKind::Race => ADVICE_COARSE_TOPK,
            SearchSchemeKind::Ucb => ADVICE_FINE_TOPK,
        };
        let (_, map, _) = self.prune(game, actions, topk)?;
        Ok(map)
    }

    /// 将教诲动作格式化为展示描述（其余动作回落 `decision_label`）
    pub(crate) fn describe_advice_action(game: &MatsuriGame, action: &Action) -> String {
        match action {
            Action::AssignAdvice(assign) => {
                assign.describe(&game.advice_slots(), &game.advice_fused())
            }
            other => other.decision_label(),
        }
    }
}

/// 计算单候选的均值上置信界 `mean + ucb_z * se`（样本不足或标准差非有限时 SE 记 0）
fn mean_ucb(res: &ActionResult, radical_factor: f64, ucb_z: f64) -> f64 {
    let mean = res.weighted_mean(radical_factor);
    let n = res.count();
    let se = if n > 1 {
        let sd = res.stdev();
        if sd.is_finite() {
            sd / (n as f64).sqrt()
        } else {
            0.0
        }
    } else {
        0.0
    };
    mean + ucb_z * se
}

/// 按搜索分（SAU / APEX 下即效用值）降序排列存活候选；同分按原下标升序
fn sort_alive_by_score<S>(out: &SearchOutput<Action, S>, alive: &mut [usize]) {
    alive.sort_by(|&a, &b| {
        out.action_results[b]
            .weighted_mean(out.radical_factor)
            .total_cmp(&out.action_results[a].weighted_mean(out.radical_factor))
            .then_with(|| a.cmp(&b))
    });
}
