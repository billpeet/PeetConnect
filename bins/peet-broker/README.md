# peet-broker

Lets a PeetConnect viewer reach a host that is not on its tailnet. One Linux process serves
two things, which a reverse proxy puts behind one HTTPS name:

- **Relay** (port 3340): an [iroh relay](https://docs.rs/iroh-relay). Devices hold a connection
  to it, use it to find each other and punch through NAT, and fall back to it when they cannot
  connect directly. It admits registered devices only. It forwards packets it cannot read:
  viewer and host run TLS end to end, authenticated by their device keys.
- **Directory** (port 3341, `/v1`): devices register with an enrolment token; hosts get a
  nine-digit ID (`123 456 789`) and heartbeat; viewers look a host up by ID to get its key.
  Every request is signed with the device key. The API is documented in
  [`crates/peet-broker-api`](../../crates/peet-broker-api/src/lib.rs).

State is one SQLite file, `/data/broker.db` in the container.

## Running it

```sh
docker build -f bins/peet-broker/Dockerfile -t peet-broker:local .   # from the repo root
docker compose -f bins/peet-broker/deploy/docker-compose.yml up -d
```

The compose file is the futura deployment: Dokploy's Traefik terminates TLS for
`peetconnect.biap.cc` and sends `/v1` to 3341 and everything else to 3340. Any reverse proxy
that can route by path and pass WebSocket upgrades will do. PeetConnect clients do not run
iroh's captive-portal probe, so plain HTTP can redirect to HTTPS.

## Enrolling a host

Create a token (see Administration) and give it to whoever sets up the device. The installer
asks for the broker URL and token; by hand, `peet-host --set-broker <url> --broker-token <token>`
writes them into the host's `host.toml`:

```toml
[broker]
url = "https://peetconnect.biap.cc"
token = "pbt_..."
```

The host registers at startup, gets its ID (the tray shows it, with a Copy item) and
heartbeats every 30 seconds. Once the broker knows a host, the token is only needed again if
the device is removed. A removed host that still has a valid token enrols again by itself, with
a new ID, so to keep a host out, revoke its token as well.

Settings, as flags or environment variables:

| Flag | Variable | Default |
|---|---|---|
| `--db` | `PEET_BROKER_DB` | `/data/broker.db` |
| `--relay-bind` | `PEET_BROKER_RELAY_BIND` | `0.0.0.0:3340` |
| `--api-bind` | `PEET_BROKER_API_BIND` | `0.0.0.0:3341` |

`RUST_LOG` sets logging (default `info,iroh_relay::server::http_server=error`; iroh-relay
otherwise warns on every connection attempt from a device that is not registered).

## Administration

The admin commands work on the database directly and can run beside the server:

```sh
docker exec peet-broker peet-broker token create --label "office PCs"   # prints the token once
docker exec peet-broker peet-broker token list
docker exec peet-broker peet-broker token revoke 3        # enrols nobody new; devices stay
docker exec peet-broker peet-broker device list
docker exec peet-broker peet-broker device remove "123 456 789"   # or a key prefix
```

A removed device is dropped from the relay within 10 seconds and has to enrol again with a
token.

## Checking it

```sh
curl https://peetconnect.biap.cc/v1/health
cargo run -p peet-transport --example relay_probe -- https://peetconnect.biap.cc <key-file>
cargo run -p peet-broker-api --example sign -- <key-file> GET /v1/hosts/123456789
```

`relay_probe` reports whether a device key gets onto the relay (only registered keys do).
`sign` prints the three signature headers for a request, for use with curl.
