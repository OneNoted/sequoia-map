use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;

/// Damage ranges per tower damage upgrade level (0–11).
pub const DAMAGES: [Range<f64>; 12] = [
    1000.0..1500.0,
    1400.0..2100.0,
    1800.0..2700.0,
    2200.0..3300.0,
    2600.0..3900.0,
    3000.0..4500.0,
    3400.0..5100.0,
    3800.0..5700.0,
    4200.0..6300.0,
    4600.0..6900.0,
    5000.0..7500.0,
    5400.0..8100.0,
];

/// Attack speed multiplier per tower attack upgrade level (0–11).
pub const ATTACK_RATES: [f64; 12] = [
    0.5, 0.75, 1.0, 1.25, 1.61, 2.0, 2.5, 3.0, 3.6, 3.8, 4.35, 4.7,
];

/// Tower HP per health upgrade level (0–11).
pub const HEALTHS: [f64; 12] = [
    300_000.0,
    450_000.0,
    600_000.0,
    750_000.0,
    960_000.0,
    1_200_000.0,
    1_500_000.0,
    1_860_000.0,
    2_220_000.0,
    2_580_000.0,
    2_940_000.0,
    3_300_000.0,
];

/// Damage reduction percentage per defense upgrade level (0–11).
pub const DEFENSES: [f64; 12] = [
    10.0, 40.0, 55.0, 62.5, 70.0, 75.0, 79.0, 82.0, 84.0, 86.0, 88.0, 90.0,
];

/// Aura cooldown labels (level 0 = off, 1–3 = cooldown seconds).
pub const AURA_LABELS: [&str; 4] = ["Off", "24s", "18s", "12s"];

/// Volley cooldown labels (level 0 = off, 1–3 = cooldown seconds).
pub const VOLLEY_LABELS: [&str; 4] = ["Off", "20s", "15s", "10s"];

/// Flat defense-index bonus when Aura is enabled (level > 0).
pub const AURA_NONZERO_BONUS: u32 = 5;

/// Flat defense-index bonus when Volley is enabled (level > 0).
pub const VOLLEY_NONZERO_BONUS: u32 = 3;

/// Flat defense-index bonus applied to HQ territories.
pub const HQ_BASE_INDEX_BONUS: u32 = 13;

/// Per-connection defense-index bonus for HQ territories.
pub const HQ_CONNECTION_INDEX_BONUS: u32 = 6;

/// Per-external defense-index bonus for HQ territories.
pub const HQ_EXTERNAL_INDEX_BONUS: u32 = 2;

/// Per-connected-territory bonus multiplier (30% per connection).
const CONNECTION_BONUS: f64 = 0.30;

/// HQ external base multiplier (+50% before any externals).
const HQ_EXTERNAL_BASE: f64 = 1.5;

/// Per-external multiplier for HQ (+25% per external).
const HQ_EXTERNAL_BONUS: f64 = 0.25;

/// Apply connection and HQ multipliers to a base stat value.
///
/// `connections` = number of allied-owned connected territories.
/// `externals` = number of allied-owned territories reachable within 3 hops.
pub fn calc_stat(base: f64, is_hq: bool, connections: u32, externals: u32) -> f64 {
    let conn_mult = 1.0 + (connections as f64 * CONNECTION_BONUS);
    if is_hq {
        let ext_mult = HQ_EXTERNAL_BASE + (externals as f64 * HQ_EXTERNAL_BONUS);
        base * conn_mult * ext_mult
    } else {
        base * conn_mult
    }
}

/// Compute the min/max DPS band for given damage level & attack rate level with multipliers.
///
/// The `* 2.0` is deliberate, not a leftover from extracting this out of [`calc_dps`]: a
/// tower attack lands two hits, so a tower's real output is twice the per-hit figure in
/// [`DAMAGES`]. Dropping it halves every DPS number the calculator shows.
pub fn calc_dps_range(
    damage_level: usize,
    attack_level: usize,
    is_hq: bool,
    connections: u32,
    externals: u32,
) -> (f64, f64) {
    let dmg = &DAMAGES[damage_level.min(11)];
    let rate = ATTACK_RATES[attack_level.min(11)];
    (
        calc_stat(dmg.start * 2.0 * rate, is_hq, connections, externals),
        calc_stat(dmg.end * 2.0 * rate, is_hq, connections, externals),
    )
}

/// Compute average DPS for given damage level & attack rate level with multipliers.
pub fn calc_dps(
    damage_level: usize,
    attack_level: usize,
    is_hq: bool,
    connections: u32,
    externals: u32,
) -> f64 {
    let (lo, hi) = calc_dps_range(damage_level, attack_level, is_hq, connections, externals);
    (lo + hi) / 2.0
}

/// Compute effective HP for given health & defense levels with multipliers.
pub fn calc_ehp(
    health_level: usize,
    defense_level: usize,
    is_hq: bool,
    connections: u32,
    externals: u32,
) -> f64 {
    let hp = HEALTHS[health_level.min(11)];
    let def_pct = DEFENSES[defense_level.min(11)] / 100.0;
    let base_ehp = hp / (1.0 - def_pct);
    calc_stat(base_ehp, is_hq, connections, externals)
}

fn war_clock(text: &str) -> Option<chrono::NaiveTime> {
    let text = text.trim();
    let (hour, rest) = text.split_once(':')?;
    let (minute, second) = rest.split_once(':')?;
    let whole_seconds = second.split('.').next()?;
    if !(1..=2).contains(&hour.len())
        || minute.len() != 2
        || whole_seconds.len() != 2
        || whole_seconds >= "60"
        || text.contains(char::is_whitespace)
    {
        return None;
    }
    text.parse().ok()
}

fn boss_health(text: &str) -> Option<f64> {
    if text.contains(',') {
        let mut groups = text.split(',');
        if !(1..=3).contains(&groups.next()?.len()) || !groups.all(|group| group.len() == 3) {
            return None;
        }
    }
    Some(text.replace(',', "").parse::<u64>().ok()? as f64)
}

pub fn calc_team_dps(
    entered: &str,
    finished: &str,
    health: &str,
    defense: &str,
    tower_health: f64,
    tower_defense: f64,
) -> Option<f64> {
    use crate::war_board::QUEUE_ENTRY_TO_START_SECS;
    use chrono::TimeDelta;

    let mut elapsed = war_clock(finished)? - war_clock(entered)?;
    if elapsed < TimeDelta::zero() {
        elapsed += TimeDelta::days(1);
    }
    let fighting = elapsed - TimeDelta::seconds(QUEUE_ENTRY_TO_START_SECS);
    if fighting <= TimeDelta::zero() {
        return None;
    }

    let hp = match health.trim() {
        "" => tower_health,
        value => boss_health(value)?,
    };
    let def = match defense.trim() {
        "" => tower_defense,
        value => value
            .strip_suffix('%')
            .unwrap_or(value)
            .trim_end()
            .parse()
            .ok()?,
    };
    if !(0.0..100.0).contains(&def) {
        return None;
    }
    let ehp = hp / (1.0 - def / 100.0);
    let dps = ehp / fighting.as_seconds_f64();
    (dps.is_finite() && dps > 0.0).then_some(dps)
}

/// Compute integer defense index from upgrade levels and HQ/network state.
///
/// Base formula:
/// `damage + attack + health + defense + aura + volley + (aura>0 ? 5 : 0) + (volley>0 ? 3 : 0)`
///
/// HQ bonus:
/// `13 + (6 * connections) + (2 * externals)` if `is_hq`, otherwise `0`.
#[expect(
    clippy::too_many_arguments,
    reason = "Inputs mirror the independent tower upgrades and connection bonuses in the game formula."
)]
pub fn calc_defense_index(
    damage_level: usize,
    attack_level: usize,
    health_level: usize,
    defense_level: usize,
    aura_level: usize,
    volley_level: usize,
    is_hq: bool,
    connections: u32,
    externals: u32,
) -> u32 {
    let damage = damage_level.min(11) as u32;
    let attack = attack_level.min(11) as u32;
    let health = health_level.min(11) as u32;
    let defense = defense_level.min(11) as u32;
    let aura = aura_level.min(3) as u32;
    let volley = volley_level.min(3) as u32;

    let aura_bonus = if aura > 0 { AURA_NONZERO_BONUS } else { 0 };
    let volley_bonus = if volley > 0 { VOLLEY_NONZERO_BONUS } else { 0 };

    let base_index = damage + attack + health + defense + aura + volley + aura_bonus + volley_bonus;

    let hq_bonus = if is_hq {
        HQ_BASE_INDEX_BONUS
            + connections.saturating_mul(HQ_CONNECTION_INDEX_BONUS)
            + externals.saturating_mul(HQ_EXTERNAL_INDEX_BONUS)
    } else {
        0
    };

    base_index + hq_bonus
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefenseRating {
    VeryLow,
    Low,
    Medium,
    High,
    VeryHigh,
}

impl DefenseRating {
    pub const ALL: [DefenseRating; 5] = [
        DefenseRating::VeryLow,
        DefenseRating::Low,
        DefenseRating::Medium,
        DefenseRating::High,
        DefenseRating::VeryHigh,
    ];

    /// Determine rating from the full defense index.
    pub fn from_index(index: u32) -> Self {
        match index {
            0..=5 => DefenseRating::VeryLow,
            6..=18 => DefenseRating::Low,
            19..=30 => DefenseRating::Medium,
            31..=48 => DefenseRating::High,
            _ => DefenseRating::VeryHigh,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            DefenseRating::VeryLow => "Very Low",
            DefenseRating::Low => "Low",
            DefenseRating::Medium => "Medium",
            DefenseRating::High => "High",
            DefenseRating::VeryHigh => "Very High",
        }
    }

    /// The game's own colour for the rating, as its territory menu and the map's defense
    /// overlay show it: green while weak, red while strong. Not the treasury palette.
    pub fn color_hex(&self) -> &'static str {
        match self {
            DefenseRating::VeryLow => "#00aa00",
            DefenseRating::Low => "#55ff55",
            DefenseRating::Medium => "#ffff55",
            DefenseRating::High => "#ff5555",
            DefenseRating::VeryHigh => "#aa0000",
        }
    }

    /// A rating as the API and reporters write it: `VERY_HIGH`, `very-low`, `Medium`.
    pub fn from_api(tier: &str) -> Option<Self> {
        let words: Vec<String> = tier
            .split(|c: char| c == '_' || c == '-' || c.is_whitespace())
            .filter(|word| !word.is_empty())
            .map(str::to_ascii_uppercase)
            .collect();
        match words.join(" ").as_str() {
            "VERY LOW" => Some(DefenseRating::VeryLow),
            "LOW" => Some(DefenseRating::Low),
            "MEDIUM" => Some(DefenseRating::Medium),
            "HIGH" => Some(DefenseRating::High),
            "VERY HIGH" => Some(DefenseRating::VeryHigh),
            _ => None,
        }
    }
}

/// BFS up to `max_hops` from `start` through the connection graph.
/// Returns the set of territory names reachable (excluding `start` itself).
pub fn find_externals(
    start: &str,
    connections_map: &HashMap<String, Vec<String>>,
    max_hops: u32,
) -> HashSet<String> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(start.to_string());
    queue.push_back((start.to_string(), 0u32));

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= max_hops {
            continue;
        }
        if let Some(neighbors) = connections_map.get(&current) {
            for neighbor in neighbors {
                if visited.insert(neighbor.clone()) {
                    queue.push_back((neighbor.clone(), depth + 1));
                }
            }
        }
    }

    visited.remove(start);
    visited
}

/// Count direct guild-owned connections and externals for a territory.
///
/// `territory_name` — the selected territory.
/// `territory_connections` — its direct connection list.
/// `guild_uuid` — the owning guild's UUID.
/// `lookup` — given a territory name, returns `(guild_uuid, connections)` if it exists.
///
/// Returns `(guild_connections, total_connections, externals)`.
pub fn count_guild_connections<'a>(
    territory_name: &str,
    territory_connections: &'a [String],
    guild_uuid: &str,
    lookup: impl Fn(&str) -> Option<(&'a str, &'a [String])>,
) -> (u32, u32, u32) {
    let total_conn = territory_connections.len() as u32;

    // Count direct connections owned by same guild
    let guild_conn = territory_connections
        .iter()
        .filter(|conn| lookup(conn).is_some_and(|(uuid, _)| uuid == guild_uuid))
        .count() as u32;

    // BFS up to 3 hops, traversing all known territories regardless of ownership.
    // Externals are same-guild territories in that reachable set.
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(territory_name.to_string());
    queue.push_back((territory_name.to_string(), 0u32));

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= 3 {
            continue;
        }
        let conns: &[String] = if current == territory_name {
            territory_connections
        } else if let Some((_, c)) = lookup(&current) {
            c
        } else {
            continue;
        };
        for neighbor in conns {
            if visited.insert(neighbor.clone()) {
                queue.push_back((neighbor.clone(), depth + 1));
            }
        }
    }

    visited.remove(territory_name);
    let ext = visited
        .iter()
        .filter(|name| lookup(name.as_str()).is_some_and(|(uuid, _)| uuid == guild_uuid))
        .count() as u32;

    (guild_conn, total_conn, ext)
}

/// Format large numbers with k/M suffixes.
pub fn format_stat(val: f64) -> String {
    if val >= 1_000_000.0 {
        format!("{:.1}M", val / 1_000_000.0)
    } else if val >= 1_000.0 {
        format!("{:.0}k", val / 1_000.0)
    } else {
        format!("{val:.0}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFENSES, DefenseRating, HEALTHS, calc_defense_index, calc_dps, calc_dps_range, calc_ehp,
        calc_stat, calc_team_dps, count_guild_connections, find_externals, format_stat, war_clock,
    };
    use crate::test_support::assert_close;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn war_clocks_require_a_complete_time_of_day() {
        assert_eq!(war_clock(" 9:04:37 "), war_clock("09:04:37"));
        for text in [
            "",
            "noon",
            "21:04",
            "21:04:3",
            "24:00:00",
            "12:60:00",
            "12:59:60",
            "12:59:30pm",
            "12:59:00:00",
        ] {
            assert_eq!(war_clock(text), None, "{text}");
        }
    }

    #[test]
    fn team_dps_uses_boss_bar_values_and_excludes_entry_time() {
        let dps = calc_team_dps(
            "21:04:37",
            "21:05:42",
            "1,500,000",
            "62.5%",
            300_000.0,
            10.0,
        );
        assert_eq!(dps, Some(100_000.0));
    }

    #[test]
    fn team_dps_uses_the_configured_tower_for_each_blank_field() {
        let hp = calc_stat(HEALTHS[5], true, 4, 8);
        let dps = |health, defense| {
            calc_team_dps("9:00:00", "9:01:25", health, defense, hp, DEFENSES[3]).unwrap()
        };
        assert_close(dps("", ""), calc_ehp(5, 3, true, 4, 8) / 60.0);
        assert_close(dps("450000", ""), 20_000.0);
        assert_close(dps("", "50"), hp * 2.0 / 60.0);
    }

    #[test]
    fn team_dps_rolls_over_at_midnight() {
        assert_eq!(
            calc_team_dps("23:59:50", "00:00:16.5", "300000", "0%", 0.0, 0.0),
            Some(200_000.0)
        );
    }

    #[test]
    fn team_dps_needs_positive_fight_time() {
        for end in ["", "bad", "23:59:50", "23:59:59", "00:00:15"] {
            assert_eq!(
                calc_team_dps("23:59:50", end, "", "", 300_000.0, 10.0),
                None,
                "{end}"
            );
        }
    }

    #[test]
    fn invalid_boss_bar_values_do_not_fall_back_to_the_tower() {
        for (hp, def) in [
            ("0", ""),
            ("-1", ""),
            ("3,00", ""),
            ("NaN", ""),
            ("", "100%"),
            ("", "-1"),
            ("", "inf"),
            ("", "NaN"),
        ] {
            assert_eq!(
                calc_team_dps("21:04:37", "21:05:42", hp, def, 300_000.0, 10.0),
                None
            );
        }
    }

    #[test]
    fn count_guild_connections_counts_same_guild_within_three_hops_as_externals() {
        let map = HashMap::from([
            (
                "A".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["B".to_string(), "C".to_string(), "D".to_string()],
                ),
            ),
            (
                "B".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["A".to_string(), "E".to_string()],
                ),
            ),
            (
                "C".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["A".to_string(), "F".to_string()],
                ),
            ),
            (
                "D".to_string(),
                ("guild-b".to_string(), vec!["A".to_string()]),
            ),
            (
                "E".to_string(),
                ("guild-a".to_string(), vec!["B".to_string()]),
            ),
            (
                "F".to_string(),
                ("guild-a".to_string(), vec!["C".to_string()]),
            ),
        ]);

        let connections = map.get("A").expect("A exists").1.as_slice();
        let (guild_conn, total_conn, externals) =
            count_guild_connections("A", connections, "guild-a", |name| {
                map.get(name)
                    .map(|(guild, conns)| (guild.as_str(), conns.as_slice()))
            });

        assert_eq!(guild_conn, 2);
        assert_eq!(total_conn, 3);
        assert_eq!(externals, 4);
    }

    #[test]
    fn count_guild_connections_caps_externals_at_three_hops() {
        let map = HashMap::from([
            (
                "A".to_string(),
                ("guild-a".to_string(), vec!["B".to_string()]),
            ),
            (
                "B".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["A".to_string(), "E".to_string()],
                ),
            ),
            (
                "E".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["B".to_string(), "H".to_string()],
                ),
            ),
            (
                "H".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["E".to_string(), "I".to_string()],
                ),
            ),
            (
                "I".to_string(),
                ("guild-a".to_string(), vec!["H".to_string()]),
            ),
        ]);

        let connections = map.get("A").expect("A exists").1.as_slice();
        let (guild_conn, total_conn, externals) =
            count_guild_connections("A", connections, "guild-a", |name| {
                map.get(name)
                    .map(|(guild, conns)| (guild.as_str(), conns.as_slice()))
            });

        assert_eq!(guild_conn, 1);
        assert_eq!(total_conn, 1);
        assert_eq!(externals, 3);
    }

    #[test]
    fn count_guild_connections_allows_interrupted_paths_for_external_count() {
        let map = HashMap::from([
            (
                "A".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["B".to_string(), "X".to_string()],
                ),
            ),
            (
                "B".to_string(),
                ("guild-a".to_string(), vec!["A".to_string()]),
            ),
            (
                "X".to_string(),
                (
                    "guild-b".to_string(),
                    vec!["A".to_string(), "E".to_string()],
                ),
            ),
            (
                "E".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["X".to_string(), "H".to_string()],
                ),
            ),
            (
                "H".to_string(),
                (
                    "guild-a".to_string(),
                    vec!["E".to_string(), "I".to_string()],
                ),
            ),
            (
                "I".to_string(),
                ("guild-a".to_string(), vec!["H".to_string()]),
            ),
        ]);

        let connections = map.get("A").expect("A exists").1.as_slice();
        let (guild_conn, total_conn, externals) =
            count_guild_connections("A", connections, "guild-a", |name| {
                map.get(name)
                    .map(|(guild, conns)| (guild.as_str(), conns.as_slice()))
            });

        assert_eq!(guild_conn, 1);
        assert_eq!(total_conn, 2);
        assert_eq!(externals, 3);
    }

    #[test]
    fn calc_stat_non_hq_uses_only_connection_multiplier() {
        let stat = calc_stat(1000.0, false, 4, 24);
        assert_close(stat, 2200.0);
    }

    #[test]
    fn calc_stat_hq_uses_external_and_connection_formula() {
        let stat = calc_stat(5400.0, true, 4, 24);
        // 5400 * (1 + 0.3*4) * (1.5 + 0.25*24) = 89100
        assert_close(stat, 89_100.0);
    }

    #[test]
    fn hq_health_matches_six_connection_twenty_eight_external_example() {
        let expected = [
            7_140_000.0,
            10_710_000.0,
            14_280_000.0,
            17_850_000.0,
            22_848_000.0,
            28_560_000.0,
            35_700_000.0,
            44_268_000.0,
            52_836_000.0,
            61_404_000.0,
            69_972_000.0,
            78_540_000.0,
        ];

        for (level, expected_health) in expected.into_iter().enumerate() {
            let actual_health = calc_stat(HEALTHS[level], true, 6, 28);
            assert_eq!(actual_health.round() as i64, expected_health as i64);
        }
    }

    #[test]
    fn calc_dps_base_case() {
        let dps = calc_dps(0, 0, false, 0, 0);
        assert_close(dps, 1250.0);
    }

    #[test]
    fn calc_ehp_base_case() {
        let ehp = calc_ehp(0, 0, false, 0, 0);
        assert_close(ehp, 300_000.0 / 0.9);
    }

    #[test]
    fn calc_dps_range_base_case() {
        let (lo, hi) = calc_dps_range(0, 0, false, 0, 0);
        assert_close(lo, 1000.0);
        assert_close(hi, 1500.0);
    }

    #[test]
    fn calc_dps_range_clamps_level_above_11() {
        let (clamped_lo, clamped_hi) = calc_dps_range(99, 42, false, 0, 0);
        let (max_lo, max_hi) = calc_dps_range(11, 11, false, 0, 0);
        assert_close(clamped_lo, max_lo);
        assert_close(clamped_hi, max_hi);
    }

    #[test]
    fn defense_rating_from_index_boundaries() {
        assert_eq!(DefenseRating::from_index(5), DefenseRating::VeryLow);
        assert_eq!(DefenseRating::from_index(6), DefenseRating::Low);
        assert_eq!(DefenseRating::from_index(18), DefenseRating::Low);
        assert_eq!(DefenseRating::from_index(19), DefenseRating::Medium);
        assert_eq!(DefenseRating::from_index(30), DefenseRating::Medium);
        assert_eq!(DefenseRating::from_index(31), DefenseRating::High);
        assert_eq!(DefenseRating::from_index(48), DefenseRating::High);
        assert_eq!(DefenseRating::from_index(49), DefenseRating::VeryHigh);
    }

    #[test]
    fn defense_ratings_parse_api_spellings() {
        assert_eq!(
            DefenseRating::from_api("VERY_HIGH"),
            Some(DefenseRating::VeryHigh)
        );
        assert_eq!(
            DefenseRating::from_api(" very-low "),
            Some(DefenseRating::VeryLow)
        );
        assert_eq!(
            DefenseRating::from_api("Medium"),
            Some(DefenseRating::Medium)
        );
        assert_eq!(DefenseRating::from_api("NONE"), None);
    }

    #[test]
    fn calc_defense_index_core_formula_examples() {
        assert_eq!(calc_defense_index(0, 0, 0, 0, 0, 0, false, 0, 0), 0);
        assert_eq!(calc_defense_index(0, 0, 0, 0, 1, 0, false, 0, 0), 6);
        assert_eq!(calc_defense_index(0, 0, 0, 0, 0, 1, false, 0, 0), 4);
        assert_eq!(calc_defense_index(0, 0, 0, 0, 1, 1, false, 0, 0), 10);
        assert_eq!(calc_defense_index(11, 11, 11, 11, 3, 3, false, 0, 0), 58);
    }

    #[test]
    fn calc_defense_index_hq_and_network_examples() {
        assert_eq!(calc_defense_index(0, 0, 0, 0, 0, 0, false, 4, 7), 0);
        assert_eq!(calc_defense_index(0, 0, 0, 0, 0, 0, true, 1, 0), 19);
        assert_eq!(calc_defense_index(0, 0, 0, 0, 0, 0, true, 1, 1), 21);
        assert_eq!(calc_defense_index(0, 0, 0, 0, 0, 0, true, 0, 5), 23);
    }

    #[test]
    fn calc_defense_index_clamps_levels() {
        let clamped = calc_defense_index(99, 42, 12, 15, 10, 99, true, 1, 5);
        let max_levels = calc_defense_index(11, 11, 11, 11, 3, 3, true, 1, 5);
        assert_eq!(clamped, max_levels);
    }

    #[test]
    fn format_stat_millions_thousands_hundreds() {
        assert_eq!(format_stat(1_250_000.0), "1.2M");
        assert_eq!(format_stat(12_000.0), "12k");
        assert_eq!(format_stat(999.0), "999");
    }

    #[test]
    fn find_externals_respects_max_hops() {
        let graph = HashMap::from([
            ("A".to_string(), vec!["B".to_string()]),
            ("B".to_string(), vec!["A".to_string(), "C".to_string()]),
            ("C".to_string(), vec!["B".to_string(), "D".to_string()]),
            ("D".to_string(), vec!["C".to_string()]),
        ]);

        let externals = find_externals("A", &graph, 2);
        assert_eq!(externals, HashSet::from(["B".to_string(), "C".to_string()]));
    }

    #[test]
    fn find_externals_empty_graph() {
        let graph = HashMap::new();
        let externals = find_externals("A", &graph, 3);
        assert!(externals.is_empty());
    }
}
