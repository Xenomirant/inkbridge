# ADR-0017: The computer dials the tablet on the local network too

- Status: Accepted (2026-12-09), amended the same day after step 1's measurement; not implemented
- Date: 2026-12-09

## Context
On a USB cable the computer already opens the connection to the tablet (ADR-0002: tethering;
ADR-0014's cable links: `usbmuxd`): an outgoing connection, which no desktop firewall asks
about. Over Wi-Fi it is the other way round: the tablet dials the address in the QR code, so
the computer must accept an incoming connection.

On Windows that needs a firewall exception. At the first connection Windows asks, and allowing it
needs an administrator; on a domain network (offices, universities) policy can create a Block rule
without asking. Since the installer (ADR-0016) put the programs at new paths and added a background
host with no window, on 2026-12-09 the user's tablet could no longer connect over Wi-Fi on the
campus network until the rules were changed with admin rights. macOS's application firewall, when
on, asks the same question; Linux desktops mostly have none.

The product rule (CLAUDE.md): the default path needs no admin rights, drivers or system-wide
changes. The user decided (2026-12-09): keep the QR code for pairing; let the computer dial the
tablet on the local network as well; the firewall exception becomes an Advanced fallback.

## Decision
1. **Pairing is unchanged.** The QR code carries the computer's addresses, its certificate
   fingerprint and a one-time secret; every connection is mutual TLS with both certificates pinned
   (ADR-0003). Who opens the connection changes nothing about who is trusted.
2. **The tablet advertises, the computer browses, the computer dials.** While the tablet app is
   connecting or waiting for a computer (not otherwise), it:
   - listens for the computer, as it does on the USB tethering link: QUIC on its Wi-Fi address,
     accepting only the computer it is connecting to (pinned fingerprint), the same handshake;
   - advertises that listener with DNS-SD over multicast DNS, through the OS (Android `NsdManager`,
     Apple Bonjour with `NSBonjourServices`), service type `_inkbridge._udp`.
   The computer browses for that service through the OS's own DNS-SD service (Windows
   `DnsServiceBrowse`, Apple `dns_sd`, Avahi on Linux, with a small querier of our own only where
   none runs), whose mDNS traffic the OS already allows, and dials the tablets that are its own
   (point 3) with an outgoing QUIC connection. It also dials the addresses each paired tablet last
   reported (point 2a), since discovery doesn't cross routers. It is another link of the host's link loop (like
   `TetherLink`), so pacing, take-over and the session rules stay as they are.
2a. **Remembered addresses.** In every session the tablet tells the computer its current addresses
   (a new control message, protocol minor 8; Wi-Fi and Ethernet, not the cable's). The computer
   keeps them with the pairing and, while no session runs, dials each paired tablet's last
   addresses at the links' pace (a QUIC Initial every few seconds, answered only by the tablet's
   listener while its app is connecting). This is what works on routed networks (measured, below);
   discovery covers a tablet whose address changed on a flat network. A tablet whose address
   changed on a routed network, and the first Wi-Fi pairing there, can't be reached without a
   cable or the firewall exception: pairing over the USB cable teaches the computer the address.
3. **Nothing on the network names anyone.** The advertisement's instance name is random, and its
   TXT record holds a fresh random nonce and `HMAC-SHA256(K, nonce)` truncated to 8 bytes, renewed
   at every connection attempt. `K` is a key of this pairing that only the two devices hold: derived
   from the QR code's one-time secret with HKDF (`"inkbridge discovery v1"`), so both sides get it
   at pairing without a new message, and kept with the pairing on both sides. A tablet being paired
   uses the same derivation from the code it scanned, so the computer recognises it while pairing is
   open. To anyone else an advertisement is noise that changes every time: it says that an
   Inkbridge app is open on the network, not whose, nor which computer it belongs to.
4. **Pairings made before this** have no `K`: once connected (either way), the computer sends one
   in a new control message (protocol minor 8); older tablets ignore it and keep connecting as now.
5. **Both directions race.** The tablet still dials the QR code's addresses; whichever connection
   completes first is used, the other closed (as the cable and the network race today,
   ADR-0010). Where the firewall allows incoming connections nothing gets slower; where it doesn't,
   the computer's dial gets through.
6. **The firewall exception becomes Advanced.** The host detects when its own program is blocked
   (it can read the firewall rules without admin rights) and reports it as a problem whose fix says
   that discovery is used instead and that "Allow incoming connections" (asks for admin once) only
   helps on networks that block discovery. The install guide drops the firewall step.

## Security
- An attacker on the network learns that some device runs the Inkbridge app while it is connecting;
  not its name, not which computer it pairs with; advertisements can't be linked to each other.
- A forged advertisement (without `K`) is ignored; one replayed from a real tablet makes the
  computer dial the replayer's address, where pinned TLS fails: a wasted connection attempt, which
  someone on the network can cause today. The computer dials each recognised tablet at most once a
  second (the links' pacing).
- The tablet listens only while connecting, accepts only the pinned computer, and the computer no
  longer needs a port reachable from the network.
- `K` is as secret as the stored pairing (the app's private storage; the host's config folder,
  owner-only).
- A security review of the implementation precedes turning it on by default.

## Measured (2026-12-09, campus network, Windows 11, inbound rules blocking)
- Tablet (Wi-Fi, 10.200.64.0/18) to PC (Ethernet, 10.204.80.0/21): TCP to the host's port times
  out (the firewall).
- PC to tablet: UDP datagrams and a TCP connection get through, one routed hop, ~4 ms.
- The two are on different subnets, so mDNS (link-local, never forwarded) can't find the tablet
  there: discovery alone would not have fixed the case that prompted this ADR. Hence 2a.

## Consequences
- + Wi-Fi works with no firewall prompt, admin rights or system change, on Windows and macOS, on
  domain networks too.
- + The computer needs no listening port reachable from the network for the usual case.
- − On a routed network the first Wi-Fi pairing still needs the cable (or the Advanced firewall
  exception), and a tablet whose address changed is found only once it connects by cable again.
- − Networks that block multicast or keep devices apart (client isolation) still need the cable,
  as now.
- − More moving parts: DNS-SD on five OSes, a listener on the tablet over Wi-Fi, a stored key and a
  protocol message. Android needs a multicast lock while advertising; iPadOS asks for local-network
  access (it already does).
- − The tablet's Wi-Fi port is open while it connects: it accepts only the pinned computer.

## Order
1. (Done, see Measured; discovery to be checked on a flat network.) Check on this Windows PC that `DnsServiceBrowse` from a per-user process sees an advertised
   service with its TXT record, and that an outgoing QUIC dial to the tablet's Wi-Fi address gets
   through with the inbound rules blocking.
2. The address report and the computer dialling remembered addresses (protocol minor 8), with
   tests; checked on this network first, since it is what works here.
3. The key (derivation, storage both sides, the control message), the tag, with tests.
4. Android: listener on Wi-Fi and `NsdManager` advertisement; the host's browse link on Windows.
   Checked with the TB331FC on the campus network with the firewall blocking.
5. The iPad (Bonjour) and the macOS and Linux hosts.
6. Security review; the problem report and Advanced "Allow incoming connections"; docs.
