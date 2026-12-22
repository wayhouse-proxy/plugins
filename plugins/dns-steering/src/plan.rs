//! The decision part of the plugin, pure so it runs natively in tests: which nodes are
//! published, and which addresses each steered name gets.
//!
//! Rules (design 2026-11-23 and 2026-12-22): a node joins after it was up for the hold-down
//! (the very first run joins every up node at once); a published node leaves after
//! `down_after_ticks` consecutive down ticks; one tick never removes more than
//! `max_removal_percent` of the published nodes (it removes nothing instead) and never
//! empties the set; a name serves the first region of its list that has a published node, and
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

/// What the plugin remembers between ticks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Published nodes, with their consecutive down ticks.
    pub members: BTreeMap<String, u32>,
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

/// Decides the published set and the desired records for this tick.
pub fn plan(cfg: &Config, fleet: &Fleet, prev: &State) -> Plan {
    let by_name: BTreeMap<&str, &Node> = fleet
        .nodes
        .iter()
        .map(|n| (n.instance.as_str(), n))
        .collect();
    let mut notes = Vec::new();
    let mut members: BTreeMap<String, u32> = BTreeMap::new();
    let mut leaving: Vec<&String> = Vec::new();

    // Published nodes: count down ticks.
    for (name, downs) in &prev.members {
        let up = by_name.get(name.as_str()).is_some_and(|n| n.up);
        let downs = if up { 0 } else { downs.saturating_add(1) };
        if downs >= cfg.down_after_ticks {
            leaving.push(name);
        }
        members.insert(name.clone(), downs);
    }
    // Floors: not too many at once, and never everyone.
    if !leaving.is_empty() {
        let over = leaving.len() * 100 > cfg.max_removal_percent as usize * prev.members.len();
        let everyone = leaving.len() == members.len();
        if over || everyone {
            notes.push(format!(
                "kept {} node(s) that look down: {}",
                leaving.len(),
                if everyone {
                    "it would empty the set"
                } else {
                    "more than the allowed share"
                }
            ));
        } else {
            for name in &leaving {
                members.remove(name.as_str());
            }
            notes.push(format!("removed {} node(s)", leaving.len()));
        }
    }
    // New nodes: after the hold-down, or at once on the first run.
    for n in &fleet.nodes {
        if members.contains_key(&n.instance) || !n.up || n.public_addrs.is_empty() {
            continue;
        }
        let held = fleet.as_of.saturating_sub(n.since) >= cfg.hold_down_secs;
        if held || !prev.started {
            members.insert(n.instance.clone(), 0);
        }
    }

    let mut desired = BTreeMap::new();
    for (name, regions) in &cfg.names {
        let pick = regions_of(regions).into_iter().find_map(|r| {
            let addrs: BTreeSet<IpAddr> = members
                .keys()
                .filter_map(|m| by_name.get(m.as_str()))
                .filter(|n| n.region.as_deref() == Some(r))
                .flat_map(|n| n.public_addrs.iter().copied())
                .collect();
            (!addrs.is_empty()).then_some(addrs)
        });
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

    fn state(members: &[(&str, u32)]) -> State {
        State {
            members: members
                .iter()
                .map(|(n, d)| ((*n).to_string(), *d))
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
    fn a_flap_resets_the_count() {
        let s = state(&[("a", 1), ("b", 1)]);
        let up = vec![
            node("a", "eu", "203.0.113.1", true, 0),
            node("b", "eu", "203.0.113.2", true, 0),
        ];
        let p = plan(&cfg(), &fleet(up, 1000), &s);
        assert_eq!(p.state.members["b"], 0);
    }

    #[test]
    fn one_tick_never_removes_more_than_the_allowed_share_or_everyone() {
        // Two of three look down: 66 % is over 50 %, so nothing is removed.
        let nodes = vec![
            node("a", "eu", "203.0.113.1", true, 0),
            node("b", "eu", "203.0.113.2", false, 0),
            node("c", "eu", "203.0.113.3", false, 0),
        ];
        let s = state(&[("a", 0), ("b", 5), ("c", 5)]);
        let p = plan(&cfg(), &fleet(nodes, 1000), &s);
        assert_eq!(p.desired[NAME].as_ref().unwrap().len(), 3);
        // A lone node that is down stays: the set is never emptied.
        let one = vec![node("a", "eu", "203.0.113.1", false, 0)];
        let p = plan(&cfg(), &fleet(one, 1000), &state(&[("a", 5)]));
        assert_eq!(p.desired[NAME], Some(ips(&["203.0.113.1"])));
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
