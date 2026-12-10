# ADR-0017: The computer dials the tablet on the local network too

- Status: Accepted (2026-12-09), amended the same day after step 1's measurement and the user's
  decision on the first pairing (2b); remembered addresses and the tablet code implemented
  (2026-12-09), discovery to do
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
2a. **Remembered addresses.** In every session the tablet tells the computer where it listens
   while connecting (`Addresses`, protocol 0.8: its local-network IPv4 addresses with port 27841,
   not the cable's, tunnels' or mobile data's; at most four). The computer keeps them with the
   pairing (`tablet-addresses.txt` beside `paired-devices.txt`, dropped with the pairing) and dials
   each paired tablet not in session there (`NetworkLink`), each address at most every 3 s
   (`BUSY_REDIAL`), answered only by the tablet's listener while its app connects. This is what
   works on routed networks (measured, below); discovery covers a tablet whose address changed on
   a flat network.
2b. **The tablet code (decided by the user, 2026-12-09: Wi-Fi must work as a first connection,
   not only the cable).** For the first pairing on a routed network, and a tablet whose address
   changed there, the computer has no address to dial. When a connection the user asked for (a
   tap, a scanned code) gets no answer for 3 s, the tablet shows its address as a short code,
   8 characters of Crockford base32 (`K7Q4-MZP2`: the IPv4 address and a CRC-8; 12 characters with
   a port when 27841 was taken), and waits up to 3 minutes. Its user types the code on the
   computer (the app's pairing window, `inkbridge-host --tablet-code`, the control request
   `tablet-code`), which dials the tablet: while pairing is open it accepts any tablet certificate
   there, and the session layer admits the tablet by the pairing secret exactly as when the tablet
   connects in; otherwise only a paired tablet. The code grants nothing: a wrong or invented one
   reaches nobody who knows the computer's pinned certificate and the QR code's secret. Bluetooth
   as an automatic side channel was considered: many desktops have none (this PC hasn't).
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
   (Changed 2026-12-09, when implemented: not a problem, which would show on every Windows PC
   that declined the firewall prompt although the computer dials the tablet. The pairing screens,
   `--pair` and its JSON (`incoming_blocked`) say instead that the tablet shows a code to type if
   it can't connect. `ib_host::firewall`, Windows only so far.)

## Security
- An attacker on the network learns that some device runs the Inkbridge app while it is connecting;
  not its name, not which computer it pairs with; advertisements can't be linked to each other.
- A forged advertisement (without `K`) is ignored; one replayed from a real tablet makes the
  computer dial the replayer's address, where pinned TLS fails: a wasted connection attempt, which
  someone on the network can cause today. The computer dials each address at most every 3 s.
- The tablet code is only an address, typed by the computer's own user while pairing is open:
  the tablet still pins the computer's certificate, and the computer admits the tablet only with
  the QR code's one-time secret. Someone who types a stranger's code reaches a tablet that refuses
  their certificate.
- Remembered addresses come from a paired tablet, already trusted to inject input; the computer
  keeps at most four, from the first report of a session only. Remembered addresses and typed codes
  pass one rule (`ib_protocol::tablet_code::dialable`): IPv4 (also written IPv4-mapped), not this
  machine, a broadcast, multicast, link-local or documentation address, and a port from 1024. So
  neither a paired tablet nor a crafted code makes the computer dial its own services, a group, or
  a well-known port. Public addresses stay allowed: campus networks give them on the local network.
- The tablet listens only while connecting, on the local network's addresses (not mobile data or a
  VPN), and accepts only the pinned computer. Anyone on the network can start a handshake: up to 4
  run side by side and a failed one is skipped, so a stranger can't end the wait (or the code's
  180 s); at most 16 more wait, in 256 KB. Once the computer is in, the listener takes nothing more.
  The computer no longer needs a port reachable from the network.
- Known limit: while the tablet listens, anyone who connects to it sees its certificate (TLS 1.3
  sends the server's before it checks the client's), so the tablet can be recognised across
  networks during those seconds. It grants nothing, and it can't be avoided while the computer
  recognises the tablet by that certificate. Advertisements (step 3) don't carry it.
- `K` is as secret as the stored pairing: the app's private storage; on the host, the pairing and
  address files are owner-only (0600, the folder 0700 when the host makes it) on macOS and Linux,
  and in the user's own profile on Windows.
- A security review of the implementation (2026-12-09) found the points above that weren't so yet:
  a stranger's handshake ended the tablet's wait, the tablet listened on every interface and kept
  listening through the session, IPv4-mapped addresses passed the address check, codes weren't
  checked at all, a tablet could rewrite its addresses without limit, and the files took the
  default permissions. All fixed with tests; step 3 gets its own review.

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
- − On a routed network the first Wi-Fi pairing, and a tablet whose address changed there, need
  the tablet code typed once on the computer (or the cable).
- − While no tablet connects, the computer sends a QUIC Initial to each remembered address every
  3 s; an address the network gave to another device meanwhile gets those packets.
- − Networks that block multicast or keep devices apart (client isolation) still need the cable,
  as now.
- − More moving parts: DNS-SD on five OSes, a listener on the tablet over Wi-Fi, a stored key and a
  protocol message. Android needs a multicast lock while advertising; iPadOS asks for local-network
  access (it already does).
- − The tablet's Wi-Fi port is open while it connects: it accepts only the pinned computer.

## Order
1. (Done, see Measured; discovery still to check on a flat network.) Check on this Windows PC
   that `DnsServiceBrowse` from a per-user process sees an advertised service with its TXT record,
   and that an outgoing QUIC dial to the tablet's Wi-Fi address gets through with the inbound rules
   blocking.
2. (Done 2026-12-09.) The address report and the computer dialling remembered addresses (protocol
   0.8), the tablet code on both tablet apps, the computer's three ways to type it, with tests;
   checked with the TB331FC on the campus network with the firewall blocking.
3. The key (derivation, storage both sides, the control message), the tag, with tests.
4. Android: listener on Wi-Fi and `NsdManager` advertisement; the host's browse link on Windows.
   Checked with the TB331FC on the campus network with the firewall blocking.
5. The iPad (Bonjour) and the macOS and Linux hosts.
6. Security review; the problem report and Advanced "Allow incoming connections"; docs.
