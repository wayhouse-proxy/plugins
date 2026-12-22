use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::plan::{Fleet, Node};

const NAME: &str = "eu.play.example.com";

fn cfg() -> Config {
    Config {
        zone_id: "zone1".into(),
        names: BTreeMap::from([(NAME.to_string(), "eu".to_string())]),
        networks: "203.0.113.0/24".into(),
        ttl: 60,
        hold_down_secs: 300,
        down_after_ticks: 2,
        max_removal_percent: 50,
    }
}

fn node(name: &str, addr: &str, up: bool) -> Node {
    Node {
        instance: name.into(),
        region: Some("eu".into()),
        public_addrs: vec![addr.parse().unwrap()],
        up,
        since: 0,
    }
}

struct FakeHost {
    fleet: Option<Fleet>,
    state: RefCell<Option<State>>,
}

impl Host for FakeHost {
    fn fleet(&mut self) -> Result<Fleet, String> {
        self.fleet.clone().ok_or_else(|| "no fleet".to_string())
    }
    fn load_state(&mut self) -> Option<State> {
        self.state.borrow().clone()
    }
    fn save_state(&mut self, s: &State) -> Result<(), String> {
        *self.state.borrow_mut() = Some(s.clone());
        Ok(())
    }
}

fn host(nodes: Vec<Node>, warm: bool) -> FakeHost {
    FakeHost {
        fleet: Some(Fleet {
            warm,
            as_of: 1000,
            nodes,
        }),
        state: RefCell::new(None),
    }
}

/// A Cloudflare that holds records and logs the calls it gets.
#[derive(Default)]
struct FakeCf {
    records: Vec<(String, String, String)>, // id, type, content
    calls: Vec<String>,
    fail_with: Option<u16>,
}

impl Http for FakeCf {
    fn send(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<Reply, String> {
        self.calls.push(format!("{method} {url}"));
        if let Some(status) = self.fail_with {
            return Ok(Reply {
                status,
                body: json!({"success": false, "errors": [{"message": "denied"}]}),
            });
        }
        let ok = |result: Value| {
            Ok(Reply {
                status: 200,
                body: json!({"success": true, "result": result}),
            })
        };
        match method {
            "GET" => ok(Value::Array(
                self.records
                    .iter()
                    .map(|(id, ty, c)| json!({"id": id, "type": ty, "name": NAME, "content": c}))
                    .collect(),
            )),
            "POST" => {
                let b = body.unwrap();
                let id = format!("id{}", self.records.len() + self.calls.len());
                assert_eq!(b["proxied"], false);
                assert_eq!(b["ttl"], 60);
                self.records.push((
                    id,
                    b["type"].as_str().unwrap().into(),
                    b["content"].as_str().unwrap().into(),
                ));
                ok(json!({}))
            }
            "DELETE" => {
                let id = url.rsplit('/').next().unwrap();
                self.records.retain(|(i, _, _)| i != id);
                ok(json!({}))
            }
            _ => unreachable!(),
        }
    }
}

fn contents(cf: &FakeCf) -> Vec<String> {
    let mut v: Vec<String> = cf.records.iter().map(|(_, _, c)| c.clone()).collect();
    v.sort();
    v
}

#[test]
fn it_adds_missing_records_then_removes_stale_ones_and_is_quiet_when_equal() {
    let mut h = host(
        vec![
            node("a", "203.0.113.1", true),
            node("b", "2001:db8::2", true),
        ],
        true,
    );
    let mut cf = FakeCf {
        records: vec![("old".into(), "A".into(), "203.0.113.99".into())],
        ..FakeCf::default()
    };
    let note = tick(&cfg(), &mut h, &mut cf).unwrap();
    assert_eq!(contents(&cf), ["2001:db8::2", "203.0.113.1"]);
    assert!(note.contains("2 node(s) published"), "{note}");
    // Creates come before the delete, and the AAAA record has the right type.
    let kinds: Vec<&str> = cf
        .calls
        .iter()
        .map(|c| c.split(' ').next().unwrap())
        .collect();
    assert_eq!(kinds, ["GET", "POST", "POST", "DELETE"]);
    assert!(cf
        .records
        .iter()
        .any(|(_, t, c)| t == "AAAA" && c == "2001:db8::2"));
    // The same picture again changes nothing.
    cf.calls.clear();
    tick(&cfg(), &mut h, &mut cf).unwrap();
    assert_eq!(cf.calls.len(), 1, "{:?}", cf.calls);
}

#[test]
fn nothing_changes_while_the_controller_is_not_warm() {
    let mut h = host(vec![], false);
    let mut cf = FakeCf {
        records: vec![("x".into(), "A".into(), "203.0.113.1".into())],
        ..FakeCf::default()
    };
    let note = tick(&cfg(), &mut h, &mut cf).unwrap();
    assert!(note.contains("nothing changed"), "{note}");
    assert!(cf.calls.is_empty());
    assert_eq!(cf.records.len(), 1);
    assert!(
        h.state.borrow().is_none(),
        "a cold picture is not remembered either"
    );
}

#[test]
fn an_empty_fleet_leaves_the_records_alone() {
    let mut h = host(vec![], true);
    let mut cf = FakeCf {
        records: vec![("x".into(), "A".into(), "203.0.113.1".into())],
        ..FakeCf::default()
    };
    tick(&cfg(), &mut h, &mut cf).unwrap();
    assert!(cf.calls.is_empty());
    assert_eq!(contents(&cf), ["203.0.113.1"]);
}

#[test]
fn a_refused_token_is_an_error_with_the_scope_it_needs() {
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut cf = FakeCf {
        fail_with: Some(403),
        ..FakeCf::default()
    };
    let e = tick(&cfg(), &mut h, &mut cf).unwrap_err();
    assert!(e.contains("DNS:Edit"), "{e}");
}

#[test]
fn one_tick_stays_inside_the_call_budget_and_finishes_on_the_next() {
    let nodes: Vec<Node> = (1..=10)
        .map(|i| node(&format!("n{i}"), &format!("203.0.113.{i}"), true))
        .collect();
    let mut h = host(nodes, true);
    let mut cf = FakeCf::default();
    let note = tick(&cfg(), &mut h, &mut cf).unwrap();
    assert!(cf.calls.len() <= CALL_BUDGET, "{}", cf.calls.len());
    assert!(note.contains("continue on the next tick"), "{note}");
    assert_eq!(cf.records.len(), CALL_BUDGET - 1);
    tick(&cfg(), &mut h, &mut cf).unwrap();
    assert_eq!(cf.records.len(), 10);
}

#[test]
fn bad_options_are_refused_before_anything_is_sent() {
    let mut c = cfg();
    c.ttl = 1;
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut cf = FakeCf::default();
    assert!(tick(&c, &mut h, &mut cf).is_err());
    assert!(cf.calls.is_empty());
}

#[test]
fn caps_and_manifest_declare_what_the_plugin_uses() {
    let caps: Value = serde_json::from_str(include_str!("../caps.json")).unwrap();
    assert_eq!(
        caps["http"]["hosts"],
        json!([{"host": "api.cloudflare.com"}])
    );
    assert_eq!(caps["fleet_nodes"]["networks"], json!(["${opt:networks}"]));
    assert_eq!(caps["tick_interval_secs"], 30);
    let manifest: Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    assert_eq!(
        manifest["bindings"],
        json!([{"option": "networks", "kind": "cidr"}])
    );
    let sample: Config = serde_json::from_str(include_str!("../check-config.json")).unwrap();
    assert!(plan::check_config(&sample).is_ok());
}
