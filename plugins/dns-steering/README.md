# dns-steering

Keeps Cloudflare `A` and `AAAA` records at a few names pointing at the proxy nodes that are
up, so players resolve to a node that works. It reads the fleet through the `fleet_nodes`
capability (wayhouse 0.6, plugin ABI 0.4) every 30 seconds.

## Install options

| Option | Meaning |
| --- | --- |
| `zone_id` | The Cloudflare zone that holds the names (the id on the zone overview). |
| `names` | Name to regions, best first, for example `{"eu.play.example.com": "eu,us"}`. At most 4 names. A node's region is the proxy's `--region`. |
| `networks` | The prefix your nodes' public addresses are in. This is the approval the controller enforces: a node with no address in it is never shown to the plugin, so a leaked proxy token cannot steer players elsewhere. Only the address families it covers are managed. |
| `ttl` | Record TTL in seconds, 60 to 3600 (default 60). |
| `hold_down_secs` | A new or returning node must be up this long before it is published (default 300; the first run publishes at once). |
| `down_after_ticks` | A published node is removed after this many consecutive 30 s ticks down (default 2). |
| `max_removal_percent` | One tick removes at most this share of the published nodes, those down longest first (at least one), never the last one, and nothing at all while none of the published nodes is up (default 50). A down node also stays while some name that lists its region has no node up in any of its listed regions (a name such as `eu,us` may move to `us` when `eu` is down, a name that lists only `eu` keeps its addresses). |

Every proxy needs its own `--aggregator-instance` name that stays the same across restarts. The
plugin follows a node by that name: a proxy that comes back under a new name waits out the
hold-down again, and two proxies with the same name overwrite each other.

A leaked proxy token cannot point your names at an address outside `networks`. It can still add
made-up nodes at any address inside them and report your real nodes as down. The removal limits
apply per 30 s tick, so they only slow this down: in the end all your traffic can go to addresses
the attacker picked inside `networks`. Keep `networks` as narrow as you can.

The secret `CLOUDFLARE_API_TOKEN` is sent only to `api.cloudflare.com`. Create a token scoped
to **one zone** with `Zone > DNS > Edit` (nothing else) and set it as the plugin's secret.

## What it does and does not do

- A name serves the published nodes of the first region in its list that still has a node not yet counted as down; when every listed region is down it serves the first listed region that has any published node (so a name that lists only `eu` keeps its down eu addresses, while `eu,us` moves to `us`). When none
  has, or the controller says it has not heard from every node yet (`warm: false`, for
  example right after a leader change), or a Cloudflare call fails, the records stay as they are.
- It changes only records that carry its comment (`managed by wayhouse dns-steering`). If a name
  already holds other `A`/`AAAA` records (of a family it manages), it changes nothing at that
  name and reports an error each tick until you delete them. Existing records are never adopted.
- It updates its own records when their TTL or proxied setting differ from the options (it
  publishes with proxying off).
- It manages the families the node network covers. An IPv4-only network never touches `AAAA`
  records, ours or not; if the last IPv6 node goes away, delete the `AAAA` records yourself.
- One tick makes at most 8 Cloudflare calls (one listing per name, then the changes that fit);
  the rest follows on the next tick. A failing name does not stop the others.
- Only nodes whose region appears in `names` are published. At most 64 nodes are published; a published node is remembered (region and addresses) in the
  plugin state until it is removed, so a node the controller has forgotten still counts, as down.
- **The records stay when you disable or uninstall the plugin.** Delete them in Cloudflare.
