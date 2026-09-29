# AI models

This editor's **AI Remove Object** feature runs entirely on your machine.
Models are **not** bundled. They can be installed **in-app with one click**
(see *Installing in the app* below), which downloads from a default URL —
or you can place the file yourself and nothing is ever downloaded.

## Installing in the app (recommended)

Open **Magic Remove** (the `✷ Remove` button in the Project Monitor toolbar) and
click **⤓ Install AI model**. The download starts immediately and shows a
progress bar with **Pause / Resume / Delete**.

By default the app fetches the canonical community ONNX port:

- `https://huggingface.co/Carve/LaMa-ONNX/resolve/main/lama_fp32.onnx` (~208 MB)

This is a faithful ONNX port of the original **`big-lama`** checkpoint — the
same weights used by the reference LaMa demo, exported at fp32. It is **not** a
pruned or reduced model; the only compromise is the fixed 512×512 input
described below.

Override it for your organisation by setting the **`YX_LAMA_MODEL_URL`**
environment variable to your own mirror; it takes precedence over the default.
Nothing is ever downloaded without an explicit click, and nothing is uploaded.

### Fixed 512×512 input (important for quality)

The export bakes its input shape in: `torch.onnx.export` fixed the graph at
**512×512**, because the `irfft`/`rfftn` ops in `ffc.py` cannot be made dynamic
without custom operators. Any ONNX export of LaMa from this project carries the
same restriction.

The engine therefore resizes every masked region to exactly 512×512, runs
inference, and resizes the reconstructed patch back to the region's real size.
The ROI planner is told about this via `native_size`, so a small mask is
**upscaled to fill** the network's field of view rather than being fed through
at a fraction of it — a small watermark gets the model's full attention. Feeding
non-512 input was the cause of smeary, incomplete erases.

> If you need a different resolution, export a variant with the upstream
> [export notebook](https://colab.research.google.com/github/Carve-Photos/lama/blob/main/export_LaMa_to_onnx.ipynb)
> and set `LAMA_NET_SIZE` in `crates/yx-inpaint/src/lama.rs` to match.

## Manual install (no download at all)

## Expected location

The app looks for weights next to its other local data, following the same
convention as its caches:

| Platform | Path |
|---|---|
| Windows | `%LOCALAPPDATA%\ProjectYX\models\lama\lama.onnx` |
| Linux   | `$HOME/ProjectYX/models/lama/lama.onnx` |

The file name must be exactly `lama.onnx`.

Until it is present the editor reports **"AI model not installed"** and falls
back to the built-in (non-AI) remover, which still works — just with lower
quality on structured backgrounds. Nothing is blocked and nothing crashes.

## Why weights are not bundled

1. **Size.** A LaMa ONNX export is tens to hundreds of megabytes. Putting that
   in the repository bloats every clone, install and CI run.
2. **Licence.** The model's licence is separate from this project's and is a
   redistribution decision that is not ours to make on your behalf.
3. **Choice.** Different publishers export LaMa with different tensor names and
   value ranges. Leaving the choice to you means the app can accept the export
   that actually works for you.

> **Compatibility note.** The engine speaks the standard LaMa contract: a
> `[1,3,512,512]` float32 image in `[0,1]` under the input named `image`, a
> `[1,1,512,512]` float32 mask in `{0,1}` under `mask`, and a `[1,3,512,512]`
> float32 output. A different export is fine **if** it uses those names and a
> fixed square input of the size `LAMA_NET_SIZE` is set to. Opset 17 is what the
> default URL ships.

## Installing the model

Pick **one** of the following.

### Option A — you already have a file

```powershell
# Windows
.\scripts\fetch-lama-model.ps1 -From "C:\Downloads\big-lama.onnx"
```

```bash
# Linux / macOS
./scripts/fetch-lama-model.sh --from ~/Downloads/big-lama.onnx
```

### Option B — download from a source you trust

```powershell
.\scripts\fetch-lama-model.ps1 -Url "https://<your-source>/lama.onnx"
```

```bash
./scripts/fetch-lama-model.sh --url "https://<your-source>/lama.onnx"
```

**A URL is deliberately not hardcoded.** Model hosts move files around, and a
script that silently fetches from a URL the maintainers have not verified is a
supply-chain risk. Search for a "LaMa ONNX" export, confirm the publisher and
licence yourself, then pass the link.

When downloading, make sure you save the **model file**, not an HTML error or
consent page. The app validates size and will reject a file that is too small —
if you see "file is only N bytes", you saved the wrong thing.

## Validation

After install, the app checks:

* the file exists and is a regular file,
* its size is plausible (at least 1 MiB, at most 3 GiB),
* if you place a `lama.sha256` next to it, the SHA-256 matches.

To enable the checksum check:

```bash
sha256sum lama.onnx | cut -d' ' -f1 > lama.sha256
```

The checksum sidecar is optional and its absence is not an error — we cannot
know the hash of whichever export you chose.

## Enabling inference

The LaMa engine lives behind a cargo feature so that building the editor never
requires the ONNX runtime:

```bash
cargo build --features lama
```

Without it (or without weights) the app uses the built-in CPU engine.

## Engine abstraction

The editor never talks to LaMa directly. It talks to the `InpaintingEngine`
trait, so adding a different or better model later means adding one file and
one match arm — no changes to the timeline, UI, cache or export.

```rust
pub trait InpaintingEngine: Send + Sync {
    fn id(&self) -> EngineId;
    fn availability(&self) -> EngineAvailability;
    fn input_constraints(&self) -> InputConstraints;
    fn inpaint_roi(&self, req: RoiRequest<'_>) -> Result<RoiResult, InpaintError>;
}
```

## Privacy

No video, frame, mask or user data is ever sent anywhere. There is no cloud
API and no telemetry in the AI path. Removing the `models` directory simply
returns the feature to the built-in engine.
