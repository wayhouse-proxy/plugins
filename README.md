# wayhouse plugins

Plugins for [wayhouse](https://github.com/wayhouse-proxy/wayhouse): WASM modules that react to a trigger (a timer, a webhook, a controller event or an ACME DNS challenge) and act only through capabilities an operator approved. Not to be confused with [sniffers](https://github.com/wayhouse-proxy/sniffers), which run on the proxy data path.

Plugins from this repository are third-party code: install and run them at your own risk. The sandbox and the approved capabilities are the hard wall.

## Plugins

| Plugin | What it is | Capabilities |
| ------ | ---------- | ------------ |
| [`selftest`](plugins/selftest) | Test plugin: counts its ticks in `state` and logs each one. Install it to prove the plugin pipeline works. | `on_timer` (10 s), `log`, `state` (1 KiB) |
| [`acme-dns-cloudflare`](plugins/acme-dns-cloudflare) | DNS-provider plugin for the controller's ACME runner: sets and removes the `_acme-challenge` TXT record in Cloudflare DNS. | `on_acme_dns` (and an unused `on_timer`, 1 week), `http` (`api.cloudflare.com`), secret `CLOUDFLARE_API_TOKEN` |
| [`pelican`](plugins/pelican) | Routes hostnames, and entry ports for games without a hostname, to the game servers of a Pelican panel: lists servers every minute and publishes `hostname -> node ip:port` routes and port routes, so one entry node serves them all. Install options set the panel host, hostnames, node network and entry ports (see its README). | `on_timer` (60 s), `on_webhook` (optional hint), `log`, `http` (panel host option), secret `PELICAN_TOKEN`, `routes`, `port_routes` |
| [`dns-steering`](plugins/dns-steering) | Keeps Cloudflare A/AAAA records for a region name (such as `eu.play.example.org`) pointing at the proxy nodes that are up in that region: reads the fleet from the controller, holds a returning node down for a while, removes a down node only after two ticks and never more than half the set at once, and changes nothing while the controller has not heard the whole fleet yet. Install options set the zone, names with their regions and the node network. | `on_timer` (30 s), `log`, `state` (16 KiB), `http` (`api.cloudflare.com`), secret `CLOUDFLARE_API_TOKEN`, `fleet_nodes` (node network option) |

These modules are built against plugin ABI 0.4 (the revision pinned in `Cargo.toml`). The host requires an exact `major.minor` match while the major is 0, so an older host refuses them at upload; see "Plugin ABI" in the wayhouse upgrade guide (`docs/migrating.md` in wayhouse).

## Building

Needs the Rust toolchain from `rust-toolchain.toml` and the `wasm32-unknown-unknown` target.

```sh
cargo test --workspace
cargo build --release --target wasm32-unknown-unknown --workspace
```

The modules land in `target/wasm32-unknown-unknown/release/<name>.wasm`.

## Checking a plugin against the host

`wayhouse-plugin-check` loads a module the way the controller would, calls `init` and `on_timer` once, and exits 1 on any problem. CI runs it on every built plugin. Locally (the revision is the one `Cargo.toml` pins):

```sh
cargo install --locked --git https://github.com/wayhouse-proxy/wayhouse --rev <rev> wayhouse-plugin-host --bin wayhouse-plugin-check
wayhouse-plugin-check target/wasm32-unknown-unknown/release/selftest.wasm
```

## Installing `selftest` on a controller

Start a standalone controller with `--plugins`, then (admin bearer token; see `docs/plugins.md` in wayhouse):

```sh
sha=$(curl -s -H "Authorization: Bearer $TOKEN" --data-binary @target/wasm32-unknown-unknown/release/selftest.wasm http://localhost:PORT/plugins/modules | jq -r .sha256)
curl -s -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d "{\"name\":\"selftest\",\"sha256\":\"$sha\",\"approved\":{\"triggers\":{\"on_timer\":true},\"tick_interval_secs\":10,\"log\":true,\"state\":{\"max_bytes\":1024}},\"enabled\":true}" \
  http://localhost:PORT/plugins
```

Or upload it on the Plugins page of the web UI. After about 10 seconds `GET /plugins/{id}/status` shows `ticks` rising and `selftest tick N` log lines; the counter lives in the plugin's state and keeps counting across controller restarts.

## Installing `acme-dns-cloudflare`

Create a Cloudflare API token with `Zone:Read` and `DNS:Edit` on the zones your sites use. Start the controller with `--plugins`, `--acme` and a plugin secret key file (see `docs/plugins.md` and `docs/acme.md` in wayhouse). Upload the module, install it with the approved capabilities below, then set the secret slot:

```sh
sha=$(curl -s -H "Authorization: Bearer $TOKEN" --data-binary @target/wasm32-unknown-unknown/release/acme_dns_cloudflare.wasm http://localhost:PORT/plugins/modules | jq -r .sha256)
curl -s -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d "{\"name\":\"acme-dns-cloudflare\",\"sha256\":\"$sha\",\"approved\":$(cat plugins/acme-dns-cloudflare/caps.json),\"enabled\":true}" \
  http://localhost:PORT/plugins
curl -s -X PUT -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"value":"<cloudflare token>"}' http://localhost:PORT/plugins/<id>/secrets/CLOUDFLARE_API_TOKEN
```

Then give an ACME site `"dns_plugin": "<id>"`. The plugin finds the zone by trying the host and its parent names (at most five), adds the TXT record with a 60 s TTL, and removes only the record with the challenge value. It makes no other request than to `api.cloudflare.com`.

## Layout

One crate per plugin under `plugins/<name>/`, built as `cdylib`, depending on `wayhouse-plugin-abi` (pinned by git revision in the workspace `Cargo.toml`). The capability declaration is a `caps.json` next to the crate, embedded as the `wayhouse.plugin-caps` section. A plugin with operator-supplied values (Pelican) adds a `manifest.json` (options and capability bindings, section `wayhouse.plugin-manifest`) and a `check-config.json` that CI checks it with. Every plugin also has a `catalog.toml` (`categories` from [`categories.toml`](categories.toml), optional `tags`) that the registry lists; it is not embedded, so it never changes the module.

## Code of conduct

Participation is covered by the [Code of Conduct](CODE_OF_CONDUCT.md). Report problems privately through a GitHub security advisory on this repository.

## Registry and releases

`index.json` is the plugin registry wayhouse reads (`kind: "plugin"`). The **Release** workflow (run from the Actions tab on `main`) publishes a `<name>-v<version>` GitHub release for every plugin that has none yet, signs the module with ML-DSA-65 when the `SIGNING_KEY` secret of the `release` environment exists, and checks the signature against the key committed in `.github/signing-key.pub` (the one wayhouse pins) before the release is created (the same key as the sniffers repository; the signed claim names the plugin, version, ABI and sha256, see `scripts/registry.py claim`), and refreshes `index.json` with `scripts/registry.py`. Published versions are immutable: bump the version in the plugin's `Cargo.toml` to ship a change. `selftest` is never published.
