# Connecting the agent to NervesHub

The agent opens one WebSocket to NervesHub and keeps it open. Everything else —
update assignments, progress, support scripts, extensions — runs over that
connection. This guide covers getting it established and diagnosing it when it
does not.

## The `[server]` block

```toml
[server]
host = "devices.nervescloud.com"   # host only: no scheme, no path
port = 443
path = "/device-socket"
tls = true
# ca_certificate = "/etc/ssl/certs/internal-ca.pem"   # default: system trust store
heartbeat_interval_secs = 30
reconnect_backoff_secs = [1, 2, 5, 10, 30, 60]
```

`port`, `path` and `tls` shown above are the defaults, so a NervesCloud config
only needs `host`.

`reconnect_backoff_secs` is walked in order and then repeats the last value, so
the list above retries after 1, 2, 5, 10, 30, 60, 60, 60… seconds. The agent
reconnects forever; there is no give-up.

`heartbeat_interval_secs` must stay below the server's socket timeout, or the
server closes a connection the device believes is fine.

## NervesCloud

```toml
[server]
host = "devices.nervescloud.com"
```

That is the whole of it. Port 443, TLS against the system trust store, and
`/device-socket`.

## Your own NervesHub

A NervesHub deployment exposes two endpoints, and which one you point at
decides how the device authenticates.

| | |
| --- | --- |
| **the web endpoint** | Serves the UI, accepts shared secrets, and generates the firmware download URLs. One address for both the socket and the download. |
| **the device endpoint** | The mutual-TLS one, on `web_port + 1`. It also accepts shared secrets, but in a default deployment it serves a certificate your device has no reason to trust. |

While the credential is an HMAC shared secret, the web endpoint is the simpler
target: one host and port to get right, and no certificate to work around.
Client certificates are the reason the device endpoint exists, and the agent
does not implement them yet.

`DeviceSocket` is mounted at `/device-socket` on both. On the web endpoint,
`/socket` is the **user** socket — pointing a device there gets a WebSocket that
authenticates nothing and speaks a different protocol, rather than an error
saying so.

Behind a reverse proxy, the proxy has to forward the `Upgrade` and `Connection`
headers, and it must not strip the `x-nh-*` request headers the agent sends on
the handshake.

## Identity

A shared secret authenticates the product. The device identifier says which
device is presenting it, and is configured alongside:

```toml
[identity]
product_key = "nhp_..."
product_secret = "..."
identifier = { file = "/sys/firmware/devicetree/base/serial-number" }
# identifier = { command = "/usr/bin/read-serial" }
# identifier = { literal = "bench-01" }        # never in a shipped image
```

Create the key and secret under **Product → Settings → Shared Secrets**.

Resolution happens once at startup, and a failure is fatal — a device that
connected under a fallback identifier would be a second device in the fleet that
nobody meant to create. NervesHub registers an identifier it has not seen
before, which is what makes one image work for a whole fleet, and is also why a
wrong identifier fails silently rather than loudly.

On real hardware the identifier has to survive an update, which overwrites the
whole rootfs slot. Read it from the hardware, or keep it on a data partition.
[deploying.md](deploying.md) covers this.

### Client certificates

Not implemented. The config shape is written down in
[`examples/agent.toml`](../examples/agent.toml), and the agent refuses a config
containing it rather than starting and failing at the first connection.

## TLS

TLS is [rustls](https://github.com/rustls/rustls), not the system OpenSSL. There
is nothing to install on the device, no version to keep in step with the image,
and nothing to find when cross-compiling. It is the main reason the binary links
nothing but libc.

Certificates are verified against the system trust store. For an internal CA,
point `ca_certificate` at the PEM root:

```toml
ca_certificate = "/etc/ssl/certs/internal-ca.pem"
```

There is also `danger_accept_invalid_certs`, which accepts any certificate at
all. It is named to be uncomfortable to type and is logged loudly at startup,
because it turns TLS into obfuscation: anything on the path can present its own
certificate and read the shared secret straight out of the handshake headers.
For a NervesHub running on a laptop, and for nothing else.

RAUC does its own transfer, so `danger_accept_invalid_certs` does not reach it.
A self-signed NervesHub needs the equivalent told to RAUC separately, which is
deliberate — giving up both should take two deliberate acts.

## How the handshake authenticates

The agent sends four headers on the WebSocket upgrade:

```
x-nh-alg         NH1-HMAC-SHA256-<iterations>-<key length>
x-nh-key         the product key
x-nh-time        seconds since the epoch
x-nh-signature   a Plug.Crypto token over {identifier, signed_at_ms, max_age}
```

The signing key is derived from the product secret with PBKDF2, salted with the
other three headers — so changing `x-nh-time` in flight changes the salt, and
the signature stops deriving.

**The signature carries a timestamp, and the server rejects one more than 90
seconds old.** A device whose clock has drifted fails in a way that looks
exactly like a bad secret. Run SNTP before the agent, or expect to lose an
afternoon to it.

## When it will not connect

Run with frame-level logging:

```bash
RUST_LOG=nerves_hub_link_agent=debug ./nerves-hub-link-agent --config agent.toml
```

That logs the URL it dials and every frame in both directions.

| | |
| --- | --- |
| `401 Unauthorized` | Right path, credential rejected. Check the key and secret — then **check the clock**, which is the same failure and much more common. |
| `403 Forbidden` | You are on `/socket`. On the web endpoint that is the *user* socket; the device socket is `/device-socket`. |
| connection refused | Wrong port, or the server is not running. |
| TLS handshake failure | A certificate the system trust store does not verify. Use `ca_certificate` for an internal CA. |
| connects, then closes immediately | Usually a proxy that dropped the `Upgrade` header, or a `heartbeat_interval_secs` above the server's socket timeout. |
| connects, but no device in the UI | It connected under an identifier you did not expect. Check what `identity.identifier` resolved to — the agent logs it at startup. |

## Firmware downloads

The download URL comes from NervesHub, not from the agent's config, which means
it has to be reachable from wherever the device is. A self-hosted deployment
that generates URLs pointing at `localhost` hands the device an address that is
correct for the server and useless for the device.

For fwup, the agent hashes the archive as it streams it into fwup and withholds
the end of it until the SHA-256 matches the checksum NervesHub sent. That stops
a wrong archive, not one laid out to get past it, so `public_key` is required as
well, and an agent with no key refuses every update. NervesHub checked the
signature at upload, which says nothing about the bytes that arrived here, so
before fwup installs anything it checks the signature against the key, and the
agent checks that the signed uuid is the release NervesHub sent.

### When a download stalls

The download is its own HTTP connection, separate from the socket, and it has
two timeouts:

```toml
[http]
connect_timeout_secs = 30
stall_timeout_secs = 60
```

`stall_timeout_secs` is how long the server may send nothing at all: no
response to the request, or no more of the body. It is not a limit on the
whole download. A large image over a slow link takes as long as it takes, and
only silence counts against it. The case it exists for is a connection that
dies without a reset (a NAT that forgot it, a cellular link that dropped, a
proxy that wedged), where nothing arrives and nothing errors. Without a limit,
the install waits on it forever, and since the agent installs one update at a
time, it refuses every update after that one until it restarts.

When the limit runs out, the install fails and the agent reports `failed` to
NervesHub, with a reason that says how far it got:

```
download: stalled after 41943040 bytes: nothing from storage.example.com in 60s
```

or `download: stalled: no response from storage.example.com in 60s` if the
server never answered the request. The host is where the download was actually
coming from, after any redirect, so it is often object storage rather than
NervesHub. The agent then takes the next update NervesHub sends. The download
does not resume: the next attempt starts from the beginning.

`connect_timeout_secs` is how long the TCP connection may take to open. When a
name resolves to several addresses, they share it. Both defaults match
`nerves_hub_link`'s.

These cover fwup and the sandbox, which download through the agent, and the geo
lookup. RAUC does its own transfer, so they do not reach it.
## Reconnecting during an update

An install keeps going when the socket drops. The agent reconnects on its usual
backoff while the install runs, and sends the progress and the result over
whichever connection is up by then.

An install can finish before any connection is back. The agent settles it
anyway: applications hear `update_installed` or `update_failed`, `mark_valid`
works again, and the reboot the update needs follows `reboot.policy`, without
the `rebooting` message. NervesHub misses the progress it would have seen and
is told `completed` or `failed` just after the next join. A reboot before then
leaves that report unsent, and NervesHub learns how the install went from the
firmware the device joins with.

While an install is running, every join of the `device` topic carries
`currently_downloading_uuid`: the UUID of the firmware being installed, from
the update's `firmware_meta`. NervesHub treats a join without it as a device
that isn't updating, and abandons the update it had open: it records the update
as abandoned, counts it as a failure against the device, and loses track of the
install still running. Once NervesHub has been told the install succeeded or
failed, joins leave the key out again, so the join just before that report
still carries it. This matches what `nerves_hub_link` and the ESP32 agent send.

The firmware download is its own HTTP connection, so a NervesHub restart
doesn't interrupt it. A network outage can, and an interrupted download starts
again from the beginning next time (see "Not implemented yet" in the README).

### Naming the update

NervesHub sends each update with an `update_id`, the ID of that attempt at the
update. The agent sends it back:

- in every report about the update: `update_progress`, and the `started`,
  `completed`, `failed`, `ignored` and `rescheduled` status updates;
- as `current_update_id` on every join of the `device` topic while the device
  is still working on the update. That runs from applying it until the device
  reboots into it, so it goes on after the install, through a reboot the
  application defers (`reboot.policy` of `ask` or `never`). An install that
  fails is named until NervesHub has been told it failed.

NervesHub applies a report that names an update to that update, and ignores it
if the update is no longer the one in progress, so a late report can't land on
a newer update. On join it keeps the named update open and abandons any other.
Without `current_update_id`, a reconnect between the install and the reboot
would have NervesHub abandon an update that worked and count it as a failure.

The deferred reboot can outlast the agent: systemd restarts it after a crash,
or someone restarts the service. So the agent writes the update's ID to
`reboot.state_file` once the install completes, together with the kernel's boot
ID, and a restarted agent reads it back and goes on naming the update. In any
other boot the file is stale and the agent removes it. Starting another install
removes it too, so an install that fails leaves nothing to name. Off Linux there
is no boot ID to compare, so nothing is kept.

`currently_downloading_uuid` still goes on joins during an install, for
NervesHubs that only read that. A NervesHub that sends no `update_id` gets
neither the key in reports nor `current_update_id` on join: the agent leaves
them out rather than sending `null` or `""`.
