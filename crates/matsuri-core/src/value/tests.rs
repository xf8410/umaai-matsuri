//! `value::Model` 单元测试（拆分自 `value/model.rs` 以保持文件精炼）

use super::*;
use crate::testing::sample_game;

#[test]
fn flags_value_signs_benefit_and_harm() {
    let game = sample_game();
    let cfg = TrainerConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    let good = UmaFlags {
        good_trainer: true,
        ..Default::default()
    };
    let bad = UmaFlags {
        bad_trainer: true,
        ill: Ill::BAD_TRAINER,
        ..Default::default()
    };
    assert!(
        model.flags_value(Some(&good), 1.0) > 0.0,
        "加好调应为正收益"
    );
    assert!(model.flags_value(Some(&bad), 1.0) < 0.0, "加不调应为负收益");
    assert_eq!(
        model.flags_value(Some(&bad), -1.0),
        -model.flags_value(Some(&bad), 1.0),
        "移除与添加应反号"
    );
    assert_eq!(
        model.flags_value(Some(&bad), 1.0),
        -40.0,
        "BAD_TRAINER 不应双计"
    );
}

#[test]
fn assignment_value_rejects_out_of_range_slots() {
    let game = sample_game();
    let cfg = TrainerConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    assert!(
        model
            .assignment_value(&AdviceAssignment([9, 0, 0, 0, 0]))
            .is_infinite()
    );
}

/// 义务自选赛参与打分：有 freeRaces 的马娘在区间内 Race 可比较；无义务 + self_race=false 时不参与
#[test]
fn race_value_uses_free_race_urgency() {
    let mut game = crate::testing::sample_game_with_uma(102102);
    game.turn = 47;
    game.plan = game.derive_plan();
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    assert!(
        model.action_value(&Action::Race).is_finite(),
        "义务补足时自选赛应参与打分"
    );

    // 100101（特别周）无义务自选赛；显式指定，避免受默认测试马娘切换影响
    let mut plain = crate::testing::sample_game_with_uma(100101);
    plain.turn = 47;
    plain.plan = plain.derive_plan();
    let model = Model::new(&plain, &plain.config.deck.trainer).expect("模型");
    assert!(
        model.action_value(&Action::Race).is_infinite(),
        "无义务 + self_race=false 时自选赛不参与比较"
    );
}

/// 适性价差：同为 G1，D 组合（泥英）的自选赛估值低于 A 组合（草中）
#[test]
fn race_value_discounts_low_aptitude_combination() {
    let mut game = crate::testing::sample_game_with_uma(107101);
    game.turn = 20;
    game.plan = game.derive_plan();
    let cfg = TrainerConfig {
        self_race: true,
        ..TrainerConfig::default()
    };
    let mut tables = std::collections::BTreeMap::new();
    tables.insert("turf_mid".to_string(), vec![1; 72]);
    tables.insert("dirt_mile".to_string(), vec![2; 72]);
    game.apply_race_aptitudes(&tables, [7, 4], [3, 6, 7, 4], 4)
        .expect("合并等级表");
    let model = Model::new(&game, &cfg).expect("模型");
    let a_value = model.action_value(&Action::Race);

    // G1 改由泥英（泥 D）提供、草中降为 G2：合并等级仍是 G1，估值应打折
    tables.insert("turf_mid".to_string(), vec![2; 72]);
    tables.insert("dirt_mile".to_string(), vec![1; 72]);
    game.apply_race_aptitudes(&tables, [7, 4], [3, 6, 7, 4], 4)
        .expect("合并等级表");
    assert_eq!(game.base.race_grades[20], 1, "合并等级仍为 G1");
    let model = Model::new(&game, &cfg).expect("模型");
    let d_value = model.action_value(&Action::Race);
    assert!(
        d_value < a_value,
        "D 组合 G1 估值 {d_value} 应低于 A 组合 G1 {a_value}"
    );
}

/// 大胃王：体力充足时避开变胖风险；体力见底时吃大份
#[test]
fn big_eater_choice_follows_vital() {
    let mut game = sample_game();
    let event = Data::get()
        .expect("数据已初始化")
        .events
        .uma_events
        .iter()
        .find(|event| event.id == 5010)
        .expect("大胃王事件")
        .clone();
    game.uma_mut().vital = 90;
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    let high_small = model.event_choice_value(5010, 0, &event.choices[0]);
    let high_big = model.event_choice_value(5010, 1, &event.choices[1]);
    assert!(high_small > high_big, "体力充足时避免变胖风险");
    game.uma_mut().vital = 5;
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    let low_small = model.event_choice_value(5010, 0, &event.choices[0]);
    let low_big = model.event_choice_value(5010, 1, &event.choices[1]);
    assert!(low_big > low_small, "体力见底时吃大份");
}

/// 追加稽古兑现判断：稽古也按「训练位参与者」判定（与 `try_kensan` 同口径）
#[test]
fn kensan_bonus_uses_participants_for_keiko() {
    let mut game = sample_game();
    game.acquire_advice();
    game.set_advice_fused([701, 0, 0, 0, 0]);
    game.acts.level = [5; 5];
    game.kensan_pending = true;
    let person = game
        .persons
        .iter()
        .position(|person| person.act == Some(0))
        .expect("演目 0 应有担当");
    // 研鑽担当放在训练位 2（非它自己的演目位）
    game.base.distribution = vec![vec![], vec![], vec![person as i32], vec![], vec![]];
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    assert!(
        model.kensan_bonus(&Action::ActTrain(2)) > 0.0,
        "稽古训练位的参与者含研鑽担当 → 应兑现追加稽古"
    );
    assert_eq!(
        model.kensan_bonus(&Action::ActTrain(0)),
        0.0,
        "研鑽演目自己的稽古位没有担当 → 不应兑现"
    );
    assert!(
        model.kensan_bonus(&Action::Train(2)) > 0.0,
        "普通训练与稽古同口径"
    );
    assert_eq!(model.kensan_bonus(&Action::Race), 0.0);
}

/// 教诲分配：价值矩阵会把 801 槽放到担当数最多的演目（与 apply_assignment 硬约束同口径）
#[test]
fn assignment_puts_801_on_most_assigned_act() {
    let mut game = sample_game();
    game.acquire_advice();
    game.set_advice_fused([801, 0, 0, 0, 0]);
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    let candidates = game.assignment_candidates();
    let best = candidates
        .iter()
        .max_by(|left, right| {
            model
                .assignment_value(left)
                .partial_cmp(&model.assignment_value(right))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .expect("120 个候选")
        .to_owned();
    let mut probe = game.clone();
    probe.apply_assignment(&best).expect("合法分配");
    let counts: Vec<usize> = (0..5)
        .map(|act| {
            probe
                .persons
                .iter()
                .filter(|person| person.act == Some(act))
                .count()
        })
        .collect();
    let target = (0..5)
        .max_by_key(|act| (counts[*act], usize::MAX - *act))
        .expect("5 演目");
    let slot = (0..5)
        .find(|act| probe.advice_fused()[*act] == 801)
        .expect("801 已分配");
    assert_eq!(slot, target, "801 应落在担当数最多的演目（{counts:?}）");
}

/// 五维边际评分：正增量有分、到上限后为 0
#[test]
fn status_marginal_saturates_at_limit() {
    let mut game = sample_game();
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    assert!(model.status_gain(&[50, 0, 0, 0, 0]) > 0.0, "速度增量应有分");
    let limit = game.uma().five_status_limit[0];
    game.uma_mut().five_status[0] = limit;
    let model = Model::new(&game, &game.config.deck.trainer).expect("模型");
    assert_eq!(
        model.status_gain(&[50, 0, 0, 0, 0]),
        0.0,
        "到上限后边际为 0"
    );
}

/// 溢出层：按生效上限标记近顶轴，只放大非近顶轴；全 0 时因子恒 1
#[test]
fn overflow_tilts_away_from_capped_axis() {
    let mut game = sample_game();
    let limit = game.uma().five_status_limit[0];
    game.uma_mut().five_status[0] = limit;
    let mut cfg = game.config.deck.trainer.clone();
    cfg.overflow = crate::deck_config::OverflowConfig {
        margin: 0.01,
        tilt: 0.5,
        keep: 0.0,
    };
    let model = Model::new(&game, &cfg).expect("模型");
    assert!(model.ctx.near_cap[0], "速顶满应标记近顶");
    assert_eq!(model.ctx.overflow_factor[0], 1.0, "近顶轴不再额外压低");
    assert!(
        model.ctx.overflow_factor[3] > 1.0,
        "非近顶轴应被放大: {:?}",
        model.ctx.overflow_factor
    );

    cfg.overflow = crate::deck_config::OverflowConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    assert_eq!(model.ctx.overflow_factor, [1.0; 5], "全 0 = 关闭");
}

/// 溢出保留：主属性顶满时，速训练的副属性 / PT 仍给 `keep` 加分
#[test]
fn overflow_keep_preserves_secondary_value_when_main_capped() {
    let mut game = sample_game();
    game.uma_mut().five_status[0] = game.uma().five_status_limit[0];
    let mut cfg = game.config.deck.trainer.clone();
    cfg.overflow = crate::deck_config::OverflowConfig {
        margin: 0.0,
        tilt: 0.0,
        keep: 0.0,
    };
    let without = Model::new(&game, &cfg)
        .expect("模型")
        .action_value(&Action::Train(0));
    cfg.overflow.keep = 0.2;
    let with = Model::new(&game, &cfg)
        .expect("模型")
        .action_value(&Action::Train(0));
    assert!(
        with > without,
        "keep 应保留速训练的副属性 / PT 价值: {without} -> {with}"
    );
}

/// 末段稽古：第三年合宿后～T71 的普通回合，满槽数超过剩余普通回合时给满槽加分
#[test]
fn endgame_keiko_pressure_boosts_full_gauges() {
    let mut game = crate::testing::sample_game_with_uma(106301);
    game.turn = 70;
    game.plan = game.derive_plan();
    game.acts.gauge = [5; 5];
    game.acts.level = [9; 5];
    let mut cfg = game.config.deck.trainer.clone();
    cfg.endgame = crate::deck_config::EndgameConfig {
        keiko: 250.0,
        scarcity: 1.0,
        level: 80.0,
        normal_penalty: 120.0,
    };
    let model = Model::new(&game, &cfg).expect("模型");
    assert!(model.ctx.endgame, "T70 应进入末段窗口");
    assert!(
        model.ctx.endgame_pressure > 0.0,
        "满槽 5 > 剩余普通回合 1，应有超额压力"
    );
    assert!(
        model.endgame_keiko_bonus(&Action::ActTrain(3)) > 0.0,
        "满槽稽古应有加分"
    );
    assert_eq!(
        model.endgame_keiko_bonus(&Action::Train(3)),
        0.0,
        "普通训练不吃稽古加分"
    );

    // 普通训练的机会成本：pressure 越高扣得越多
    let before = model.action_value(&Action::Train(3));
    cfg.endgame.normal_penalty = 0.0;
    let model = Model::new(&game, &cfg).expect("模型");
    let after = model.action_value(&Action::Train(3));
    assert!(
        before < after,
        "普通训练应被末段机会成本压低: {before} vs {after}"
    );
}

/// 末段窗口不含 URA：T72 起不进入，避免了把全稽古回合当成“浪费”
#[test]
fn endgame_window_excludes_ura() {
    let mut game = crate::testing::sample_game_with_uma(106301);
    game.turn = 72;
    game.plan = game.derive_plan();
    game.acts.gauge = [5; 5];
    let mut cfg = game.config.deck.trainer.clone();
    cfg.endgame = crate::deck_config::EndgameConfig {
        keiko: 250.0,
        scarcity: 1.0,
        level: 80.0,
        normal_penalty: 120.0,
    };
    let model = Model::new(&game, &cfg).expect("模型");
    assert!(!model.ctx.endgame, "URA 回合不进入末段窗口");
    assert_eq!(model.ctx.endgame_pressure, 0.0);
    assert_eq!(model.endgame_keiko_bonus(&Action::ActTrain(3)), 0.0);
}

/// 末段窗口从第三年合宿结束时开始：T63（合宿中）不进入，T64 进入
#[test]
fn endgame_window_starts_after_third_camp() {
    let mut game = crate::testing::sample_game_with_uma(106301);
    game.turn = 63;
    game.plan.camp_zone = true;
    game.plan.race = false;
    game.plan.ura_period = false;
    game.forced_rest = false;
    let cfg = game.config.deck.trainer.clone();
    let model = Model::new(&game, &cfg).expect("模型");
    assert!(!model.ctx.endgame, "合宿中不进入末段窗口");

    game.turn = 64;
    game.plan.camp_zone = false;
    let model = Model::new(&game, &cfg).expect("模型");
    assert!(model.ctx.endgame, "第三年合宿结束时起进入末段窗口");
}

/// 友人出行满体满心情闲置惩罚：满体绝好调扣分；低体 / 掉心情 / 检查点紧迫豁免；scale=0 关闭；固定门槛 55 精确生效
#[test]
fn friend_outing_idle_penalty_applies_and_exempts() {
    let mut game = sample_game();
    game.turn = 10;
    game.plan = game.derive_plan();
    game.uma_mut().vital = 90;
    game.uma_mut().motivation = 5;
    assert!(
        !game.is_checkpoint_tight(FRIEND_OUTING_CHECKPOINT_HORIZON),
        "T10 不应处于检查点紧迫窗口"
    );

    let cfg_on = TrainerConfig {
        friend_outing_early: false,
        friend_outing_idle_scale: 1.0,
        friend_outing_idle_vital: 0,
        ..TrainerConfig::default()
    };

    let mut cfg_off = cfg_on.clone();
    cfg_off.friend_outing_idle_scale = 0.0;

    let penalized = Model::new(&game, &cfg_on)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    let unpenalized = Model::new(&game, &cfg_off)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    assert!(
        penalized < unpenalized - 100.0,
        "满体绝好调非检查点紧迫时应扣分: {penalized} vs {unpenalized}"
    );

    // 低体豁免
    game.uma_mut().vital = 30;
    let low_on = Model::new(&game, &cfg_on)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    let low_off = Model::new(&game, &cfg_off)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    assert_eq!(low_on, low_off, "低体应豁免满体惩罚");

    // 掉心情（motivation <= 4）豁免
    game.uma_mut().vital = 90;
    game.uma_mut().motivation = 4;
    let mood_on = Model::new(&game, &cfg_on)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    let mood_off = Model::new(&game, &cfg_off)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    assert_eq!(mood_on, mood_off, "干劲 <= 4 应豁免满体惩罚");

    // 检查点紧迫（is_checkpoint_tight(6)）豁免：T18 距 T23 检查点 5 回合且演目未达标
    game.turn = 18;
    game.plan = game.derive_plan();
    game.acts.level = [1; 5];
    game.uma_mut().vital = 90;
    game.uma_mut().motivation = 5;
    assert!(
        game.is_checkpoint_tight(FRIEND_OUTING_CHECKPOINT_HORIZON),
        "T18 Lv1 应命中检查点紧迫"
    );
    let tight_on = Model::new(&game, &cfg_on)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    let tight_off = Model::new(&game, &cfg_off)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    assert_eq!(tight_on, tight_off, "检查点紧迫时应豁免满体惩罚");

    // 默认固定门槛 55 精确生效：54 不扣，55 扣分
    game.turn = 10;
    game.plan = game.derive_plan();
    let cfg_fixed = TrainerConfig::default();
    assert_eq!(cfg_fixed.friend_outing_idle_vital, 55);
    game.uma_mut().vital = 54;
    let at_54 = Model::new(&game, &cfg_fixed)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    let at_54_off = Model::new(&game, &cfg_off)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    assert_eq!(at_54, at_54_off, "固定门槛 55 下 vital=54 不应扣分");

    game.uma_mut().vital = 55;
    let at_55 = Model::new(&game, &cfg_fixed)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    let at_55_off = Model::new(&game, &cfg_off)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    assert!(
        (at_55_off - at_55 - HIGH_VITAL_IDLE_PENALTY).abs() < 1e-6,
        "固定门槛 55 下 vital=55 应精确扣除基础闲置惩罚: diff={}",
        at_55_off - at_55
    );
}

/// 第 3 段（809052013）高体时能看到选项 2 收益，同时仍按选项 1 回体施加满体惩罚
#[test]
fn friend_outing_step3_sees_choice2_and_keeps_idle_penalty() {
    let mut game = sample_game();
    game.turn = 10;
    game.plan = game.derive_plan();
    game.friend.out_used = vec![true, true, false, false, false];
    game.uma_mut().vital = game.uma().max_vital;
    game.uma_mut().motivation = 5;

    let event = Data::get()
        .expect("数据已初始化")
        .events
        .friend_events
        .get("3")
        .expect("友人第 3 段事件");
    assert!(event.choices.len() >= 2, "友人第 3 段应有双选项");

    let cfg_off = TrainerConfig {
        friend_outing_early: false,
        friend_outing_idle_scale: 0.0,
        friend_outing_idle_vital: 0,
        ..TrainerConfig::default()
    };

    let model_off = Model::new(&game, &cfg_off).expect("模型");
    let c0 = model_off.event_choice_value(event.id, 0, &event.choices[0]);
    let c1 = model_off.event_choice_value(event.id, 1, &event.choices[1]);
    assert!(
        c1 > c0,
        "满体时第 3 段选项 2（三维/PT）期望应高于选项 1（回体）: c0={c0}, c1={c1}"
    );
    let val_off = model_off.action_value(&Action::FriendOuting);
    let expected_off = c1 + model_off.resource_value(&Action::FriendOuting);
    assert!(
        (val_off - expected_off).abs() < 1e-6,
        "friend_outing_value 应取全选项最优期望: val={val_off}, expected={expected_off}"
    );

    // 动态门槛下仍按选项 1 的大回体（base_vital=50）计算溢出门槛（clamp 到 50），vital=55 仍受惩罚
    game.uma_mut().vital = 55;
    let mut cfg_on = cfg_off.clone();
    cfg_on.friend_outing_idle_scale = 1.0;
    let val_on = Model::new(&game, &cfg_on)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    let val_off_55 = Model::new(&game, &cfg_off)
        .expect("模型")
        .action_value(&Action::FriendOuting);
    assert!(
        val_on < val_off_55 - 100.0,
        "第 3 段 vital=55 应按选项 1 回体门槛受满体惩罚: on={val_on}, off={val_off_55}"
    );
}

/// 纯变胖（`Ill::FAT`）保健室估值应随体力单调下降，高体时施加满体闲置惩罚
#[test]
fn clinic_value_fat_penalizes_high_vital() {
    let mut game = sample_game();
    game.uma_mut().flags.ill.insert(Ill::FAT);
    let cfg = TrainerConfig::default();

    game.uma_mut().vital = 30;
    let low = Model::new(&game, &cfg)
        .expect("模型")
        .action_value(&Action::Clinic);
    game.uma_mut().vital = 90;
    let high = Model::new(&game, &cfg)
        .expect("模型")
        .action_value(&Action::Clinic);
    assert!(
        low > high + 200.0 && high < 0.0,
        "纯变胖高体保健室应显著低于低体且为负: low={low}, high={high}"
    );
}

/// 阶段 0 物理修复验证：满干劲截断、合宿休息治胖、普通出行抓娃娃条件门控、W2/W4 教诲上下文
#[test]
fn stage0_physical_and_advice_context_fixes() {
    let cfg = TrainerConfig::default();

    // 1. 干劲满档（5）截断：+1 干劲不再额外加分
    let mut g_mot = sample_game();
    g_mot.uma_mut().vital = 50;
    let av = ActionValue {
        motivation: 1,
        ..Default::default()
    };
    g_mot.uma_mut().motivation = 4;
    let v_from_4 = Model::new(&g_mot, &cfg).expect("m4").value_of(&av);
    g_mot.uma_mut().motivation = 5;
    let v_from_5 = Model::new(&g_mot, &cfg).expect("m5").value_of(&av);
    assert!(
        (v_from_4 - cfg.weights.motivation).abs() < 1e-6 && v_from_5.abs() < 1e-6,
        "干劲满档应截断为 0: from4={v_from_4}, from5={v_from_5}"
    );

    // 2. 合宿休息治胖：变胖时 camp_rest 估值精确高出 weights.fat
    let mut g_camp = sample_game();
    g_camp.turn = 36;
    g_camp.plan = g_camp.derive_plan();
    assert!(g_camp.plan.camp_rest);
    g_camp.uma_mut().vital = 40;
    g_camp.uma_mut().motivation = 5;
    let clean_rest = Model::new(&g_camp, &cfg)
        .expect("clean")
        .action_value(&Action::Rest);
    g_camp.uma_mut().flags.ill.insert(Ill::FAT);
    let fat_rest = Model::new(&g_camp, &cfg)
        .expect("fat")
        .action_value(&Action::Rest);
    assert!(
        (fat_rest - clean_rest - cfg.weights.fat).abs() < 1e-6,
        "合宿休息应计入治胖收益: clean={clean_rest}, fat={fat_rest}"
    );

    // 3. 普通出行抓娃娃门控：turn < 24 或 doll=true 时估值低于 turn >= 24 && !doll
    let mut g_out = sample_game();
    g_out.uma_mut().vital = 50;
    g_out.uma_mut().motivation = 4;
    g_out.turn = 20;
    g_out.plan = g_out.derive_plan();
    let v_t20 = Model::new(&g_out, &cfg)
        .expect("t20")
        .action_value(&Action::NormalOuting);
    g_out.uma_mut().flags.doll = true;
    let v_t20_done = Model::new(&g_out, &cfg)
        .expect("t20_done")
        .action_value(&Action::NormalOuting);
    g_out.uma_mut().flags.doll = false;
    g_out.turn = 25;
    g_out.plan = g_out.derive_plan();
    let v_t25 = Model::new(&g_out, &cfg)
        .expect("t25")
        .action_value(&Action::NormalOuting);
    g_out.uma_mut().flags.doll = true;
    let v_t25_done = Model::new(&g_out, &cfg)
        .expect("t25_done")
        .action_value(&Action::NormalOuting);
    assert!(
        (v_t20 - v_t20_done).abs() < 1e-6 && v_t25 > v_t25_done + 30.0,
        "抓娃娃仅在 turn>=24 && !doll 时叠加: t20={v_t20}, t20_done={v_t20_done}, t25={v_t25}, t25_done={v_t25_done}"
    );

    // 4. W2(T23) / W4(T47) End 检查点与第 2 批神驹可见性修复
    let mut g_w4 = sample_game();
    g_w4.turn = 47;
    g_w4.stage = Stage::End;
    g_w4.plan = g_w4.derive_plan();
    g_w4.acts.level = [5; 5];
    g_w4.check_points[1] = crate::data::CheckPointResult::GreatSuccess;
    let m_w4_gs = Model::new(&g_w4, &cfg).expect("w4_gs");
    let cp = m_w4_gs.ctx.checkpoint.as_ref().expect("应指向 T67 检查点");
    assert_eq!(
        cp.required, 6,
        "T47 End 应瞄准 T67(Lv6) 而非刚结算的 T47(Lv5)"
    );
    let feats_gs = m_w4_gs.advice_slot_features();
    let persons_gs: f32 = (0..5)
        .map(|act| feats_gs[act][0][crate::ADVICE_EFFECT_DIM + 1] * 5.0)
        .sum();
    g_w4.check_points[1] = crate::data::CheckPointResult::Success;
    let feats_ok = Model::new(&g_w4, &cfg)
        .expect("w4_ok")
        .advice_slot_features();
    let persons_ok: f32 = (0..5)
        .map(|act| feats_ok[act][0][crate::ADVICE_EFFECT_DIM + 1] * 5.0)
        .sum();
    assert!(
        (persons_gs - persons_ok - 5.0).abs() < 1e-4,
        "W4(T47 End) 大成功应纳入第 2 批 5 名神驹: gs={persons_gs}, ok={persons_ok}"
    );
}

/// 友人出行解锁事件（`809052004`）：两选项均解锁，不选项 1 叠加解锁估值；按数值满体选 2、低体选 1
#[test]
fn friend_out_unlock_has_no_choice1_unlock_bonus() {
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use umasim::game::Trainer;

    let mut game = sample_game();
    game.turn = 8;
    game.plan = game.derive_plan();
    game.uma_mut().vital = game.uma().max_vital;
    game.uma_mut().motivation = 5;

    let event = Data::get()
        .expect("数据已初始化")
        .events
        .friend_events
        .get("out")
        .expect("友人出行解锁事件");
    assert_eq!(event.id, crate::game::event::FRIEND_OUT_EVENT_ID);
    assert_eq!(event.choices.len(), 2);

    let cfg = TrainerConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    let c0 = model.event_choice_value(event.id, 0, &event.choices[0]);
    let c1 = model.event_choice_value(event.id, 1, &event.choices[1]);
    assert!(
        c1 > c0,
        "T8 满体绝好调下按数值选项 2 应领先选项 1: c0={c0}, c1={c1}"
    );
    assert!(
        (c0 - c1).abs() < 1_000.0,
        "选项 1 不应叠加解锁估值，差值应仅为数值差: c0={c0}, c1={c1}"
    );

    let trainer = crate::MatsuriTrainer::new(crate::MatsuriConfig::default());
    let mut rng = StdRng::seed_from_u64(1);
    let chosen = trainer
        .select_event_choice(&game, event, &event.choices, &mut rng)
        .expect("事件决策");
    assert_eq!(chosen, 1, "手写基策在 T8 满体绝好调下应按数值选选项 2");

    // 体力不足：选项 1 的 +25 体力转成正收益，应选回体
    game.uma_mut().vital = 50;
    let model_low = Model::new(&game, &cfg).expect("低体模型");
    let low_c0 = model_low.event_choice_value(event.id, 0, &event.choices[0]);
    let low_c1 = model_low.event_choice_value(event.id, 1, &event.choices[1]);
    assert!(
        low_c0 > low_c1,
        "体力 50 绝好调下选项 1 应领先选项 2: c0={low_c0}, c1={low_c1}"
    );
    let mut rng_low = StdRng::seed_from_u64(1);
    assert_eq!(
        trainer
            .select_event_choice(&game, event, &event.choices, &mut rng_low)
            .expect("低体事件决策"),
        0,
        "体力 50 手写基策应选回体的选项 1"
    );

    // URA 期（T72+）仍按直接数值比较
    game.uma_mut().vital = game.uma().max_vital;
    game.turn = 72;
    game.plan = game.derive_plan();
    let model_ura = Model::new(&game, &cfg).expect("URA 模型");
    let ura_c0 = model_ura.event_choice_value(event.id, 0, &event.choices[0]);
    let ura_c1 = model_ura.event_choice_value(event.id, 1, &event.choices[1]);
    assert!(
        ura_c1 > ura_c0,
        "URA 期满体按直接数值比较: ura_c0={ura_c0}, ura_c1={ura_c1}"
    );
}

/// 体力教诲物理因子：智力稽古回体，501 槽在智力位估值归零、方案分低于非智力位
/// （game6356 turn24–35 的 501 放智力回归）
#[test]
fn vital_advice_zero_on_wit_act() {
    let mut game = sample_game();
    game.acquire_advice();
    let cfg = game.config.deck.trainer.clone();
    let model = Model::new(&game, &cfg).expect("模型");
    let actx = model.build_advice_ctx();
    let effect = AdviceSlotEffect {
        keiko_vital_cost_drop: 15,
        ..AdviceSlotEffect::default()
    };
    assert_eq!(
        model.slot_value(&effect, 4, &actx),
        0.0,
        "智力稽古体力 +5，体力打折在智力位应零效果"
    );
    assert!(
        model.slot_value(&effect, 0, &actx) > 0.0,
        "速演目稽古体力 -25，体力打折应有正价值"
    );
    // 方案层：slots = [101, 201, 301, 401, 501]，501 在智力位 vs 换到根性位
    let wit = model.assignment_value(&AdviceAssignment([0, 1, 2, 3, 4]));
    let guts = model.assignment_value(&AdviceAssignment([0, 1, 2, 4, 3]));
    assert!(
        wit < guts,
        "501 智力位方案分应低于非智力位: wit={wit}, guts={guts}"
    );
}

/// 得意率 / 灵感率本职加权：根性演目担当全是速卡时，201 放速 > 放根
/// （game6356 turn12–23 的 201 放根性回归；此处根性有卡担当，隔离硬约束只验估值）
#[test]
fn deyilv_prefers_native_act_over_guts_with_speed_cards() {
    let mut game = sample_game();
    game.acquire_advice();
    // 编组卡先全回本职演目，再把一张速卡派到根性演目：根性担当全为速卡、本职卡 0
    let deck_len = game.base.deck.len();
    let mut speed_persons = Vec::new();
    for index in 0..deck_len {
        let card_type = game.base.deck[index].card_type;
        if (0..5).contains(&card_type) {
            game.persons[index].act = Some(card_type as usize);
            if card_type == 0 {
                speed_persons.push(index);
            }
        }
    }
    assert!(speed_persons.len() >= 2, "默认卡组应有 2 张速卡");
    game.persons[speed_persons[1]].act = Some(3);

    let mut cfg = game.config.deck.trainer.clone();
    cfg.status_weights = [1.0, 0.5, 0.4, 0.15, 0.85];
    cfg.advice.milestone = 0.0;
    let model = Model::new(&game, &cfg).expect("模型");
    let mut actx = model.build_advice_ctx();
    assert_eq!(actx.native_cards[3], 0.0, "根性演目本职卡应为 0");
    assert!(actx.cards[3] > 0.0, "根性演目担当应有速卡");
    // 隔离担当份额 / 余量差异，只比本职加权本身
    actx.share = [0.2; 5];
    actx.headroom = [1.0; 5];

    let deyilv = AdviceSlotEffect {
        deyilv: 50,
        ..AdviceSlotEffect::default()
    };
    let speed = model.slot_value(&deyilv, 0, &actx);
    let guts = model.slot_value(&deyilv, 3, &actx);
    assert!(
        speed > guts,
        "201 放速应高于放根（根担当全速卡）: speed={speed}, guts={guts}"
    );
    let hint = AdviceSlotEffect {
        hint_rate: 80,
        ..AdviceSlotEffect::default()
    };
    assert!(
        model.slot_value(&hint, 0, &actx) > model.slot_value(&hint, 3, &actx),
        "hint_rate 同口径本职加权"
    );
}

/// 构造根性演目（act3）0 编组卡担当、其余演目均有卡担当的局面（game6356 担当构成型）
fn game_with_zero_card_root() -> MatsuriGame {
    let mut game = sample_game();
    game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    let pattern = [0usize, 0, 1, 2, 4];
    let mut card_idx = 0usize;
    for person in &mut game.persons {
        if person.origin == PersonOrigin::Card {
            person.act = Some(pattern[card_idx % pattern.len()]);
            card_idx += 1;
        } else {
            person.act = None;
        }
    }
    game
}

/// 硬约束只禁真零：201→0 编组卡担当演目（act3）被禁且估值垫底；
/// 501→智力演目（act4）不硬禁（跨演目小正溢出），估值物理封顶软罚；
/// 転成槽（基础 id 仍在 slots）同口径，801 交换后按有效落位判定
#[test]
fn hard_constraints_forbid_201_zero_card_501_wit_soft_capped() {
    let game = game_with_zero_card_root();
    // assign[act] = 源槽下标；源槽 0..4 = 101/201/301/401/501
    let allowed = AdviceAssignment([1, 0, 2, 4, 3]); // 201→速，501→根
    let wit_501 = AdviceAssignment([1, 0, 2, 3, 4]); // 501→智
    let root_201 = AdviceAssignment([0, 2, 4, 1, 3]); // 201→根（0 卡），501→力
    assert!(!game.advice_assignment_forbidden(&allowed));
    assert!(
        !game.advice_assignment_forbidden(&wit_501),
        "501 智力位非真零，不应硬禁"
    );
    assert!(
        game.advice_assignment_forbidden(&root_201),
        "201 落 0 编组卡担当演目应被禁"
    );

    let cfg = TrainerConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    let allowed_value = model.assignment_value(&allowed);
    assert!(
        model.assignment_value(&wit_501) > allowed_value - 900_000.0,
        "501 智力位方案不应吃硬罚分（物理封顶软罚）"
    );
    let (wit_act, source_501, cap) = model
        .advice_501_wit_cap(&model.build_advice_ctx())
        .expect("501 槽应有物理封顶");
    assert_eq!((wit_act, source_501), (4, 4));
    assert!(cap.is_finite(), "封顶值应有限: {cap}");
    assert!(
        model.assignment_value(&root_201) < allowed_value - 900_000.0,
        "201 零卡位方案估值应垫底"
    );

    // 転成槽：201→701、501→601 后基础 id 仍在 slots，同样受约束
    let mut fused = game_with_zero_card_root();
    fused.set_advice_fused([0, 701, 0, 0, 601]);
    assert!(
        !fused.advice_assignment_forbidden(&wit_501),
        "601(fusion501) 智力位同样不硬禁"
    );
    assert!(
        fused.advice_assignment_forbidden(&root_201),
        "701(fusion201) 零卡位应被禁"
    );
    assert!(!fused.advice_assignment_forbidden(&allowed));

    // 801 有效落位：801 在 501 槽、目标演目为速（担当最多）。
    // 原始排列 201 在根的邻位，交换把 201 推进根（0 卡）→ 禁。
    let mut coop = game_with_zero_card_root();
    coop.set_advice_fused([0, 0, 0, 0, 801]);
    let swapped_out = AdviceAssignment([0, 1, 2, 3, 4]);
    assert!(
        !coop.advice_assignment_forbidden(&swapped_out),
        "801 交换后 201 未落 0 卡位，不应被禁"
    );
    let swapped_in = AdviceAssignment([1, 2, 3, 4, 0]);
    assert!(
        coop.advice_assignment_forbidden(&swapped_in),
        "801 交换把 201 推进 0 卡演目，应被禁"
    );
}

/// slot_value 物理因子：keiko 体力打折在智力位归零；得意率按本职加权，
/// 非本职卡折算、0 本职低轴演目封顶
#[test]
fn slot_value_physical_factors() {
    let game = game_with_zero_card_root();
    let cfg = TrainerConfig::default();
    let model = Model::new(&game, &cfg).expect("模型");
    let actx = model.build_advice_ctx();

    let vital_effect = AdviceSlotEffect {
        keiko_vital_cost_drop: 10,
        ..AdviceSlotEffect::default()
    };
    assert_eq!(
        model.slot_value(&vital_effect, 4, &actx),
        0.0,
        "智力稽古回体 +5，体力打折项应归零"
    );
    assert!(
        model.slot_value(&vital_effect, 0, &actx) > 0.0,
        "速力稽古体力 -25，体力打折项应为正"
    );

    // 得意率本职加权：把全部编组卡移出担当，只留一张速卡在根性演目（非本职），
    // 与同一张速卡在速演目（本职）对比 weighted 口径（经 slot_value 间接断言量级）
    let mut native_game = sample_game();
    native_game.set_advice(true, [101, 201, 301, 401, 501], [0; 5]);
    let speed_card = (0..native_game.base.deck.len())
        .find(|&index| native_game.base.deck[index].card_type == 0)
        .expect("默认卡组应有速卡");
    for (index, person) in native_game.persons.iter_mut().enumerate() {
        person.act = if index == speed_card { Some(0) } else { None };
    }
    let native_model = Model::new(&native_game, &cfg).expect("模型");
    let native_ctx = native_model.build_advice_ctx();
    assert_eq!(native_ctx.native_cards[0], 1.0);
    assert_eq!(native_ctx.native_cards[3], 0.0);

    let deyilv_effect = AdviceSlotEffect {
        deyilv: 50,
        hint_rate: 80,
        ..AdviceSlotEffect::default()
    };
    // 同一局面内根性位无卡：得意率 / 灵感率项为 0
    assert_eq!(native_model.slot_value(&deyilv_effect, 3, &native_ctx), 0.0);
    assert!(native_model.slot_value(&deyilv_effect, 0, &native_ctx) > 0.0);
}
