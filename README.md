<p align="center">
  <img src="assets/banner.png" alt="999ms — Real-Time Bad Internet & Lagging Microphone Simulator for Discord, Zoom, and Games" width="100%" />
</p>

<h1 align="center">999ms</h1>

<p align="center">
  <strong>Real-time bad internet, packet loss, and lagging microphone simulator for Discord, Zoom, Teams, and games.</strong><br/>
  Built in native Rust with real RFC-6716 Opus VoIP encoding, bursty UDP jitter, and analog cheap-mic buzz — 100% local, free, and open source.
</p>

<p align="center">
  <a href="https://github.com/GGouda/999ms/releases/latest"><strong>⬇ Download 999ms.exe (Windows)</strong></a>
  &nbsp;·&nbsp;
  <a href="#10-second-demo">10-Second Demo</a>
  &nbsp;·&nbsp;
  <a href="#quick-setup-discord--zoom--games">3-Step Setup</a>
  &nbsp;·&nbsp;
  <a href="#presets--controls">Presets & Controls</a>
  &nbsp;·&nbsp;
  <a href="#faq">FAQ</a>
</p>

---

## What is 999ms?

**999ms** is a lightweight, standalone Windows desktop app (`~8 MB`) that routes your real microphone through an authentic **real-time VoIP degradation engine** and outputs it into a virtual microphone (**VB-Cable**) so you sound like you are talking over dying Wi-Fi, a congested café hotspot, or a 3G tunnel on **Discord, Zoom, Microsoft Teams, OBS, Valorant, CS2, or any voice chat**.

Unlike gimmicky "robot voice" filters or bitcrushers that sound obviously fake, **999ms encodes and decodes your live voice through the actual Opus VoIP codec** (the same codec Discord and WebRTC use), drops real 20 ms Opus packets in Gilbert-Elliott congestion bursts, starves the encoder down to `6 kbps` Narrowband SILK, triggers real Opus Packet Loss Concealment (PLC) vowel stretching, and injects an analog ground-loop + cheap-preamp mic buzz that chokes the speech codec.

---

## 10-Second Demo

<p align="center">
  <img src="assets/demo.gif" alt="999ms 10-second live demonstration showing Clean Passthrough, Hotel Lobby, Dying Router, and 3G Tunnel presets" width="100%" />
</p>

> **Want to hear the actual degraded voice audio?** Download or play [`assets/demo.mp4`](https://github.com/GGouda/999ms/releases/download/v0.1.0/demo.mp4) (`10s`, real before/after audio processed live through `999ms`'s Opus engine: Clean → Hotel Lobby → Dying Router → 3G Tunnel).

---

## Quick Setup (Discord / Zoom / Games)

1. **Install [VB-Cable](https://vb-audio.com/Cable/)** (free virtual audio cable for Windows) and reboot if prompted.
2. **Run [`999ms.exe`](https://github.com/GGouda/999ms/releases/latest)** — it automatically selects your physical microphone as input and `CABLE Input (VB-Audio Virtual Cable)` as Virtual Mic Out (with built-in feedback-loop protection).
3. **Select `CABLE Output (VB-Audio Virtual Cable)`** as your Microphone / Input Device in **Discord, Zoom, Teams, Steam, or your game**.

- Press **`Space`** (or click the top switch) to toggle **Clean Passthrough** ↔ **Degrading** live with a de-clicked transition.
- Check **Live Monitor** to hear your degraded voice in your headphones in real time — hot-swaps without interrupting your Discord stream.
- Click **`-` (Minimize)** to hide cleanly to the Windows System Tray while audio keeps streaming. Click **`X`** to stop audio and quit completely.

---

## Why It Sounds Real

| Engine Stage | How 999ms Simulates It |
| --- | --- |
| **Real Opus VoIP Codec** | Pure-Rust RFC-6716 `libopus 1.6` (`opus1`) at 48 kHz mono, 20 ms frames, `6–32 kbps`, forcing SILK speech mode at low bitrates with WebRTC-style congestion throttling. |
| **Bursty Packet Loss** | Two-state **Gilbert-Elliott** Markov loss model driven by a slow 0.6–3.5 s stochastic **Congestion Wave** — brief readable moments followed by sudden mid-word dropouts. |
| **Authentic Opus PLC** | Missing packets feed empty frames into the real Opus decoder for natural robotic vowel stretches (`60 ms`) before fast NetEQ fade-out into dead-air cut-outs. |
| **Staccato UDP Jitter** | Strict drop-only 40 ms playout horizon with bufferbloat micro-stalls — creates crisp stuttery choppiness distinct from long burst swallows, with tight latency. |
| **Realistic Analog Mic Buzz** | Asymmetric 60 Hz diode-rectified mains ground-loop buzzer, Paul Kellet pink preamp hiss (`+30 dB` boost feel), drifting USB/PSU EMI flutter, loose-jack micro-crackles, cheap-electret vocal shaping, and Discord-style **AGC pumping** (buzz surges in pauses and ducks while you speak), injected mostly **pre-Opus** so the speech codec visibly chokes around it. |
| **Zero-Alloc Audio Thread** | Lock-free `rtrb` WASAPI ring buffers, inline 8-slot packet ring, zero heap allocations per 20 ms DSP frame. |

---

## Presets & Controls

All 5 parameters are always visible and adjustable live while talking:

| Preset | Packet Loss | Burstiness | Jitter | Opus Bitrate | Background Buzz | Character |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| **Weak Wi-Fi** | `8%` | `35%` | `25 ms` | `20 kbps (WB)` | `0%` | Occasional hiccups, wideband voice |
| **Congested Café** | `14%` | `55%` | `55 ms` | `13 kbps (MB)` | `16%` | Muffled syllables, faint ground-loop hum |
| **Hotel Lobby** | `22%` | `65%` | `90 ms` | `9 kbps (NB)` | `32%` | Choppy VoIP, stretched vowels & cheap-mic buzz |
| **Dying Router** | `32%` | `82%` | `135 ms` | `7 kbps (NB)` | `54%` | Burst dropouts, narrowband crush & preamp hiss |
| **3G Tunnel** | `42%` | `90%` | `180 ms` | `6 kbps (NB)` | `78%` | Unbearable stutter, crushing drops & raw buzz |

---

## Interface

Pure `#000000` AMOLED hardware interface with sharp 90-degree geometry and a live 20 ms packet stream scope:

| Clean Passthrough (`48 kHz Direct`) | Active Degradation (`DEGRADING · Hotel Lobby`) |
| :---: | :---: |
| <img src="assets/screenshot-clean.png" alt="999ms Clean Passthrough UI" width="380" /> | <img src="assets/screenshot-lagging.png" alt="999ms Degrading UI with live 20ms packet stream" width="380" /> |

---

## Build from Source

Requires Rust (edition 2024) on Windows (`x86_64-pc-windows-msvc` or `x86_64-pc-windows-gnu` with LLVM):

```bash
git clone https://github.com/GGouda/999ms.git
cd 999ms
cargo test --release
cargo build --release
```

The standalone executable is written to `target/release/999ms.exe`.

> Note: `.cargo/config.toml` is pre-configured for `x86_64-pc-windows-gnu` with LLVM (`clang`, `lld`, `llvm-dlltool`, `llvm-rc`). On MSVC toolchains, Cargo uses `msvc` automatically without touching the GNU target section.

---

## FAQ

### How do I make my microphone sound like bad internet / lagging Wi-Fi on Discord?
Install [VB-Cable](https://vb-audio.com/Cable/), run `999ms.exe`, set Discord's **Voice & Video → Input Device** to `CABLE Output (VB-Audio Virtual Cable)`, and press **Space** inside 999ms to engage lag. For maximum realism, disable Discord's built-in *Krisp Noise Suppression* if you want the cheap-mic buzz and hiss to pass through unfiltered.

### How is 999ms different from a voice changer or bitcrusher?
Generic voice changers add static distortion or pitch modulation that never sounds like real VoIP lag. **999ms** runs your mic through an actual **Opus speech codec** with **real dropped packets, real PLC vowel stretching, jitter buffer misses, and dynamic bitrate collapse** — identical to what happens on a dying wireless connection.

### Does 999ms work with Zoom, Microsoft Teams, OBS, Valorant, or CS2?
Yes. Because 999ms outputs to VB-Cable (`CABLE Output`), any Windows application or game that lets you pick a microphone input works automatically.

### Does 999ms send my audio anywhere or require an account?
No. All audio capture, Opus encoding/decoding, and virtual mic routing happen 100% locally on your PC via Windows WASAPI with zero network connections, zero accounts, and zero telemetry.

---

## License

MIT License — see [LICENSE](LICENSE).
