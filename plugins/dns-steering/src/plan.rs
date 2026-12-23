//! The decision part of the plugin, pure so it runs natively in tests: which nodes are
//! published, and which addresses each steered name gets.
//!
//! Rules (design 2026-11-23 and 2026-12-22): a node joins after it was up for the hold-down
//! (the very first run joins every up node at once); a published node leaves after
//! `down_after_ticks` consecutive down ticks; one tick never removes more than
//! `max_removal_percent` of the published nodes (the ones down longest go first; the rest wait
//! for the next tick; at least one per tick; a down node stays while a name that lists its region
//! has no node up in any of its regions, so no name shrinks with nothing better to serve)
//! and never empties the set; only nodes of a region some name uses are published; a published node is remembered with its region
//! and addresses, so one the controller has forgotten still counts, as down, until it is
//! removed; a name serves the first region of its list that has a published node, and
//! when none has, its records are left alone (fail static).

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

/// One node, as `fleet_nodes_get` reports it.
#[derive(Debug, Clone, Deserialize)]
pub struct Node {
    pub instance: String,
    pub region: Option<String>,
    pub public_addrs: Vec<IpAddr>,
    pub up: bool,
    pub since: u64,
}

/// The `fleet_nodes_get` answer.
#[derive(Debug, Clone, Deserialize)]
pub struct Fleet {
    pub warm: bool,
    pub as_of: u64,
    pub nodes: Vec<Node>,
}

/// What the install options say.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub zone_id: String,
    /// Name to its regions, best first, comma separated.
    pub names: BTreeMap<String, String>,
    /// Only read by the host (it binds the `fleet_nodes` network); kept so the option is known.
    #[serde(default)]
    #[allow(dead_code)] // never read by the plugin itself
    pub networks: String,
    #[serde(default = "d_ttl")]
    pub ttl: u32,
    #[serde(default = "d_hold")]
    pub hold_down_secs: u64,
    #[serde(default = "d_ticks")]
    pub down_after_ticks: u32,
    #[serde(default = "d_pct")]
    pub max_removal_percent: u32,
}

fn d_ttl() -> u32 {
    60
}
fn d_hold() -> u64 {
    300
}
fn d_ticks() -> u32 {
    2
}
fn d_pct() -> u32 {
    50
}

/// Most steered names (each costs one listing in the 8-call budget of a tick).
pub const MAX_NAMES: usize = 4;

/// Most published nodes. A name with more records than this is not useful to a resolver, and
/// the state (below) of this many nodes stays far inside its 64 KiB.
pub const MAX_MEMBERS: usize = 64;

/// Down ticks stop being counted here (one hour), so a long outage stops costing a replicated
/// write every tick. Nodes down longer than this tie in the removal order. A higher
/// `down_after_ticks` raises the limit to itself.
pub const MAX_DOWNS: u32 = 120;

/// A published node: what it was last seen as, so it still counts after the controller forgets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// Consecutive ticks it was down (or missing).
    pub downs: u32,
    pub region: String,
    pub addrs: Vec<IpAddr>,
}

/// What the plugin remembers between ticks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Published nodes by instance name.
    pub members: BTreeMap<String, Member>,
    /// Whether the first run has happened (it joins every up node without a hold-down).
    pub started: bool,
}

/// What one tick decided.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub state: State,
    /// Per name: the addresses it should serve, or `None` to leave it alone.
    pub desired: BTreeMap<String, Option<BTreeSet<IpAddr>>>,
    /// Notes for the log.
    pub notes: Vec<String>,
}

/// Shape checks on the options; `Err` is shown to the operator at the first tick.
pub fn check_config(c: &Config) -> Result<(), String> {
    if c.zone_id.is_empty()
        || c.zone_id.len() > 64
        || !c.zone_id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err("zone_id is not a Cloudflare zone id".into());
    }
    if c.names.is_empty() || c.names.len() > MAX_NAMES {
        return Err(format!("names needs 1 to {MAX_NAMES} entries"));
    }
    for (name, regions) in &c.names {
        if !valid_name(name) {
            return Err(format!("{name:.80} is not a usable DNS name"));
        }
        if regions_of(regions).is_empty() {
            return Err(format!("{name} has no regions"));
        }
    }
    if !(60..=3600).contains(&c.ttl) {
        return Err("ttl must be 60 to 3600".into());
    }
    if c.down_after_ticks == 0 || c.max_removal_percent == 0 || c.max_removal_percent > 100 {
        return Err("down_after_ticks must be at least 1 and max_removal_percent 1 to 100".into());
    }
    Ok(())
}

/// A DNS name the plugin puts in a URL: lowercase labels of `a-z`, `0-9`, `-` and `_`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        })
}

/// `eu, us` gives `["eu", "us"]`.
pub fn regions_of(list: &str) -> Vec<&str> {
    list.split(',')
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect()
}

/// Whether `m` is what a name would fall back on to nothing: some name lists its region and has
/// no node that is up in any of its listed regions. Removing it would leave that name with
/// fewer addresses and nothing better to serve, so it stays (a name with a working fallback,
/// such as `eu,us` with `us` up, may still move away from a down `eu`).
fn last_resort(cfg: &Config, members: &BTreeMap<String, Member>, m: &Member) -> bool {
    cfg.names.values().any(|list| {
        let regions = regions_of(list);
        regions.contains(&m.region.as_str())
            && !members
                .values()
                .any(|o| o.downs == 0 && regions.contains(&o.region.as_str()))
    })
}

/// Decides the published set and the desired records for this tick.
pub fn plan(cfg: &Config, fleet: &Fleet, prev: &State) -> Plan {
    let by_name: BTreeMap<&str, &Node> = fleet
        .nodes
        .iter()
        .map(|n| (n.instance.as_str(), n))
        .collect();
    let mut notes = Vec::new();
    let mut members: BTreeMap<String, Member> = BTreeMap::new();

    // Published nodes: refresh what we know of them and count down ticks. A node the controller
    // no longer lists is down, and keeps what it was last seen as.
    let wanted: BTreeSet<&str> = cfg.names.values().flat_map(|r| regions_of(r)).collect();
    for (name, old) in &prev.members {
        if !wanted.contains(old.region.as_str()) {
            notes.push(format!(
                "{name} is in a region no name uses any more: dropped"
            ));
            continue;
        }
        let node = by_name.get(name.as_str());
        let up = node.is_some_and(|n| n.up);
        let (region, addrs) = match node {
            Some(n) if n.region.is_some() && !n.public_addrs.is_empty() => {
                (n.region.clone().unwrap_or_default(), n.public_addrs.clone())
            }
            _ => (old.region.clone(), old.addrs.clone()),
        };
        let downs = if up {
            0
        } else {
            let limit = cfg.down_after_ticks.max(MAX_DOWNS);
            old.downs.saturating_add(1).min(limit)
        };
        members.insert(
            name.clone(),
            Member {
                downs,
                region,
                addrs,
            },
        );
    }
    // Removal: those down long enough, longest down first, at most the allowed share of the
    // published nodes per tick, and never the last one.
    let mut leaving: Vec<(String, u32)> = members
        .iter()
        .filter(|(_, m)| m.downs >= cfg.down_after_ticks && !last_resort(cfg, &members, m))
        .map(|(n, m)| (n.clone(), m.downs))
        .collect();
    if !leaving.is_empty() && members.values().all(|m| m.downs > 0) {
        // Everyone looks down: that is a partition or a blind spot, not an outage to act on.
        notes.push(format!(
            "none of the {} published node(s) is up: nothing removed",
            members.len()
        ));
    } else if !leaving.is_empty() {
        leaving.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let share = (prev.members.len() * cfg.max_removal_percent as usize / 100).max(1);
        let take = share.min(members.len().saturating_sub(1));
        let gone: Vec<String> = leaving.iter().take(take).map(|(n, _)| n.clone()).collect();
        for n in &gone {
            members.remove(n);
        }
        if gone.len() < leaving.len() {
            notes.push(format!(
                "kept {} node(s) that look down (at most {} per tick, never the last)",
                leaving.len() - gone.len(),
                share
            ));
        }
        if !gone.is_empty() {
            notes.push(format!("removed {} node(s)", gone.len()));
        }
    }
    // New nodes: after the hold-down, or at once on the first run.
    for n in &fleet.nodes {
        if members.contains_key(&n.instance) || !n.up || n.public_addrs.is_empty() {
            continue;
        }
        let Some(region) = n.region.as_ref().filter(|r| wanted.contains(r.as_str())) else {
            continue;
        };
        let held = fleet.as_of.saturating_sub(n.since) >= cfg.hold_down_secs;
        if !(held || !prev.started) {
            continue;
        }
        if members.len() >= MAX_MEMBERS {
            notes.push(format!(
                "more than {MAX_MEMBERS} nodes: the rest are not published"
            ));
            break;
        }
        members.insert(
            n.instance.clone(),
            Member {
                downs: 0,
                region: region.clone(),
                addrs: n.public_addrs.clone(),
            },
        );
    }

    let mut desired = BTreeMap::new();
    for (name, regions) in &cfg.names {
        let listed = regions_of(regions);
        let addrs_of = |r: &str| -> BTreeSet<IpAddr> {
            members
                .values()
                .filter(|m| m.region == r)
                .flat_map(|m| m.addrs.iter().copied())
                .collect()
        };
        // The first region that still has a node not yet counted as down; when every listed
        // region is down, the first one that has any published node (a down node is kept
        // only while nothing better exists, so fail over by region, not by shrinking).
        let alive = |r: &str| {
            members
                .values()
                .any(|m| m.region == r && m.downs < cfg.down_after_ticks)
        };
        let any = |r: &str| members.values().any(|m| m.region == r);
        let pick = listed
            .iter()
            .copied()
            .find(|r| alive(r))
            .or_else(|| listed.iter().copied().find(|r| any(r)))
            .map(addrs_of);
        if pick.is_none() {
            notes.push(format!(
                "{name}: no region has a published node, records left alone"
            ));
        }
        desired.insert(name.clone(), pick);
    }
    Plan {
        state: State {
            members,
            started: true,
        },
        desired,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            zone_id: "abc123".into(),
            names: BTreeMap::from([("eu.play.example.com".into(), "eu,us".into())]),
            networks: "203.0.113.0/24".into(),
            ttl: 60,
            hold_down_secs: 300,
            down_after_ticks: 2,
            max_removal_percent: 50,
        }
    }

    fn node(name: &str, region: &str, addr: &str, up: bool, since: u64) -> Node {
        Node {
            instance: name.into(),
            region: Some(region.into()),
            public_addrs: vec![addr.parse().unwrap()],
            up,
            since,
        }
    }

    fn fleet(nodes: Vec<Node>, as_of: u64) -> Fleet {
        Fleet {
            warm: true,
            as_of,
            nodes,
        }
    }

    fn ips(list: &[&str]) -> BTreeSet<IpAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    /// Published nodes `a` (203.0.113.1), `b` (.2), `c` (.3) ... in region eu, with their downs.
    fn state(members: &[(&str, u32)]) -> State {
        State {
            members: members
                .iter()
                .map(|(n, d)| {
                    let i = u32::from(n.as_bytes()[0] - b'a') + 1;
                    (
                        (*n).to_string(),
                        Member {
                            downs: *d,
                            region: "eu".into(),
                            addrs: vec![format!("203.0.113.{i}").parse().unwrap()],
                        },
                    )
                })
                .collect(),
            started: true,
        }
    }

    const NAME: &str = "eu.play.example.com";

    #[test]
    fn the_first_run_publishes_every_up_node_at_once() {
        let f = fleet(
            vec![
                node("a", "eu", "203.0.113.1", true, 990),
                node("b", "eu", "203.0.113.2", false, 990),
            ],
            1000,
        );
        let p = plan(&cfg(), &f, &State::default());
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1"])));
        assert!(p.state.started && p.state.members.contains_key("a"));
    }

    #[test]
    fn a_new_node_waits_for_the_hold_down_after_the_first_run() {
        let nodes = vec![
            node("a", "eu", "203.0.113.1", true, 0),
            node("b", "eu", "203.0.113.2", true, 900),
        ];
        let p = plan(&cfg(), &fleet(nodes.clone(), 1000), &state(&[("a", 0)]));
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1"])));
        let p = plan(&cfg(), &fleet(nodes, 1200), &p.state);
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1", "203.0.113.2"])));
    }

    #[test]
    fn a_node_leaves_after_enough_down_ticks_and_not_before() {
        let down = vec![
            node("a", "eu", "203.0.113.1", true, 0),
            node("b", "eu", "203.0.113.2", false, 0),
        ];
        let s = state(&[("a", 0), ("b", 0)]);
        let p1 = plan(&cfg(), &fleet(down.clone(), 1000), &s);
        assert_eq!(
            p1.desired[NAME],
            Some(ips(&["203.0.113.1", "203.0.113.2"])),
            "one down tick keeps it"
        );
        let p2 = plan(&cfg(), &fleet(down, 1030), &p1.state);
        assert_eq!(p2.desired[NAME], Some(ips(&["203.0.113.1"])));
    }

    #[test]
    fn the_down_count_stops_so_a_long_outage_stops_saving() {
        // Nothing is up, so nothing is removed and both stay counted.
        let down = fleet(
            vec![
                node("a", "eu", "203.0.113.1", false, 0),
                node("b", "eu", "203.0.113.2", false, 0),
            ],
            1000,
        );
        let p = plan(
            &cfg(),
            &down,
            &state(&[("a", MAX_DOWNS - 1), ("b", MAX_DOWNS)]),
        );
        assert_eq!(p.state, state(&[("a", MAX_DOWNS), ("b", MAX_DOWNS)]));
        // A removal threshold above the limit can still be reached.
        let mut c = cfg();
        c.down_after_ticks = MAX_DOWNS + 5;
        let p = plan(&c, &down, &state(&[("a", MAX_DOWNS), ("b", MAX_DOWNS + 5)]));
        assert_eq!(
            p.state,
            state(&[("a", MAX_DOWNS + 1), ("b", MAX_DOWNS + 5)])
        );
    }

    #[test]
    fn a_flap_resets_the_count() {
        let s = state(&[("a", 1), ("b", 1)]);
        let up = vec![
            node("a", "eu", "203.0.113.1", true, 0),
            node("b", "eu", "203.0.113.2", true, 0),
        ];
        let p = plan(&cfg(), &fleet(up, 1000), &s);
        assert_eq!(p.state.members["b"].downs, 0);
    }

    #[test]
    fn removal_takes_the_allowed_share_longest_down_first_and_never_the_last() {
        // Two of three are down: 50 % of 3 is one, so the longer-down one goes, the other waits.
        let nodes = vec![
            node("a", "eu", "203.0.113.1", true, 0),
            node("b", "eu", "203.0.113.2", false, 0),
            node("c", "eu", "203.0.113.3", false, 0),
        ];
        let s = state(&[("a", 0), ("b", 5), ("c", 9)]);
        let p = plan(&cfg(), &fleet(nodes.clone(), 1000), &s);
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1", "203.0.113.2"])));
        // The next tick takes the other (50 % of 2 is one).
        let p = plan(&cfg(), &fleet(nodes, 1030), &p.state);
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1"])));
        // A lone node that is down stays: the set is never emptied.
        let one = vec![node("a", "eu", "203.0.113.1", false, 0)];
        let p = plan(&cfg(), &fleet(one, 1000), &state(&[("a", 5)]));
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1"])));
    }

    #[test]
    fn nothing_is_removed_while_no_published_node_is_up() {
        let nodes = vec![
            node("a", "eu", "203.0.113.1", false, 0),
            node("b", "eu", "203.0.113.2", false, 0),
            node("c", "eu", "203.0.113.3", false, 0),
            node("d", "eu", "203.0.113.4", false, 0),
        ];
        let mut s = state(&[("a", 5), ("b", 5), ("c", 5), ("d", 5)]);
        for _ in 0..4 {
            let p = plan(&cfg(), &fleet(nodes.clone(), 1000), &s);
            assert_eq!(p.desired[NAME].as_ref().unwrap().len(), 4, "{p:?}");
            s = p.state;
        }
    }

    #[test]
    fn a_region_that_is_down_shrinks_only_for_names_with_a_working_fallback() {
        let nodes = vec![
            node("a", "eu", "203.0.113.1", false, 0),
            node("b", "eu", "203.0.113.2", false, 0),
            node("u", "us", "203.0.113.9", true, 0),
        ];
        let mut s = state(&[("a", 5), ("b", 5), ("u", 0)]);
        s.members.get_mut("u").unwrap().region = "us".into();
        // `eu,us`: the us node is a working fallback, so one eu node may go (50 % of 3).
        let p = plan(&cfg(), &fleet(nodes.clone(), 1000), &s);
        assert_eq!(p.state.members.len(), 2, "{p:?}");
        // A second name that lists only `eu` has no fallback: the down eu nodes stay.
        let mut c = cfg();
        c.names.insert("eu-only.example.com".into(), "eu".into());
        let p = plan(&c, &fleet(nodes, 1000), &s);
        assert_eq!(p.state.members.len(), 3, "{p:?}");
        assert_eq!(p.desired["eu-only.example.com"].as_ref().unwrap().len(), 2);
        // The global name fails over to us; the eu-only one keeps every eu address.
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.9"])));
    }

    #[test]
    fn a_low_share_still_removes_one_node_per_tick() {
        let mut c = cfg();
        c.max_removal_percent = 10;
        let mut nodes = vec![node("a", "eu", "203.0.113.1", true, 0)];
        nodes.push(node("b", "eu", "203.0.113.2", false, 0));
        let p = plan(&c, &fleet(nodes, 1000), &state(&[("a", 0), ("b", 5)]));
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1"])));
    }

    #[test]
    fn only_nodes_of_a_region_some_name_uses_are_published_and_remembered() {
        let nodes = vec![
            node("a", "eu", "203.0.113.1", true, 0),
            node("x", "asia", "203.0.113.7", true, 0),
        ];
        let p = plan(&cfg(), &fleet(nodes.clone(), 1000), &State::default());
        assert!(p.state.members.contains_key("a") && !p.state.members.contains_key("x"));
        // A remembered node whose region left the options is dropped.
        let mut s = state(&[("a", 0)]);
        s.members.get_mut("a").unwrap().region = "asia".into();
        let p = plan(&cfg(), &fleet(nodes[1..].to_vec(), 1000), &s);
        assert!(p.state.members.is_empty());
    }

    #[test]
    fn a_node_the_controller_forgot_counts_as_down_and_still_has_its_addresses() {
        // b is not in the list at all. It keeps its address until it is removed, and
        // removal is not blocked by it having vanished.
        let nodes = vec![node("a", "eu", "203.0.113.1", true, 0)];
        let p = plan(
            &cfg(),
            &fleet(nodes.clone(), 1000),
            &state(&[("a", 0), ("b", 0)]),
        );
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1", "203.0.113.2"])));
        assert_eq!(p.state.members["b"].downs, 1);
        let p = plan(&cfg(), &fleet(nodes, 1030), &p.state);
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1"])));
        // Three of four vanish at once (a restarted leader that forgot them cannot be
        // `warm`, but be safe anyway): half of the four go this tick, the floors still hold.
        let s = state(&[("a", 0), ("b", 1), ("c", 1), ("d", 1)]);
        let p = plan(
            &cfg(),
            &fleet(vec![node("a", "eu", "203.0.113.1", true, 0)], 1000),
            &s,
        );
        assert_eq!(p.desired[NAME].as_ref().unwrap().len(), 2, "{p:?}");
    }

    #[test]
    fn the_state_of_the_most_nodes_fits_its_budget() {
        let mut s = State {
            started: true,
            ..State::default()
        };
        for i in 0..MAX_MEMBERS {
            s.members.insert(
                format!("{i:0>128}"),
                Member {
                    downs: u32::MAX,
                    region: "r".repeat(64),
                    addrs: vec!["2001:0db8:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap(); 8],
                },
            );
        }
        let n = serde_json::to_vec(&s).unwrap().len();
        assert!(n < 64 * 1024, "{n}");
    }

    #[test]
    fn a_region_without_published_nodes_falls_back_to_the_next_and_none_means_hands_off() {
        let nodes = vec![node("u", "us", "203.0.113.9", true, 0)];
        let p = plan(&cfg(), &fleet(nodes, 1000), &State::default());
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.9"])));
        let p = plan(&cfg(), &fleet(vec![], 1000), &State::default());
        assert_eq!(p.desired[NAME], None);
    }

    #[test]
    fn the_options_are_checked() {
        assert!(check_config(&cfg()).is_ok());
        let mut c = cfg();
        c.ttl = 5;
        assert!(check_config(&c).is_err());
        let mut c = cfg();
        c.names.insert("Bad Name".into(), "eu".into());
        assert!(check_config(&c).is_err());
        let mut c = cfg();
        c.names = (0..=MAX_NAMES)
            .map(|i| (format!("n{i}.example.com"), "eu".to_string()))
            .collect();
        assert!(check_config(&c).is_err());
        let mut c = cfg();
        c.zone_id = "../x".into();
        assert!(check_config(&c).is_err());
    }
}
