//! 赛程适性表回归：umaDB 全量掩码快照 + 离线继承适性覆盖
//!
//! 合并比赛表（八张「场地 × 距离」表按适性合并）上线时基线马娘不打自选赛，
//! 没有任何基线覆盖它；本文件用仓内真实 `data/umaDB.json` +
//! `data/ai_config.toml [presets.race_grades]` 逐匹复算掩码并以断言锁快照：
//! 表或数据一改（`gen_race_grades.py` 重跑、umaDB 重导出），聚合数值漂移
//! 就在这里失败，改之前先确认漂移合理再更新快照数值。

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;
use matsuri_core::deck_config::RaceAptitudeOverride;
use matsuri_core::testing::data_dir;
use matsuri_core::{DeckParams, MatsuriConfig, MatsuriData, build_game_with_aptitude};
use serde::Deserialize;
use umaai_core::Data;
use umaai_core::race_grades::merge_by_aptitude;

/// umaDB 一行（只取赛程相关字段）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UmaRow {
    proper_ground: [i32; 2],
    proper_distance: [i32; 4],
    races: Vec<i32>,
    #[serde(default)]
    free_races: Vec<FreeRace>,
    #[serde(default)]
    race_note: Option<String>,
}

/// 自选比赛义务区间（`grade` 缺省 = 不限等级）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FreeRace {
    start_turn: i32,
    end_turn: i32,
    count: usize,
    #[serde(default)]
    grade: Option<i32>,
}

/// `ai_config.toml` 的比赛等级表段
#[derive(Debug, Deserialize)]
struct AiConfig {
    presets: AiPresets,
}

/// `[presets]` 段（只取 `race_grades`）
#[derive(Debug, Deserialize)]
struct AiPresets {
    race_grades: BTreeMap<String, Vec<i32>>,
}

/// 掩码快照：raceNote 45 匹（上游 0.4.1 给烈焰快驹补 raceNote 后 +1） + freeRaces 121 匹逐匹复算（min 适性 = D，与三档配置一致）
///
/// - 每区间可赛回合数（合并等级非 0 且不低于区间 `grade` 门槛）≥ `count`，
///   否则该马娘义务不可达、整局必作废；
/// - 掩码回合与目标赛回合不重叠（目标赛不被掩码吞、也不能拿来凑义务场次）；
/// - 聚合快照：区间总数 / 可赛回合总数 / 最小余量锁死，表更新自动报警。
#[test]
fn free_race_mask_snapshot_all_uma() -> Result<()> {
    let root = data_dir();
    let rows: BTreeMap<String, UmaRow> =
        serde_json::from_str(&std::fs::read_to_string(root.join("umaDB.json"))?)?;
    let ai: AiConfig = toml::from_str(&std::fs::read_to_string(root.join("ai_config.toml"))?)?;
    let tables = &ai.presets.race_grades;

    assert_eq!(rows.len(), 276, "umaDB 马娘总数快照");
    let note_count = rows.values().filter(|row| row.race_note.is_some()).count();
    assert_eq!(note_count, 45, "raceNote 非空匹数快照");
    let free_count = rows
        .values()
        .filter(|row| !row.free_races.is_empty())
        .count();
    assert_eq!(free_count, 121, "freeRaces 非空匹数快照");

    let mut intervals = 0usize;
    let mut total_maskable = 0usize;
    let mut min_slack = usize::MAX;
    for (uma_id, row) in &rows {
        let merged = merge_by_aptitude(tables, row.proper_ground, row.proper_distance, 4);
        assert_eq!(merged.len(), 72, "{uma_id} 合并等级表应为 72 回合");
        for free in &row.free_races {
            intervals += 1;
            let mask_turns: Vec<i32> = (free.start_turn..=free.end_turn)
                .filter(|turn| {
                    let grade = merged[*turn as usize];
                    grade > 0 && free.grade.is_none_or(|limit| grade <= limit)
                })
                .collect();
            assert!(
                mask_turns.len() >= free.count,
                "{uma_id} 区间 T{}–{} 需 {} 场，可赛回合只有 {:?}",
                free.start_turn,
                free.end_turn,
                free.count,
                mask_turns
            );
            for turn in &mask_turns {
                assert!(
                    !row.races.contains(turn),
                    "{uma_id} 目标赛回合 T{turn} 被 freeRaces 掩码吞没"
                );
            }
            total_maskable += mask_turns.len();
            min_slack = min_slack.min(mask_turns.len() - free.count);
        }
    }
    assert_eq!(intervals, 148, "freeRaces 区间总数快照");
    assert_eq!(total_maskable, 1634, "全部区间可赛回合总数快照");
    assert_eq!(
        min_slack, 1,
        "最紧区间余量快照（106201/106202 grade=1 区间）"
    );

    // 最紧样本逐回合锁死：待兼诗歌剧 106201 grade=1 区间 T12–23 只剩 T22/T23
    let row = &rows["106201"];
    let merged = merge_by_aptitude(tables, row.proper_ground, row.proper_distance, 4);
    let g1_turns: Vec<i32> = (12..=23)
        .filter(|turn| merged[*turn as usize] == 1)
        .collect();
    assert_eq!(g1_turns, [22, 23], "106201 区间内 G1 回合快照");

    // game6356 实证回归：阿尔丹 T67 是目标赛（正式演出同回合），不得再漏登记
    for uma_id in ["107101", "107102"] {
        assert!(
            rows[uma_id].races.contains(&67),
            "{uma_id} 目标赛应含 T67，实际 {:?}",
            rows[uma_id].races
        );
    }
    // 特殊比赛全量核查回归（SPECIAL-RACE-AUDIT）：烈焰快驹 T58 安田記念
    // 漏登记、希望之城 JBC 应为 T68 而非错位的 T69
    assert!(
        rows["109201"].races.contains(&58),
        "109201 目标赛应含 T58，实际 {:?}",
        rows["109201"].races
    );
    assert!(
        rows["108101"].races.contains(&68) && !rows["108101"].races.contains(&69),
        "108101 目标赛应含 T68 且不含 T69，实际 {:?}",
        rows["108101"].races
    );
    Ok(())
}

/// 离线继承适性覆盖：阿尔丹 umaDB 泥 F 不启用泥地组合，覆盖继承后泥 D 后启用
///
/// 对照回合 T66：八表泥英 G1、草中 G2、standard G2；帧适性（草 A / 泥 D）
/// 合并出 G1，umaDB 静态适性合并出 G2。T67 草中 G1 两口径一致。
#[test]
fn offline_aptitude_override_aligns_with_frame() -> Result<()> {
    let root = data_dir();
    let static_data = Data::init(&root)?;
    let mut cfg = umaai::Config::load_with_overlay_file(&root, ".")?;
    cfg.sim.uma = 107101;
    let data = Arc::new(MatsuriData::load(&root)?.with_card_skills(static_data));

    let config = MatsuriConfig::default();
    let game = build_game_with_aptitude(&cfg, &config, Arc::clone(&data))?;
    assert_eq!(game.base.race_grades[66], 2, "umaDB 静态适性：T66 合并 G2");
    assert_eq!(game.base.race_grades[67], 1, "umaDB 静态适性：T67 合并 G1");

    let mut config = config;
    Arc::make_mut(&mut config.deck)
        .trainer
        .race_aptitude_override = Some(RaceAptitudeOverride {
        proper_ground: [7, 4],
        proper_distance: [3, 6, 7, 4],
    });
    let game = build_game_with_aptitude(&cfg, &config, data)?;
    assert_eq!(
        game.base.race_grades[66], 1,
        "继承后适性覆盖：T66 泥英组合启用，合并 G1"
    );
    assert_eq!(game.base.race_grades[67], 1, "继承后适性覆盖：T67 合并 G1");
    Ok(())
}

/// 覆盖值校验：适性档位越界（不在 1–8）直接拒绝，不静默回退
#[test]
fn aptitude_override_out_of_range_rejected() {
    let mut deck = DeckParams::default();
    deck.trainer.race_aptitude_override = Some(RaceAptitudeOverride {
        proper_ground: [7, 9],
        proper_distance: [3, 6, 7, 4],
    });
    assert!(deck.validate().is_err(), "适性 9 应被校验拒绝");
    deck.trainer.race_aptitude_override = Some(RaceAptitudeOverride {
        proper_ground: [7, 4],
        proper_distance: [3, 6, 7, 4],
    });
    assert!(deck.validate().is_ok(), "合法覆盖应通过校验");
}
