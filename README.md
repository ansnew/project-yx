# Project YX

A lightweight, open-source desktop video editor built with **Rust + Tauri 2 + React** — fast on any PC, 100% offline, no account, no watermark, no telemetry.

**Windows · macOS · Linux** · GPL-3.0 · Made by **ANSNEW TECH** · [Download Latest Release](https://github.com/ansnew/project-yx/releases/latest)

<img width="800" alt="Project YX" src="https://github.com/user-attachments/assets/28e1372d-7ab1-4865-ad84-99419bbb729e" />

---

## Highlights

- **Smart Multi-Track Timeline** — Select, Razor, Ripple, Slip, Spacer, Insert/Overwrite modes, linked A/V sync, cross-dissolve transitions, markers, zones, and 100-step undo/redo.
- **Built-in Visual Tools** — Crop, Transform, Text overlays, Color & LUTs (`.cube`), Chroma Key / BG Mask, keyframed **Blur Region**, and **Magic Remove** (Smart Blur & optional local AI Erase).
- **Audio & Recording** — Waveform previews, Voice Clean & Boost (denoise, gate, EQ, compressor, de-esser, pitch), plus built-in **Screen Recorder** and **Voiceover** straight to the timeline.
- **Fast on Weak Hardware** — Automatic hardware tiering and background proxy generation; always exports from original media.
- **Crisp Export** — MP4 (H.264 / H.265) up to 4K and 9:16 vertical, CRF or bitrate control, with hardware encoder support (NVENC / QSV / AMF) and automatic software fallback.

## Download

Grab the installer for your OS from [Releases](https://github.com/ansnew/project-yx/releases/latest) — FFmpeg is bundled, so everything works offline out of the box.

| Platform | Package |
|---|---|
| **Windows** | `Project.YX_*_x64-setup.exe` (NSIS Installer) |
| **macOS** | `Project.YX_*_aarch64.dmg` |
| **Linux** | `*.AppImage` / `*.deb` |

## Essential Shortcuts

| Key | Action | Key | Action |
|---|---|---|---|
| `Space` | Play / Pause | `S` / `X` / `R` | Select / Razor / Ripple |
| `J` / `K` / `L` | Reverse / Stop / Fast play | `M` / `Y` | Spacer / Slip |
| `Ctrl+B` | Split at playhead | `I` / `O` | Zone in / out |
| `Ctrl+Z` / `Ctrl+Shift+Z` | Undo / Redo | `Ctrl+S` / `Ctrl+O` | Save / Open (`.yxp`) |

## Build from Source

Requires **Rust** (stable), **Node.js 20+**, and **FFmpeg/ffprobe** on `PATH`.

```bash
git clone https://github.com/ansnew/project-yx.git
cd project-yx
npm --prefix apps/desktop install
npm run prepare:bin
npm run dev
```

Architecture & internals: [STACK.md](STACK.md) · Contributing: [CONTRIBUTING.md](CONTRIBUTING.md)

## License

[GPL-3.0-or-later](LICENSE) — bundles FFmpeg in release packages.
