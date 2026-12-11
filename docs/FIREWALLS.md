# Host firewalls and inbound OVVC ports

A listening socket is not proof that another machine can reach it. The daemon
binds the port and the outbound side of a connection works regardless of the
peer's inbound rules, so a LAN test can reach `hello accepted` and then stall
because the other host's firewall drops the inbound TCP connection. The symptom
looks like a protocol bug but the fix is a host firewall rule.

OVVC therefore inspects the local firewall and prints the exact command a person
can run. It **never** runs that command, never asks for root and never changes a
rule. Detecting the state is read-only.

## Why the program cannot open the port itself

Opening a firewall permanently changes the host's security posture. It needs
root, it is a decision for the machine's owner, and a wrong rule can expose more
than the one port. A silent `sudo` from a chat client is not acceptable, and on
many systems `sudo` needs an interactive terminal anyway. The program's job is
to name the blocked port and the one command that fixes it. The owner runs it.

## Detection matrix

Detection order is ufw, firewalld, nftables, then iptables. The check reads the
files a normal user can read.

| Backend | Read as non-root | Needs root for the live state | What the check uses |
| --- | --- | --- | --- |
| ufw | `/etc/ufw/ufw.conf`, `/etc/ufw/user.rules`, `/etc/default/ufw` | `ufw status` if the rule files are not present | `ENABLED`, `DEFAULT_INPUT_POLICY`, `-A ... -p tcp --dport N -j ACCEPT` |
| firewalld | `/etc/firewalld/firewalld.conf`, `/etc/firewalld/zones/<zone>.xml` | the running daemon's `firewall-cmd --list-ports` | `DefaultZone`, `<port port="N" protocol="tcp"/>` |
| nftables | `/etc/nftables.conf` | `nft list ruleset` when the ruleset is loaded from somewhere else | `tcp dport N accept`, `policy drop` |
| iptables | `/etc/iptables/rules.v4`, `/etc/sysconfig/iptables`, `/etc/iptables.conf` | `iptables -S` when persisted rules are absent | `-A INPUT -p tcp --dport N -j ACCEPT`, `:INPUT DROP` |

A backend that is active but whose live rules cannot be read is reported as
`Unknown`, never as `Allowed`. When one of the high-level managers (ufw or
firewalld) is active it owns the underlying netfilter rules, so the low-level
nftables/iptables files are not treated as independent evidence.

When no backend is found the verdict is `Allowed` and the summary line is
`firewall: none detected`.

## The commands

One line per active backend. Run it yourself, once, and remove it after the
test if the machine should not keep the port open.

```sh
# ufw
sudo ufw allow 41000/tcp
# rollback
sudo ufw delete allow 41000/tcp

# firewalld
sudo firewall-cmd --add-port=41000/tcp
# make it survive a restart
sudo firewall-cmd --permanent --add-port=41000/tcp
sudo firewall-cmd --reload

# nftables
sudo nft add rule inet filter input tcp dport 41000 accept
# persisted rules live in /etc/nftables.conf; edit it and reload with:
sudo systemctl reload nftables

# iptables
sudo iptables -I INPUT -p tcp --dport 41000 -j ACCEPT
# persist with your distro's mechanism (iptables-save/netfilter-persistent)
```

Allow **TCP** on the port the node listens on. Voice and video use their own
UDP/media paths and are not covered by this TCP rule.

## Loopback is not the LAN

The host firewall is a filter on interfaces, not on the program. A connection to
`127.0.0.1` (or `::1`) is accepted by the loopback interface before most INPUT
rules see it, and many firewalls have an explicit `allow in on lo` rule. A
loopback test therefore proves the daemon and the protocol work, but it says
nothing about whether a second machine can dial in.

A LAN test dials the interface address (for example `192.168.1.x` or the
Tailscale address) and is subject to the INPUT rules on the receiving host. The
firewall check asks about exactly that: inbound TCP on the interface the daemon
will listen on. Check the receiving machine, not the dialing one.

## Checking from the CLI

```sh
# the configured listen port, or 41000 when none is concrete
ovvc firewall check

# a specific port
ovvc firewall check --port 41000

# stable machine-readable report
ovvc firewall check --port 41000 --json
```

The command prints the stable summary line (`firewall: ufw active, port 41000
blocked` or `firewall: none detected`), each backend's state, and the allow
commands. Exit status is `0` for `Allowed` and `Unknown`, `1` for `Blocked`.

`ovvc doctor` carries the same line as its `firewall` check. The daemon logs one
warning when it starts a node on a concrete listen port and the verdict is
`Blocked` or `Unknown`, including the command. It does not block startup: the
warning is information for the person who just tried to connect.

## What remains unknown without root

- The live ufw rules when `/etc/ufw/user.rules` is unreadable or absent.
- The running firewalld zone when only the daemon knows the active configuration.
- The loaded nftables ruleset when it was not loaded from `/etc/nftables.conf`.
- The running iptables rules when nothing was persisted to `/etc/iptables`.
- Whether an active manager is currently running versus installed but stopped.

In those cases the report says `Unknown` and names the reason. It does not guess
`Allowed`, because guessing wrong is how the original LAN test stalled silently.
