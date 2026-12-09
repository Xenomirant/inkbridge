# ADR-0015: Video encoder backends by capability, and choosing the GPU

- Status: Accepted; steps 1–2 implemented (2026-12-09), step 3 to do
- Date: 2026-12-09

## Context
ADR-0005 put each OS's native encoder behind `VideoEncoder`. Which encoder a session gets is decided
in `ib-host`'s `make_encoder` by a `cfg` match on where the captured frame lives (a GPU texture or
CPU memory): Media Foundation for Windows textures, VideoToolbox for macOS ones, VA-API and then
openh264 for CPU frames on Linux. Within a backend the choice is already by capability (Media
Foundation tries every hardware encoder, the capture adapter's vendor first; VA-API scans the render
nodes for one that encodes H.264).

That shape doesn't hold more backends or a user's choice:
- New backends (NVENC on Linux, whose GPUs VA-API can't use; V4L2 memory-to-memory encoders on ARM
  boards; HEVC and AV1 later) would each add another special case to the match.
- The device is implicit. On a laptop with an Intel and an NVIDIA GPU, NVIDIA's encoder works only
  when capture runs on the NVIDIA adapter, and is then about twice as fast (4.7 ms versus
  10.5–12 ms per 2560×1600 frame, measured by a contributor in PR #3), at about 17–18 W more power.
  There is nowhere to say "use that GPU".
- What the host reports (`HostProblem`, logs) about encoders is assembled per backend.

The user decided (2026-12-09): hardware encoding stays the default, and an Advanced option lets the
user choose the GPU. HEVC and AV1 are wanted later, not now.

## Decision
1. **`EncoderBackend` in `ib-encode`**, one per API (Media Foundation, VideoToolbox, VA-API, later
   NVENC and V4L2, and openh264), each saying:
   - its name, and the codecs it can produce (H.264 now);
   - which frames it takes as they are (`InputFormat`: the OS's GPU frame — a D3D11 texture, an
     IOSurface — or CPU BGRA; a DMA-BUF later), so the host knows whether a frame can go in without
     a copy;
   - the **devices** it can encode on (`EncodeDevice`: a stable id, a name, the vendor, hardware or
     software), probed cheaply and cached;
   - `open(device, config, first frame) -> Box<dyn VideoEncoder>`.
   `VideoEncoder` stays as it is (ADR-0005's latency contract).
2. **One ordered list per OS** (`ib_encode::backends()`), built with `cfg` in one place. The host's
   choice becomes data, not code: for a frame, try the user's chosen device first (if set and
   present), then the hardware devices of the backends that take this frame without a copy (the
   capture adapter's first), then those that need a copy, then software. A failure moves to the
   next candidate and is noted as it is now (skipped encoders, `HostProblem` for software). The
   rule is a pure function over the candidates (`ib_encode::candidates`), tested with fake
   backends. Until frames can be copied between GPUs, a GPU frame goes only to its own device.
   A hardware backend on CPU frames that keeps failing mid-stream is given up for the process and
   the next one takes the same frames (as VA-API did before); a GPU backend that keeps failing
   still moves capture to the CPU and the software encoder.
3. **Choosing the GPU (Advanced):** the host lists the encode devices (`inkbridge-host
   --list-encoders`; the desktop app's Advanced section, kept in its `settings.json`) and takes a
   choice (`--encoder ID`, `auto` by default). Where the choice needs capture on the same adapter
   for a zero-copy path (Windows), capture follows it: `WindowsScreenSource::on_adapter` makes the
   D3D11 device on that adapter (our own start of the `windows-capture` thread, which otherwise
   always uses the default adapter), and Windows copies the picture there if the display is on
   another GPU. A chosen CPU encoder gets CPU frames from the start. `auto` keeps today's
   behaviour: hardware, the capture adapter's GPU first.
   Device ids are stable across reboots: `pci-<vendor>-<device>` for GPUs, `cpu`, and VA-API's
   render node. DXGI lists an indirect display (the virtual display driver) as one more adapter
   that looks exactly like its render GPU; it is taken as that GPU (so two identical cards would
   show as one).
4. **Codecs:** the tablet already lists the codecs it decodes (`Capabilities::video_codecs`); the
   host will pick the first codec both sides have, per the backend's list. Only H.264 is produced
   until HEVC/AV1 backends exist.

## Consequences
- + A new backend is one type and one line in the list; the choice and its fallbacks are tested once.
- + A user with two GPUs can trade power for latency; the default stays automatic.
- + The same model gives `--list-encoders` and the desktop app's view, and the problems list.
- − A refactor of working, hardware-tested code (Media Foundation, VideoToolbox, VA-API): each step
  needs the hardware checks again (Windows here, the Mac, a Linux desktop).
- − Capturing on a chosen adapter on Windows (WGC on a D3D11 device of that adapter) needs checking
  on a two-GPU laptop; until then the choice may cost a cross-adapter copy, which the host logs.

## Order
1. The trait, the list and the choice function with fakes; Media Foundation, VideoToolbox, VA-API
   and openh264 moved behind it with no change in behaviour (hardware checks on each OS).
2. `--list-encoders`, `--encoder` and the desktop app's choice; capture on the chosen adapter on
   Windows (done 2026-12-09: Quick Sync on the Intel iGPU with the display on the RTX 5060).
3. NVENC on Linux (loaded at run time, MIT headers), then HEVC/AV1 when a tablet and backend pair
   needs them; V4L2 for ARM boards if someone asks.
