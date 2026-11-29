//! Static lookup tables ported from idv_replay_core.py.

/// Known map id -> localized map name (MAP_NAMES). Duplicate ids are on purpose:
/// 19 and 55 are both 湖景村, 30 and 57 月亮河公园, 33 and 54 里奥的回忆,
/// 39 and 60 永眠镇.
pub const MAP_NAMES: [(i64, &str); 17] = [
    (6, "军工厂"),
    (11, "红教堂"),
    (30, "月亮河公园"),
    (33, "里奥的回忆"),
    (40, "唐人街"),
    (18, "圣心医院"),
    (75, "不归林"),
    (39, "永眠镇"),
    (19, "湖景村"),
    (61, "克雷伯格赛马场"),
    (32, "白沙街疯人院"),
    (31, "红教堂(夜)"),
    (37, "闪金石窟"),
    (55, "湖景村"),
    (57, "月亮河公园"),
    (54, "里奥的回忆"),
    (60, "永眠镇"),
];

/// Known game mode id -> localized mode name (MODE_NAMES).
pub const MODE_NAMES: [(i64, &str); 9] = [
    (71, "终场狂欢"),
    (2, "排位模式"),
    (1, "匹配模式"),
    (51, "自定义模式(训练模式)"),
    (4, "自定义模式(正常模式)"),
    (79, "独角演出"),
    (100, "潮汐盛宴"),
    (8, "联合狩猎"),
    (81, "愚人节模式"),
];

/// Survivor talent (genius) id -> localized name, ids 1..40.
pub const SURVIVOR_GENIUS_NAMES: [&str; 40] = [
    "关系场",
    "相濡以沫",
    "祸福相依",
    "幸存者本能",
    "韦伯定律",
    "防御机制",
    "愈合",
    "飞轮效应",
    "好奇心",
    "心灵感应",
    "不屈不挠",
    "分心",
    "逃逸",
    "触摸效应",
    "假寐",
    "回光返照",
    "鸟笼效应",
    "宣泄效应",
    "救世主情结",
    "悄无声息",
    "从众心理",
    "避难所",
    "医者",
    "化险为夷",
    "火中取栗",
    "绝处逢生",
    "马蝇效应",
    "劳有所得",
    "肌肉记忆",
    "求生意志",
    "巨力",
    "膝跳反射",
    "共生效应",
    "结伴效应",
    "应急储备",
    "酝酿效应",
    "观众效应",
    "依恋效应",
    "共情",
    "感觉适应",
];

/// Hunter talent (genius) id -> localized name, ids 1..40.
///
/// Hunters share the 40 talent slots with survivors. Slots 33-40 are the outer
/// leaves, whose left and right branches are mirrored between the two trees.
pub const HUNTER_GENIUS_NAMES: [&str; 40] = [
    "恶化",
    "执念",
    "枯萎",
    "恐慌",
    "破坏欲",
    "狂暴",
    "愤怒",
    "禁闭空间",
    "封禁",
    "困兽之斗",
    "狩猎本能",
    "报幕",
    "好客之道",
    "崩坏",
    "通缉",
    "底牌",
    "惯性",
    "摧枯拉朽",
    "嘲弄",
    "临界点",
    "狂欢",
    "巨钳",
    "拘禁狂",
    "挽留",
    "狩鹿",
    "掌控欲",
    "耐受力",
    "表现欲",
    "后遗症",
    "清道夫",
    "追猎",
    "张狂",
    "嬉弄",
    "幽闭恐惧",
    "冲动",
    "成瘾症",
    "余威",
    "饥荒",
    "惊弓之鸟",
    "念旧癖",
];

/// res_type values that mean the survivor escaped (ESCAPE_RES_TYPES).
pub fn is_escape_res_type(res_type: i64) -> bool {
    res_type == 5
}

pub fn find_map_name(id: i64) -> Option<&'static str> {
    MAP_NAMES
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, name)| *name)
}

pub fn find_mode_name(id: i64) -> Option<&'static str> {
    MODE_NAMES
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, name)| *name)
}

pub fn find_genius_name(id: i64, unit_type: i64) -> Option<&'static str> {
    let names: &[&str; 40] = if unit_type == 1 {
        &HUNTER_GENIUS_NAMES
    } else {
        &SURVIVOR_GENIUS_NAMES
    };
    if id < 1 || id > names.len() as i64 {
        return None;
    }
    Some(names[(id - 1) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_ids_resolve_to_the_first_entry() {
        assert_eq!(find_map_name(19), Some("湖景村"));
        assert_eq!(find_map_name(55), Some("湖景村"));
        assert_eq!(find_map_name(60), Some("永眠镇"));
        assert_eq!(find_map_name(10), None);
    }

    #[test]
    fn genius_table_is_faction_aware() {
        assert_eq!(find_genius_name(1, 2), Some("关系场"));
        assert_eq!(find_genius_name(3, 2), Some("祸福相依"));
        assert_eq!(find_genius_name(25, 2), Some("火中取栗"));
        assert_eq!(find_genius_name(28, 2), Some("劳有所得"));
        assert_eq!(find_genius_name(35, 2), Some("应急储备"));
        assert_eq!(find_genius_name(38, 2), Some("依恋效应"));
        assert_eq!(find_genius_name(40, 2), Some("感觉适应"));
        assert_eq!(find_genius_name(1, 1), Some("恶化"));
        assert_eq!(find_genius_name(32, 1), Some("张狂"));
        assert_eq!(find_genius_name(34, 1), Some("幽闭恐惧"));
        assert_eq!(find_genius_name(36, 1), Some("成瘾症"));
        assert_eq!(find_genius_name(40, 1), Some("念旧癖"));
        assert_eq!(find_genius_name(0, 2), None);
        assert_eq!(find_genius_name(41, 1), None);
    }

    #[test]
    fn mode_10_is_unknown() {
        assert_eq!(find_mode_name(10), None);
        assert_eq!(find_mode_name(100), Some("潮汐盛宴"));
    }
}
