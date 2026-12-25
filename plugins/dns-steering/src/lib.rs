//! `dns-steering`: keeps Cloudflare A and AAAA records in step with the edge nodes that are up.
//!
//! Every tick the plugin reads the nodes the controller has heard from (`fleet_nodes_get`),
//! decides which of them are published ([`plan`]: hold-down, removal after consecutive down
//! ticks, floors, fail static) and makes the records of each steered name match, through the
//! Cloudflare API with the `CLOUDFLARE_API_TOKEN` secret slot (`DNS:Edit` on the zone). It never
//! acts while the controller says the picture is not `warm` (a leader change would otherwise
//! look like every node vanishing), and it only ever publishes addresses inside the networks
//! the operator approved, because the host hides all others from it.
//!
//! One guest call may make 8 HTTP requests: one listing per name, then the changes that fit.
//! What does not fit is done on the next tick (the work is idempotent).

use std::collections::BTreeSet;
use std::net::IpAddr;

use serde_json::{json, Value};

pub mod plan;

use plan::{Config, Fleet, State};

// Re-export so the linker keeps `alloc` and the ABI section.
pub use wayhouse_plugin_abi::alloc;

const API: &str = "https://api.cloudflare.com/client/v4";
/// HTTP requests one guest call may make.
pub const CALL_BUDGET: usize = 8;
const _: () = assert!(plan::MAX_NAMES < CALL_BUDGET);
/// Records asked for in one listing.
const LIST_PAGE: usize = 1000;
/// Marks the records the plugin made.
const COMMENT: &str = "managed by wayhouse dns-steering";

/// What Cloudflare answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

/// The HTTP side, so the logic runs natively in tests.
pub trait Http {
    fn send(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<Reply, String>;
}

/// The rest of the host, so the tick runs natively in tests.
pub trait Host {
    fn fleet(&mut self) -> Result<Fleet, String>;
    fn load_state(&mut self) -> Option<State>;
    fn save_state(&mut self, state: &State) -> Result<(), String>;
}

fn succeeded(r: &Reply) -> bool {
    (200..300).contains(&r.status) && r.body["success"].as_bool() == Some(true)
}

fn failure(r: &Reply) -> String {
    let msg = r.body["errors"]
        .get(0)
        .and_then(|e| e["message"].as_str())
        .unwrap_or("no error message");
    match r.status {
        401 | 403 => format!(
            "Cloudflare refused the token ({}): {msg}; it needs DNS:Edit on the zone",
            r.status
        ),
        s => format!("Cloudflare answered {s}: {msg}"),
    }
}

/// Cloudflare ids are hex, but only the shape matters: the id goes into a URL.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn record_type(ip: &IpAddr) -> &'static str {
    if ip.is_ipv4() {
        "A"
    } else {
        "AAAA"
    }
}

const BUDGET_MSG: &str = "the call budget is used up";

/// Counts the calls of one tick; past the budget a request is refused, not sent.
struct Budgeted<'a, H: Http> {
    http: &'a mut H,
    left: usize,
}

impl<H: Http> Budgeted<'_, H> {
    fn send(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<Reply, String> {
        if self.left == 0 {
            return Err(BUDGET_MSG.into());
        }
        self.left -= 1;
        self.http.send(method, url, body)
    }
}

/// One record of ours or someone else's at a steered name.
struct Rec<'a> {
    id: &'a str,
    ip: IpAddr,
    own: bool,
    ttl: Option<u64>,
    proxied: bool,
}

/// What `reconcile` did at one name.
#[derive(Default)]
struct Outcome {
    /// Nothing is left for the next tick.
    done: bool,
    errors: Vec<String>,
}

fn record_body(name: &str, ip: &IpAddr, ttl: u32) -> Value {
    json!({"type": record_type(ip), "name": name, "content": ip.to_string(),
           "ttl": ttl, "proxied": false, "comment": COMMENT})
}

/// Makes the records the plugin owns at `name` equal `want`: new ones first, then the stale ones
/// go, so the name never has fewer addresses than it must. Only the record types `want` has are
/// managed (a family the node network does not cover is never touched), only records carrying
/// the plugin's comment are changed or deleted, and a name that holds other A/AAAA records of
/// those types is left exactly as it is, with an error that says so.
fn reconcile<H: Http>(
    zone: &str,
    name: &str,
    want: &BTreeSet<IpAddr>,
    ttl: u32,
    http: &mut Budgeted<'_, H>,
) -> Outcome {
    let mut out = Outcome::default();
    let fail = |out: &mut Outcome, why: String| out.errors.push(format!("{name}: {why}"));
    let list = match http.send(
        "GET",
        &format!("{API}/zones/{zone}/dns_records?name.exact={name}&per_page={LIST_PAGE}"),
        None,
    ) {
        Ok(l) if succeeded(&l) => l,
        Ok(l) => {
            fail(&mut out, failure(&l));
            return out;
        }
        Err(e) => {
            // Out of budget: this name waits for the next tick, without an error.
            if e != BUDGET_MSG {
                fail(&mut out, e);
                out.done = true;
            }
            return out;
        }
    };
    let listed = list.body["result"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if listed.len() >= LIST_PAGE {
        fail(
            &mut out,
            format!("{LIST_PAGE} or more records here: nothing changed"),
        );
        return out;
    }
    let types: BTreeSet<&str> = want.iter().map(record_type).collect();
    let mut have: Vec<Rec> = Vec::new();
    for r in listed {
        let ty = r["type"].as_str().unwrap_or_default();
        if !types.contains(ty)
            || !r["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let (Some(id), Some(ip)) = (
            r["id"].as_str().filter(|id| valid_id(id)),
            r["content"].as_str().and_then(|c| c.parse::<IpAddr>().ok()),
        ) else {
            fail(&mut out, "an unreadable record: nothing changed".into());
            return out;
        };
        have.push(Rec {
            id,
            ip,
            own: r["comment"].as_str() == Some(COMMENT),
            ttl: r["ttl"].as_u64(),
            proxied: r["proxied"].as_bool().unwrap_or(false),
        });
    }
    let foreign: Vec<String> = have
        .iter()
        .filter(|r| !r.own)
        .map(|r| r.ip.to_string())
        .collect();
    if !foreign.is_empty() {
        fail(
            &mut out,
            format!(
                "holds A/AAAA records the plugin did not create ({}): nothing changed here; \
                 delete them or steer another name",
                foreign.join(", ")
            ),
        );
        return out;
    }
    let url = format!("{API}/zones/{zone}/dns_records");
    let mut added_all = true;
    for ip in want.iter().filter(|ip| !have.iter().any(|r| r.ip == **ip)) {
        match http.send("POST", &url, Some(&record_body(name, ip, ttl))) {
            Ok(r) if succeeded(&r) => {
                // Cloudflare appends the zone to a name outside it: take that record back.
                let made = r.body["result"]["name"].as_str();
                if made.is_some_and(|n| !n.eq_ignore_ascii_case(name)) {
                    fail(
                        &mut out,
                        "the name is not in this zone: nothing kept".into(),
                    );
                    if let Some(id) = r.body["result"]["id"].as_str().filter(|id| valid_id(id)) {
                        match http.send("DELETE", &format!("{url}/{id}"), None) {
                            Ok(x) if succeeded(&x) => {}
                            _ => fail(&mut out, "delete the record it made by hand".into()),
                        }
                    }
                    out.done = true;
                    return out;
                }
            }
            // The first failure ends the adds at this name: the next would fail the same way and
            // use up the tick's calls.
            Ok(r) => {
                added_all = false;
                fail(&mut out, format!("adding {ip}: {}", failure(&r)));
                break;
            }
            Err(e) if e == BUDGET_MSG => return out,
            Err(e) => {
                added_all = false;
                fail(&mut out, format!("adding {ip}: {e}"));
                break;
            }
        }
    }
    // Records of ours with another ttl or proxied.
    for r in have
        .iter()
        .filter(|r| want.contains(&r.ip) && (r.ttl != Some(u64::from(ttl)) || r.proxied))
    {
        match http.send(
            "PATCH",
            &format!("{url}/{}", r.id),
            Some(&record_body(name, &r.ip, ttl)),
        ) {
            Ok(x) if succeeded(&x) => {}
            // One failure ends the updates here, so they cannot starve the next names.
            Ok(x) => {
                fail(&mut out, format!("updating {}: {}", r.ip, failure(&x)));
                break;
            }
            Err(e) if e == BUDGET_MSG => return out,
            Err(e) => {
                fail(&mut out, format!("updating {}: {e}", r.ip));
                break;
            }
        }
    }
    // A name that could not get all its addresses does not lose any yet.
    if added_all {
        let mut kept: BTreeSet<IpAddr> = BTreeSet::new();
        for r in &have {
            if want.contains(&r.ip) && kept.insert(r.ip) {
                continue;
            }
            match http.send("DELETE", &format!("{url}/{}", r.id), None) {
                Ok(x) if succeeded(&x) => {}
                Ok(x) => {
                    fail(&mut out, format!("deleting {}: {}", r.ip, failure(&x)));
                    break;
                }
                Err(e) if e == BUDGET_MSG => return out,
                Err(e) => {
                    fail(&mut out, format!("deleting {}: {e}", r.ip));
                    break;
                }
            }
        }
    }
    out.done = true;
    out
}

/// One tick. `Ok` is a note for the log; `Err` lists every name that went wrong (the others
/// were still done).
pub fn tick(cfg: &Config, host: &mut impl Host, http: &mut impl Http) -> Result<String, String> {
    plan::check_config(cfg)?;
    let fleet = host.fleet()?;
    if !fleet.warm {
        return Ok("the controller has not heard from every node yet: nothing changed".into());
    }
    let prev = host.load_state().unwrap_or_default();
    let p = plan::plan(cfg, &fleet, &prev);
    // Only when it changed: each save is a replicated write.
    if prev != p.state {
        host.save_state(&p.state)?;
    }
    let mut budget = Budgeted {
        http,
        left: CALL_BUDGET,
    };
    let mut notes = p.notes.clone();
    let mut errors = Vec::new();
    let mut pending = 0;
    for (name, want) in &p.desired {
        let Some(want) = want else { continue };
        let out = reconcile(&cfg.zone_id, name, want, cfg.ttl, &mut budget);
        errors.extend(out.errors);
        if !out.done {
            pending += 1;
        }
    }
    if pending > 0 {
        notes.push(format!("{pending} name(s) continue on the next tick"));
    }
    notes.push(format!("{} node(s) published", p.state.members.len()));
    let notes = notes.join("; ");
    if errors.is_empty() {
        Ok(notes)
    } else {
        Err(format!("{} ({notes})", errors.join("; ")))
    }
}

#[cfg(target_arch = "wasm32")]
mod guest {
    const STATE_KEY: &str = "steer";
    use std::sync::Mutex;

    use super::*;
    use base64::Engine;

    // The capability declaration the host reads without running the module.
    #[used]
    #[link_section = "wayhouse.plugin-caps"]
    static CAPS: [u8; include_bytes!("../caps.json").len()] = *include_bytes!("../caps.json");

    #[used]
    #[link_section = "wayhouse.plugin-manifest"]
    static MANIFEST: [u8; include_bytes!("../manifest.json").len()] =
        *include_bytes!("../manifest.json");

    #[link(wasm_import_module = "wayhouse")]
    extern "C" {
        fn log(level: i32, ptr: i32, len: i32);
        fn state_get(kptr: i32, klen: i32, out_ptr: i32, out_cap: i32) -> i32;
        fn state_put(kptr: i32, klen: i32, vptr: i32, vlen: i32) -> i32;
        fn http_request(ptr: i32, len: i32) -> i32;
        fn http_read(out_ptr: i32, out_cap: i32) -> i32;
        fn fleet_nodes_get(out_ptr: i32, out_cap: i32) -> i32;
    }

    /// The controller lists at most 256 nodes; with the longest tags one entry is about 4 KiB.
    const FLEET_BUF: usize = 1024 * 1024;

    static CONFIG: Mutex<Option<Result<Config, String>>> = Mutex::new(None);

    fn say(level: i32, msg: &str) {
        // SAFETY: pointer and length describe `msg`, valid for the call.
        unsafe { log(level, msg.as_ptr() as i32, msg.len() as i32) };
    }

    struct WasmHost;
    struct WasmHttp;

    impl Host for WasmHost {
        fn fleet(&mut self) -> Result<Fleet, String> {
            let mut buf = vec![0u8; FLEET_BUF];
            // SAFETY: `buf` is valid for its length; the host writes at most `out_cap` bytes.
            let n = unsafe { fleet_nodes_get(buf.as_mut_ptr() as i32, buf.len() as i32) };
            let n = usize::try_from(n)
                .map_err(|_| "the node list did not fit the buffer".to_string())?;
            serde_json::from_slice(&buf[..n]).map_err(|e| format!("unreadable node list: {e}"))
        }

        fn load_state(&mut self) -> Option<State> {
            let mut buf = vec![0u8; 64 * 1024];
            // SAFETY: key and `buf` are valid for the call; the host writes at most `buf.len()` bytes.
            let n = unsafe {
                state_get(
                    STATE_KEY.as_ptr() as i32,
                    STATE_KEY.len() as i32,
                    buf.as_mut_ptr() as i32,
                    buf.len() as i32,
                )
            };
            let n = usize::try_from(n).ok()?;
            serde_json::from_slice(buf.get(..n)?).ok()
        }

        fn save_state(&mut self, state: &State) -> Result<(), String> {
            let doc = serde_json::to_vec(state).map_err(|e| e.to_string())?;
            // SAFETY: key and value are valid for the call.
            let rc = unsafe {
                state_put(
                    STATE_KEY.as_ptr() as i32,
                    STATE_KEY.len() as i32,
                    doc.as_ptr() as i32,
                    doc.len() as i32,
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                Err("could not store the state".into())
            }
        }
    }

    impl Http for WasmHttp {
        fn send(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<Reply, String> {
            let mut req = json!({
                "method": method,
                "url": url,
                "headers": {
                    "Authorization": "Bearer ${secret:CLOUDFLARE_API_TOKEN}",
                    "Content-Type": "application/json",
                },
            });
            if let Some(b) = body {
                let raw = serde_json::to_vec(b).map_err(|e| e.to_string())?;
                req["body"] = Value::String(base64::engine::general_purpose::STANDARD.encode(raw));
            }
            let doc = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
            // SAFETY: pointer and length describe `doc`, valid for the call.
            let len = unsafe { http_request(doc.as_ptr() as i32, doc.len() as i32) };
            let len = usize::try_from(len).map_err(|_| "the request was refused".to_string())?;
            let mut out = vec![0u8; len];
            // SAFETY: `out` is valid for `len` bytes, the size the host announced.
            let got = unsafe { http_read(out.as_mut_ptr() as i32, out.len() as i32) };
            if got < 0 {
                return Err("could not read the response".into());
            }
            let v: Value = serde_json::from_slice(&out).map_err(|e| e.to_string())?;
            if let Some(e) = v["error"].as_str() {
                return Err(format!("the HTTP call failed: {e}"));
            }
            let status = v["status"].as_u64().unwrap_or(0) as u16;
            let raw = base64::engine::general_purpose::STANDARD
                .decode(v["body"].as_str().unwrap_or(""))
                .map_err(|e| e.to_string())?;
            Ok(Reply {
                status,
                body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
            })
        }
    }

    #[no_mangle]
    pub extern "C" fn init(config_ptr: i32, config_len: i32) {
        // SAFETY: the host wrote `config_len` bytes at `config_ptr` (from `alloc`) before the call.
        let raw =
            unsafe { std::slice::from_raw_parts(config_ptr as *const u8, config_len as usize) };
        let cfg =
            serde_json::from_slice::<Config>(raw).map_err(|e| format!("unreadable options: {e}"));
        *CONFIG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cfg);
    }

    #[no_mangle]
    pub extern "C" fn on_timer() {
        let cfg = CONFIG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match cfg {
            Some(Ok(cfg)) => match tick(&cfg, &mut WasmHost, &mut WasmHttp) {
                Ok(note) => say(2, &format!("dns-steering: {note}")),
                Err(e) => say(0, &format!("dns-steering: {e}")),
            },
            Some(Err(e)) => say(0, &format!("dns-steering: {e}")),
            None => say(0, "dns-steering: not initialised"),
        }
    }
}

#[cfg(test)]
mod tests;
