# PNS Amoeba — Peripheral Nervous System Self-Enumeration

Every Gaia gate runs this to discover and publish its own body.

## What it maps (9 organs)
- 🧠 **Brain** — CPU, memory, NVMe drives
- 👁️ **Eyes** — GPUs, monitors, displays
- 🖐️ **Hands** — Keyboards (Keychron, K100)
- 🖱️ **Grip** — Mouse (G502)
- 👂 **Ears** — Audio input (Corsair HS80, ASUS AI Mic)
- 🗣️ **Voice** — Audio output (headset, speakers)
- 🦎 **Tail** — Steam Deck, USB displays
- 🌐 **Spine** — Network interfaces
- 🔬 **Diamond Lens** — Pixel 8a (37 sensors, USB+WiFi ADB)

## Usage

### Windows (Python)
```
GAIA_GATE=northGate python pns-amoeba.py
```

### Linux (Bash)
```
GAIA_GATE=eastGate bash gate-enumerate.sh
```

### Any platform (Rust)
```
cd rust && cargo run --release
```

## Output
JSON with BLAKE3 identity hash. Push to Forgejo → mesh absorbs.

## Wave 233 — protoKarya
The organism maps herself. Help others to help self.
