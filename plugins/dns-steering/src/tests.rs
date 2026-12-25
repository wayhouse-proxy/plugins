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
    saves: usize,
}

impl Host for FakeHost {
    fn fleet(&mut self) -> Result<Fleet, String> {
        self.fleet.clone().ok_or_else(|| "no fleet".to_string())
    }
    fn load_state(&mut self) -> Option<State> {
        self.state.borrow().clone()
    }
    fn save_state(&mut self, s: &State) -> Result<(), String> {
        self.saves += 1;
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
        saves: 0,
    }
}

/// One record in the fake zone.
#[derive(Clone)]
struct R {
    id: String,
    name: String,
    ty: String,
    content: String,
    comment: String,
    ttl: u64,
    proxied: bool,
}

fn rec(id: &str, name: &str, content: &str, comment: &str) -> R {
    R {
        id: id.into(),
        name: name.into(),
        ty: if content.contains(':') { "AAAA" } else { "A" }.into(),
        content: content.into(),
        comment: comment.into(),
        ttl: 60,
        proxied: false,
    }
}

/// A record the plugin made.
fn own(id: &str, content: &str) -> R {
    rec(id, NAME, content, COMMENT)
}

/// A Cloudflare that holds records and logs the calls it gets.
#[derive(Default)]
struct FakeCf {
    records: Vec<R>,
    calls: Vec<String>,
    fail_with: Option<u16>,
    /// Every call about this name is answered 500.
    fail_name: Option<String>,
    /// Every PATCH and DELETE is answered 500.
    fail_changes: bool,
    /// The zone's name, appended to a name outside it, as Cloudflare does.
    zone: Option<String>,
    next: usize,
}

impl Http for FakeCf {
    fn send(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<Reply, String> {
        self.calls.push(format!("{method} {url}"));
        let ok = |result: Value| {
            Ok(Reply {
                status: 200,
                body: json!({"success": true, "result": result}),
            })
        };
        let refuse = |status: u16| {
            Ok(Reply {
                status,
                body: json!({"success": false, "errors": [{"message": "denied"}]}),
            })
        };
        if let Some(status) = self.fail_with {
            return refuse(status);
        }
        let id = url.rsplit('/').next().unwrap_or_default().to_string();
        let about = match method {
            "GET" => url
                .split("name.exact=")
                .nth(1)
                .and_then(|r| r.split('&').next())
                .map(str::to_string),
            "POST" => body.and_then(|b| b["name"].as_str()).map(str::to_string),
            _ => self
                .records
                .iter()
                .find(|r| r.id == id)
                .map(|r| r.name.clone()),
        };
        if about.is_some() && about == self.fail_name {
            return refuse(500);
        }
        if self.fail_changes && matches!(method, "PATCH" | "DELETE") {
            return refuse(500);
        }
        match method {
            "GET" => ok(Value::Array(
                self.records
                    .iter()
                    .filter(|r| Some(&r.name) == about.as_ref())
                    .map(|r| {
                        json!({"id": r.id, "type": r.ty, "name": r.name, "content": r.content,
                               "comment": r.comment, "ttl": r.ttl, "proxied": r.proxied})
                    })
                    .collect(),
            )),
            "POST" | "PATCH" => {
                let b = body.unwrap();
                assert_eq!(b["proxied"], false);
                assert_eq!(b["ttl"], 60);
                assert_eq!(b["comment"], COMMENT);
                if method == "PATCH" {
                    let r = self.records.iter_mut().find(|r| r.id == id).unwrap();
                    assert_eq!(b["content"], r.content.as_str());
                    r.ttl = 60;
                    r.proxied = false;
                } else {
                    self.next += 1;
                    let mut name = b["name"].as_str().unwrap().to_string();
                    if let Some(z) = self.zone.as_ref().filter(|z| !name.ends_with(z.as_str())) {
                        name = format!("{name}.{z}");
                    }
                    let mut r = rec(
                        &format!("new{}", self.next),
                        &name,
                        b["content"].as_str().unwrap(),
                        b["comment"].as_str().unwrap(),
                    );
                    assert_eq!(b["type"], r.ty.as_str());
                    r.ty = b["type"].as_str().unwrap().into();
                    let created = json!({"id": r.id, "name": r.name});
                    self.records.push(r);
                    return ok(created);
                }
                ok(json!({}))
            }
            "DELETE" => {
                self.records.retain(|r| r.id != id);
                ok(json!({}))
            }
            _ => unreachable!(),
        }
    }
}

fn contents(cf: &FakeCf) -> Vec<String> {
    let mut v: Vec<String> = cf.records.iter().map(|r| r.content.clone()).collect();
    v.sort();
    v
}

#[test]
fn nothing_changes_while_the_controller_is_not_warm() {
    let mut h = host(vec![], false);
    let mut cf = FakeCf {
        records: vec![own("x", "203.0.113.1")],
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
        records: vec![own("x", "203.0.113.1")],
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
    assert_eq!(cf.calls.len(), 1, "one refusal ends the name");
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
    assert!(
        !note.contains("Cloudflare"),
        "running out of calls is no error: {note}"
    );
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
    assert_eq!(caps["state"]["max_bytes"], 65536);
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

#[test]
fn records_the_plugin_did_not_create_are_never_touched_and_stop_the_name() {
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut cf = FakeCf {
        records: vec![
            rec("hand", NAME, "203.0.113.50", "my own record"),
            own("old", "203.0.113.99"),
        ],
        ..FakeCf::default()
    };
    let e = tick(&cfg(), &mut h, &mut cf).unwrap_err();
    assert!(
        e.contains("203.0.113.50") && e.contains("did not create"),
        "{e}"
    );
    assert_eq!(cf.calls.len(), 1, "only the listing: {:?}", cf.calls);
    assert_eq!(cf.records.len(), 2);
}

#[test]
fn a_family_the_nodes_do_not_cover_is_left_alone() {
    // Only IPv4 nodes: AAAA records at the name, ours or not, are not managed.
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut cf = FakeCf {
        records: vec![
            own("v6", "2001:db8::7"),
            rec("v6hand", NAME, "2001:db8::8", "someone"),
        ],
        ..FakeCf::default()
    };
    tick(&cfg(), &mut h, &mut cf).unwrap();
    assert_eq!(contents(&cf), ["2001:db8::7", "2001:db8::8", "203.0.113.1"]);
}

#[test]
fn a_node_missing_from_the_list_does_not_trigger_mass_deletion() {
    // Four published nodes, the controller lists only one of them.
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let members: BTreeMap<String, plan::Member> = ["a", "b", "c", "d"]
        .iter()
        .enumerate()
        .map(|(i, n)| {
            (
                (*n).to_string(),
                plan::Member {
                    downs: 1,
                    region: "eu".into(),
                    addrs: vec![format!("203.0.113.{}", i + 1).parse().unwrap()],
                },
            )
        })
        .collect();
    h.state = RefCell::new(Some(State {
        members,
        started: true,
    }));
    let mut cf = FakeCf {
        records: (1..=4)
            .map(|i| own(&format!("r{i}"), &format!("203.0.113.{i}")))
            .collect(),
        ..FakeCf::default()
    };
    tick(&cfg(), &mut h, &mut cf).unwrap();
    // Half of four goes, never more: two records stay besides the one that is up.
    assert_eq!(cf.records.len(), 2, "{:?}", contents(&cf));
    assert!(h.state.borrow().as_ref().unwrap().members.contains_key("a"));
}

#[test]
fn one_failing_name_does_not_stop_the_others() {
    let mut c = cfg();
    c.names.insert("us.play.example.com".into(), "eu".into());
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut cf = FakeCf {
        fail_name: Some(NAME.into()),
        ..FakeCf::default()
    };
    let e = tick(&c, &mut h, &mut cf).unwrap_err();
    assert!(e.contains(NAME), "{e}");
    assert!(
        cf.records.iter().any(|r| r.name == "us.play.example.com"),
        "the other name was still steered"
    );
}

#[test]
fn a_failed_add_keeps_the_old_records_and_is_reported() {
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut cf = FakeCf {
        records: vec![own("old", "203.0.113.99")],
        fail_name: Some(NAME.into()),
        ..FakeCf::default()
    };
    let e = tick(&cfg(), &mut h, &mut cf).unwrap_err();
    assert!(e.contains(NAME), "{e}");
    assert_eq!(contents(&cf), ["203.0.113.99"]);
}

#[test]
fn its_own_records_with_another_ttl_or_proxied_are_updated() {
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut r = own("r1", "203.0.113.1");
    r.ttl = 1;
    r.proxied = true;
    let mut cf = FakeCf {
        records: vec![r],
        ..FakeCf::default()
    };
    tick(&cfg(), &mut h, &mut cf).unwrap();
    assert!(cf.calls.iter().any(|c| c.starts_with("PATCH")));
    assert_eq!((cf.records[0].ttl, cf.records[0].proxied), (60, false));
    cf.calls.clear();
    tick(&cfg(), &mut h, &mut cf).unwrap();
    assert_eq!(cf.calls.len(), 1, "now quiet");
}

#[test]
fn a_failing_add_stops_the_adds_at_that_name() {
    let nodes: Vec<Node> = (1..=6)
        .map(|i| node(&format!("n{i}"), &format!("203.0.113.{i}"), true))
        .collect();
    let mut h = host(nodes, true);
    let mut cf = FakeCf {
        fail_name: Some(NAME.into()),
        ..FakeCf::default()
    };
    // The listing works for no name here, so use a fake that lets the listing through:
    // 500 on POST only.
    cf.fail_name = None;
    let mut posts = 0;
    struct RefusePost<'a>(&'a mut FakeCf, &'a mut usize);
    impl Http for RefusePost<'_> {
        fn send(&mut self, m: &str, u: &str, b: Option<&Value>) -> Result<Reply, String> {
            if m == "POST" {
                *self.1 += 1;
                self.0.calls.push(format!("{m} {u}"));
                return Ok(Reply {
                    status: 500,
                    body: json!({"success": false, "errors": [{"message": "no"}]}),
                });
            }
            self.0.send(m, u, b)
        }
    }
    let e = tick(&cfg(), &mut h, &mut RefusePost(&mut cf, &mut posts)).unwrap_err();
    assert!(e.contains("adding"), "{e}");
    assert_eq!(posts, 1, "{:?}", cf.calls);
}

#[test]
fn state_is_saved_only_when_it_changed() {
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let mut cf = FakeCf::default();
    tick(&cfg(), &mut h, &mut cf).unwrap();
    tick(&cfg(), &mut h, &mut cf).unwrap();
    tick(&cfg(), &mut h, &mut cf).unwrap();
    assert_eq!(h.saves, 1);
}

#[test]
fn a_name_outside_the_zone_leaves_no_record_behind_and_says_why() {
    let mut h = host(
        vec![
            node("a", "203.0.113.1", true),
            node("b", "203.0.113.2", true),
        ],
        true,
    );
    let mut cf = FakeCf {
        zone: Some("example.net".into()),
        ..FakeCf::default()
    };
    let err = tick(&cfg(), &mut h, &mut cf).unwrap_err();
    assert!(err.contains("not in this zone"), "{err}");
    assert!(cf.records.is_empty(), "{:?}", contents(&cf));
}

#[test]
fn a_failing_change_ends_the_changes_at_that_name() {
    let mut h = host(vec![node("a", "203.0.113.1", true)], true);
    let stale: Vec<R> = (2..9)
        .map(|i| own(&format!("x{i}"), &format!("203.0.113.{i}")))
        .collect();
    let mut cf = FakeCf {
        records: stale,
        fail_changes: true,
        ..FakeCf::default()
    };
    tick(&cfg(), &mut h, &mut cf).unwrap_err();
    let deletes = cf.calls.iter().filter(|c| c.starts_with("DELETE")).count();
    assert_eq!(deletes, 1, "{:?}", cf.calls);
}
