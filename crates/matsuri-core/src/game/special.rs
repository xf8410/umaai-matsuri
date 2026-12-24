//! 马娘专属特殊赛程（master 实物口径，回合 0 基）
//!
//! 数据源：master `single_mode_route_race`（condition_type=2 次数义务）、
//! `single_mode_race_restrict_turn`（强制不比赛）、微光飞驹誓约事件。
//! umaDB.json 同步保留 `freeRaces[].rank/source/fans`、`restrictTurns`、
//! `specialRaces`（含 programGroup）、`oath` 字段；引擎结构体不读这些字段，
//! 模拟判定走本模块常量表（与 umaDB 由同一 master 导出，改一处须同步另一处）。

/// 次数义务名次要求：`(chara_id, 区间末回合 0 基, 名次上限)`。
/// master condition_type=2 的 condition_value_1（此前导出丢弃）。
pub(crate) const FREE_RACE_RANK: &[(u32, i32, u32)] = &[
    (1006, 59, 3), // 小栗帽 G1×2 前3
    (1019, 59, 3), // 爱丽数码 G1×3 前3
    (1021, 48, 3), // 玉藻十字 G3×4 前3
    (1046, 24, 1), // 醒目飞鹰 Pre-OP×2 第1
    (1062, 23, 5), // 待兼诗歌剧 G1×1 前5
    (1066, 56, 3), // 双涡轮 G3×3 前3
    (1076, 31, 3), // 樱花桂冠 G3×1 前3（第一段）
    (1076, 45, 3), // 樱花桂冠 G3×1 前3（第二段）
    (1089, 46, 3), // 高尚骏逸 G3×3 前3
    (1137, 36, 1), // 神业 G3×1 第1
];

/// 该义务区间的名次要求（无 = 不限名次，含粉丝折算区间）。
pub(crate) fn free_race_rank(chara_id: u32, end_turn: i32) -> Option<u32> {
    FREE_RACE_RANK
        .iter()
        .find(|(chara, end, _)| *chara == chara_id && *end == end_turn)
        .map(|(_, _, rank)| *rank)
}

/// 名次达标场次：实际名次 ≤ 要求才计。模拟器比赛按胜利结算（引擎
/// `win_races`），故模拟内名次恒为 1、达标场次 = 胜场数；本函数为
/// 将来名次结果建模与在线帧对账预留同一判定口径。
pub(crate) fn count_rank_qualifying(ranks: &[u32], rank_req: Option<u32>) -> u32 {
    match rank_req {
        None => ranks.len() as u32,
        Some(req) => ranks.iter().filter(|rank| **rank <= req).count() as u32,
    }
}

/// 强制不比赛回合（restrict_turn，0 基）：该回合不可自选比赛（可训练，
/// 非强制休息；722 反编译 RestrictedTurnRule 返回 InvalidRestrictTurn）。
/// 1144 玫瑰帝国 T47 与 config 固定选择的有马記念重合、语义未确认，
/// **不硬拦**（umaDB restrictTurns 保留数据，此表不含 1144）。
pub(crate) const RESTRICT_TURNS: &[(u32, &[i32])] = &[
    (1044, &[35]),
    (1062, &[69]),
    (1065, &[65]),
    (1075, &[54, 55]),
    (1078, &[43]),
    (1079, &[53]),
    (1084, &[34, 35]),
    (1090, &[45]),
    (1093, &[41]),
    (1103, &[30, 47]),
    (1104, &[45]),
    (1109, &[35]),
    (1114, &[45]),
    (1115, &[28, 29]), // 黄金巨匠震灾停赛：禁赛可训练；T66 远征法国为强制休息（stage 表）
    (1117, &[47]),
    (1124, &[23]),
    (1129, &[22]),
    (1130, &[45]),
    (1133, &[35, 47]),
    (1134, &[30]),
    (1141, &[22]),
    (1143, &[52]),
    (1145, &[22, 53]),
    (1149, &[44]),
];

/// 本回合是否被 restrict 禁止自选比赛。
pub(crate) fn is_restrict_turn(chara_id: u32, turn: i32) -> bool {
    RESTRICT_TURNS
        .iter()
        .any(|(chara, turns)| *chara == chara_id && turns.contains(&turn))
}

/// 微光飞驹（1054）誓约路线：粉丝 5000 目标（T24）达成后事件 4 选 1。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OathRoute {
    /// 短距离重赏
    Short,
    /// 英里重赏
    Mile,
}

/// 誓约状态：路线 + 目标胜数（4 或 7）+ 当前对应距离重赏胜场。
/// 选 4 胜档后打到 7 胜也不触发 7 胜档；未达成不导致育成失败，
/// 只是拿不到达成奖励。奖励数值（社区候选：4 胜速力各 +10 + 直線◯
/// hint+1；7 胜速力各 +35 + 直線◯/恐れぬ心 hint+3）**待真机帧实证**，
/// 本模块只登记候选常量，不入结算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OathState {
    pub route: OathRoute,
    pub target_wins: u32,
    pub wins: u32,
    pub achieved: bool,
}

/// 誓约达成奖励候选（社区口径，未实证，禁止当定版数值入结算）。
pub(crate) const OATH_REWARD_CANDIDATE: [(u32, i32, i32); 2] = [
    // (目标胜数, 速度, 力量)
    (4, 10, 10),
    (7, 35, 35),
];

impl OathState {
    pub fn new(route: OathRoute, target_wins: u32) -> Self {
        Self {
            route,
            target_wins,
            wins: 0,
            achieved: false,
        }
    }

    /// 记录一场对应距离重赏胜利；返回是否在本场达成誓约。
    /// `route` 为本场比赛距离类别，`grade` 为比赛等级（1=G1，2=G2，3=G3，
    /// 重赏 = G1–G3）。非对应距离 / 非重赏不计数。
    pub fn record_win(&mut self, route: OathRoute, grade: i32) -> bool {
        if self.achieved || route != self.route || !(1..=3).contains(&grade) {
            return false;
        }
        self.wins += 1;
        if self.wins >= self.target_wins {
            self.achieved = true;
            return true;
        }
        false
    }

    /// 达成奖励候选估值（速度+力量合计，社区数值未实证，仅供估值层标注）。
    pub fn reward_candidate(&self) -> Option<(i32, i32)> {
        OATH_REWARD_CANDIDATE
            .iter()
            .find(|(target, _, _)| *target == self.target_wins)
            .map(|(_, speed, power)| (*speed, *power))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_requirement_lookup_and_counting() {
        assert_eq!(free_race_rank(1006, 59), Some(3));
        assert_eq!(free_race_rank(1046, 24), Some(1));
        assert_eq!(free_race_rank(1071, 29), None);
        // 前3 要求：名次 1/3 计、4 不计；第1 要求只有胜场计
        assert_eq!(count_rank_qualifying(&[1, 3, 4], Some(3)), 2);
        assert_eq!(count_rank_qualifying(&[1, 2], Some(1)), 1);
        assert_eq!(count_rank_qualifying(&[5, 6], None), 2);
    }

    #[test]
    fn restrict_turns_block_self_race_except_1144() {
        assert!(is_restrict_turn(1115, 28));
        assert!(is_restrict_turn(1115, 29));
        // T66 远征法国是强制休息，不是禁赛可训练
        assert!(!is_restrict_turn(1115, 66));
        assert!(!is_restrict_turn(1115, 30));
        // 1144 T47 语义未确认，不硬拦
        assert!(!is_restrict_turn(1144, 47));
    }

    #[test]
    fn oath_counts_only_matching_route_graded_wins() {
        let mut oath = OathState::new(OathRoute::Short, 4);
        assert!(!oath.record_win(OathRoute::Mile, 1));
        assert!(!oath.record_win(OathRoute::Short, 4)); // OP 不算重赏
        for _ in 0..3 {
            assert!(!oath.record_win(OathRoute::Short, 3));
        }
        assert!(oath.record_win(OathRoute::Short, 1));
        assert!(oath.achieved);
        // 达成后不再计数（4 胜档不触发 7 胜档）
        assert!(!oath.record_win(OathRoute::Short, 1));
        assert_eq!(oath.wins, 4);
        assert_eq!(oath.reward_candidate(), Some((10, 10)));
    }
}
