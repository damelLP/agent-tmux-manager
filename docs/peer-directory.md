# Pair two seat directories (Linux)

Federation is **off by default**. Two opted-in daemons can exchange seat lists
and [diagnostic notes](peer-outbound.md), not remote commands or tasks. **Upgrade
both machines together:** v1 and v2 refuse each other's Hello, so the link stays
offline and notes wait. Clients still use the existing local Unix socket.

Each journal permanently records its peer's host and incarnation on the first
accepted v2 contact, even if the round never completes. It then saves the last
valid seat list from that peer. `held twice` in `atm agent list` and `atm me`
means the name occurs in both lists, even when a copy is down or the link is
cut. It names no machine, does not choose, pause or close either copy, and
changes no ordinary post routing. Raw local event readers and diagnostics can
name the peer.

## Opt in

The default build (including standard release builds) has no OpenSSL build or
loader dependency. To build the two binaries for the opt-in demo on Linux:

```sh
cargo build --locked --features peer-directory --bins
```

The opt-in build needs system OpenSSL development libraries at build time and
matching TLS libraries at runtime. Set `ATM_PEER_CONFIG` in each **daemon's**
startup environment to the absolute path of a separate TOML file. No change to
the normal ATM config is required. A daemon built without support logs that the
explicit setting was ignored and returns `unavailable` for `peer.seats`.
Example for host `alpha` (addresses and paths are illustrative):

```toml
host = "alpha"
peer_host = "beta"
bind = "100.90.88.1:45670"
peer = "100.90.88.2:45670"
certificate = "/absolute/path/alpha.pem"
private_key = "/absolute/path/alpha.key"
ca = "/absolute/path/pair-ca.pem"
peer_sha256 = "<64 hex digits of beta's DER leaf SHA-256 digest>"
```

On `beta`, swap the two slugs and endpoints, supply `beta`'s own leaf and key,
and pin `alpha`'s leaf. Both leaf certificates must chain to the configured
trusted CA and be valid for TLS client/server use as applicable. Use a distinct
leaf and key on each host; do not share private keys. Verify the other leaf's
pin through a trusted channel. `openssl x509 -in peer.pem -noout -fingerprint
-sha256` prints the fingerprint; remove the colon separators. Keep the config
and unencrypted PEM key readable only by the daemon's account. The loaded
configuration is not hot-reloaded: restart to change the configured addresses,
paths, or credentials.

The endpoints must be numeric tailnet IPs in the same address family, with
nonzero ports (`[address]:port` for IPv6). The local IP must already be assigned
to the up, point-to-point, no-ARP `tailscale0` interface; an address in the
range on a different device is refused. TCP sockets bind to the validated kernel
interface index (`SO_BINDTOIFINDEX`), not just the name. The daemon checks the
address and device before each round, during a pending exchange and before
publishing its result. Observed removal or replacement closes the old listener,
cancels pending work and marks cached remote seats offline. Peering retries on a
fresh valid observation, without restarting the local daemon.

This expects the standard Linux kernel-networking Tailscale interface and a
kernel that supports unprivileged binding by index. It does not support
userspace networking or another interface name. If binding fails, there is no
fallback; do not run the daemon as root to enable it. The OS administrator is
trusted to provision the actual tailnet device. The lexically smaller host
slug listens on its configured `bind` port; the other uses its own configured
IP and an ephemeral source port, and dials the listener's configured endpoint.

After the daemons are started with that environment, use the normal local
`ATM_SOCKET` and run:

```sh
atm peer seats
atm peer seats --format json
```

Text displays `host:project/name` with an online/offline status. JSON is the
result of the local `peer.seats {}` request: an array of `{host,name,online}`
objects. A remote row is online only when a round completed with the currently
installed list in the last four seconds. A newer install immediately ends an
older list's lease even if its round then fails. Cached names then show offline;
a restarted daemon shows no remote diagnostic rows until a round completes.
This status says nothing about the health of a seat's pane or harness.

Each list advertises at most 512 lifetime registrations (including down seats)
in one frame, in first-registration sequence order. A normally valid 513th
registration still succeeds locally and `atm peer seats` returns its capacity
error there. Once the larger list is sampled, neither machine completes a
round: last marks stay and diagnostic mail waits. A contradictory list from
the bound journal is refused without replacing the saved list, refreshing the
lease, or undoing earlier effects. Neither side exports transitive peer names,
panes, roles, or sessions.

Invalid configuration disables the directory, not the local server. See the
daemon log; for transient bind or exchange failures, enable
`RUST_LOG=atmd::peer_directory=debug` in the daemon's environment. Removing
`ATM_PEER_CONFIG` and restarting disables the link without unbinding the peer
or clearing the saved list or marks. A journal with no configured peer and
no prior peer facts is unchanged. Do not restore, re-pair, or downgrade a paired journal in
place. A structurally valid on-disk change to the list can go undetected,
produce a wrong mark and prevent installing the correct list. The wire digest
is recomputed from saved entries; it is not a checksum stored in the journal.

## Test boundary

After building the peer-enabled development binaries in a seal, run
`tests/run_peer_pair.sh target/debug`. Add `lifecycle` as the second argument to
check address removal and interface replacement. For binaries built **without**
the feature, run `tests/run_peer_pair.sh <default-bin-dir> default` to check local
startup, the unavailable diagnostic, and ELF linkage. These runners need Linux
with unprivileged user,
network, mount and PID namespaces, `/dev/net/tun`, iproute2, util-linux,
Python 3 and the OpenSSL CLI. The runner creates two private TUN networks,
disposable keys, independent journals and Unix sockets. Both `atmd` processes
run without capabilities. A private relay drops only the peer packets to test
staleness and reconnect. This exercises the real TLS, interface, Unix RPC and
CLI code paths without tailscaled, a live daemon, tmux or a second machine.
The lifecycle test covers changes visible to the periodic observation; it does
not exercise changes that disappear between observations. The tests do not
verify real tailnet ACLs, IPv6 connectivity, or deployment.
