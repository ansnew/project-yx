/**
 * Magic Remove / AI Eraser — monitor overlay + control panel.
 *
 * Lives inside the Project Monitor frame (like the crop tool): a canvas over
 * the video where the user brushes the element to remove, plus a compact
 * panel with brush/size controls and the Auto Track → Remove pipeline
 * buttons (Feather/Expand/Tracking/Strength live behind the ⚙ toggle). The
 * mask is stored as normalized source-frame strokes inside the clip's
 * `magicremove` filter params — nothing destructive ever touches the media.
 *
 * The panel is mounted per target clip (keyed by clip id in ProjectMonitor)
 * and subscribes to the playback clock itself for the drawing anchor — App
 * never re-renders for time while the tool is open.
 */
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from "react";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { usePlayheadTime } from "../playback/playbackClock";
import {
  MAGIC_REMOVAL_MODES,
  isAdvancedMagicMode,
  magicOffsetAt,
  normalizeRemovalMode,
  resolveRemovalMode,
  type MagicEngineStatus,
  type MagicKeyframe,
  type MagicRemovalMode,
  type MagicStroke,
} from "../effects/effects";
import { mediaTimeForClip, type Clip } from "../timeline/types";
import type { ContentRect } from "./monitorGeometry";
import { ModelInstallDialog } from "./ModelInstallDialog";
import "./ModelInstallDialog.css";

type MagicParams = {
  strokes?: MagicStroke[];
  keyframes?: MagicKeyframe[];
  anchorTime?: number;
  brushSize?: number;
  feather?: number;
  expand?: number;
  trackingAccuracy?: string;
  removalStrength?: number;
  /** The simple menu's choice ("auto" | "blur" | "ai"). An empty string means
   * an advanced edit owns the engine + restoration strategy. */
  removalMode?: string;
  engine?: string;
  restorationStrategy?: string;
  /** "remove" = reconstruct the background; "recolor" = shift the masked
   * pixels' color in place (flicker-free, stateless transform). */
  operation?: string;
  /** The recolor transform (only meaningful when `operation === "recolor"`). */
  colorOp?: {
    from?: [number, number, number] | null;
    to: [number, number, number];
    tolerance: number;
    strength: number;
  } | null;
};

type Props = {
  /** Monitor frame box in CSS px (canvas + panel sizing). */
  frameSize: { w: number; h: number };
  /** Displayed content rect (fractions of the frame) for the source mapping. */
  content: ContentRect;
  /** The video clip under the playhead — drawing anchor time comes from the
   * playback clock through this clip's speed/reverse mapping. */
  clip: Clip | null;
  /** Source media path, used for the single-frame Preview. */
  source: string | null;
  /** Magic Remove filter params on the target clip (null = none yet). */
  params: MagicParams | null;
  busy: { phase: string; percent: number; detail?: string } | null;
  status: string | null;
  /** Engine availability report from `magic_engine_status` (optional; the
   * overlay fetches it itself if not supplied). */
  engineStatus?: MagicEngineStatus | null;
  onCommit: (patch: {
    strokes?: MagicStroke[];
    keyframes?: MagicKeyframe[];
    anchorTime?: number;
  }) => void;
  onParamChange: (patch: Record<string, unknown>) => void;
  onTrack: (mask: {
    strokes: MagicStroke[];
    anchorTime: number | null;
  }) => void;
  onRemove: (mask: {
    strokes: MagicStroke[];
    anchorTime: number | null;
  }) => void;
  onCancel: () => void;
  onDone: () => void;
};

type Mode = "brush" | "erase" | "rect" | "adjust";

/** localStorage key remembering the last model source URL the user used. */
const MODEL_URL_KEY = "yx.magic.modelUrl";

const ACCENTS = {
  fill: "rgba(183,106,240,0.40)",
  outline: "rgba(226,178,255,0.95)",
  eraseFill: "rgba(0,0,0,0.45)",
  eraseOutline: "rgba(255,120,120,0.9)",
};

function fmtPct(v: number): string {
  return `${Math.round(v * 1000) / 10}%`;
}

/** sRGB (0..255) tuple → CSS hex (no leading alpha). */
function rgbToHex(c: [number, number, number]): string {
  const h = (n: number) => Math.max(0, Math.min(255, Math.round(n))).toString(16).padStart(2, "0");
  return `#${h(c[0])}${h(c[1])}${h(c[2])}`;
}

/** CSS hex → sRGB (0..255) tuple. Tolerates missing leading `#`. */
function hexToRgb3(hex: string): [number, number, number] {
  const h = hex.replace("#", "").slice(0, 6).padEnd(6, "0");
  return [
    parseInt(h.slice(0, 2), 16) || 0,
    parseInt(h.slice(2, 4), 16) || 0,
    parseInt(h.slice(4, 6), 16) || 0,
  ];
}

export function MagicRemoveOverlay({
  frameSize,
  content,
  clip,
  params,
  busy,
  status,
  onCommit,
  onParamChange,
  onTrack,
  onRemove,
  onCancel,
  onDone,
  source,
  engineStatus: engineStatusProp,
}: Props) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const cursorRef = useRef<HTMLDivElement | null>(null);
  /** The panel is draggable by its header so the user can uncover any part of
   * the frame they need to paint — otherwise a fixed panel blocks the very
   * area being masked. Position is a delta from the default (centered-bottom)
   * anchor, clamped into the frame. */
  const panelRef = useRef<HTMLDivElement | null>(null);
  const [panelPos, setPanelPos] = useState<{ dx: number; dy: number }>({
    dx: 0,
    dy: 0,
  });
  const panelDragRef = useRef<{
    startX: number;
    startY: number;
    baseX: number;
    baseY: number;
    w: number;
    h: number;
  } | null>(null);
  const drawingRef = useRef(false);
  const adjustingRef = useRef(false);
  const dragStartRef = useRef<{ x: number; y: number } | null>(null);
  const strokesRef = useRef<MagicStroke[]>([]);
  /** Mirror of `rectDrag` for synchronous reads inside pointer handlers. */
  const rectDragRef = useRef<{
    x0: number;
    y0: number;
    x1: number;
    y1: number;
  } | null>(null);
  const [mode, setMode] = useState<Mode>("brush");
  const [advanced, setAdvanced] = useState(false);
  /** "Track object across clip" — when on, Remove auto-tracks the mask first so
   * a moving logo/text stays covered. Off by default (most watermarks are
   * static and tracking is the slow part). */
  const [trackObject, setTrackObject] = useState<boolean>(
    () => (params?.keyframes?.length ?? 0) > 0,
  );
  const [dragOffset, setDragOffset] = useState<{
    dx: number;
    dy: number;
  } | null>(null);
  const [cursorOn, setCursorOn] = useState(false);

  /** In-progress rectangle drag (normalized source coords). */
  const [rectDrag, setRectDrag] = useState<{
    x0: number;
    y0: number;
    x1: number;
    y1: number;
  } | null>(null);

  /** Engine availability (offline report; never contacts the network). */
  const [engineStatus, setEngineStatus] = useState<MagicEngineStatus | null>(
    engineStatusProp ?? null,
  );
  const [engine, setEngine] = useState<string>(params?.engine ?? "builtin_cpu");
  const [restorationStrategy, setRestorationStrategy] = useState<string>(
    params?.restorationStrategy === "existing"
      ? "existing"
      : params?.restorationStrategy === "ai"
        ? "ai"
        : params?.restorationStrategy === "temporal-textured"
          ? "temporal-textured"
          : "blur",
  );
  /** The simple menu's choice. `advancedMode` (below) means the user has
   * overridden the engine by hand, so no option is highlighted until they pick
   * one again — the menu is honest about not being in charge. */
  const [removalMode, setRemovalMode] = useState<MagicRemovalMode>(() =>
    normalizeRemovalMode(params?.removalMode),
  );
  const advancedMode = isAdvancedMagicMode(params);
  const [previewUrl, setPreviewUrl] = useState<string | null>(null);
  const [previewBusy, setPreviewBusy] = useState(false);
  const [previewErr, setPreviewErr] = useState<string | null>(null);
  /** Operation: "remove" reconstructs the background; "recolor" shifts the
   * masked pixels' color in place. Recolor keeps every recommended removal
   * option available (they simply don't apply while recoloring). */
  const [operation, setOperation] = useState<string>(
    params?.operation === "recolor" ? "recolor" : "remove",
  );
  /** Recolor preset selector: the instant "deep blue → light blue", or a fully
   * custom from→to mapping with its own controls. */
  const [recolorPreset, setRecolorPreset] = useState<string>("deepblue-lightblue");
  const initOp = params?.colorOp;
  const [toHex, setToHex] = useState<string>(
    initOp ? rgbToHex(initOp.to) : "#6FB7FF",
  );
  const [fromHex, setFromHex] = useState<string>(
    initOp?.from ? rgbToHex(initOp.from) : "#0A2A6B",
  );
  const [matchFrom, setMatchFrom] = useState<boolean>(initOp ? initOp.from != null : true);
  const [colorTolerance, setColorTolerance] = useState<number>(initOp?.tolerance ?? 0.5);
  const [colorStrength, setColorStrength] = useState<number>(initOp?.strength ?? 1.0);
  /** Model-install dialog + the optional default URL (managed deployments can
   * set `YX_LAMA_MODEL_URL` so the dialog auto-starts the fetch). */
  const [showInstall, setShowInstall] = useState(false);
  const [modelDefaultUrl, setModelDefaultUrl] = useState("");
  /** Engine-details popover toggled by the ⓘ button in the engine bar. */
  const [showInfo, setShowInfo] = useState(false);
  /** Live model-download state (mirrors the magic-model-progress event). */
  const [modelProgress, setModelProgress] = useState<{
    phase: string;
    downloaded: number;
    total: number | null;
    message: string;
  } | null>(null);
  /** Remembered model source URL (localStorage), so re-installing is one click. */
  const [lastModelUrl, setLastModelUrl] = useState<string>(() => {
    try {
      return localStorage.getItem(MODEL_URL_KEY) ?? "";
    } catch {
      return "";
    }
  });

  /** Reload engine availability from disk and return the fresh LaMa entry.
   * Every install/verify path funnels through here so the UI never has to
   * guess whether a file that "finished downloading" is actually loadable. */
  const refreshEngineStatus = useCallback(async () => {
    try {
      const s = await invoke<MagicEngineStatus>("magic_engine_status");
      setEngineStatus(s);
      return s.engines?.find((en) => en.id === "lama") ?? null;
    } catch {
      // Offline/backend hiccup: keep the last known status rather than
      // flipping the UI into a misleading "not installed" state.
      return null;
    }
  }, []);

  // Pull engine availability once when the panel opens (or the status prop changes).
  useEffect(() => {
    let alive = true;
    if (engineStatusProp) {
      setEngineStatus(engineStatusProp);
      return;
    }
    invoke<MagicEngineStatus>("magic_engine_status")
      .then((s) => {
        if (alive) setEngineStatus(s);
      })
      .catch(() => {
        /* offline status is best-effort; the engine select still works */
      });
    return () => {
      alive = false;
    };
  }, [engineStatusProp]);

  // Resolve the model download URL: an operator may set `YX_LAMA_MODEL_URL` to
  // point users at a mirror they trust. When present, installing the AI model is
  // a single click (the dialog auto-starts). When absent, the dialog still opens
  // but asks the user for a source — the app never fetches from a built-in
  // address on its own.
  useEffect(() => {
    invoke<string>("magic_model_default_url")
      .then((u) => setModelDefaultUrl(u))
      .catch(() => {});
  }, []);
  // Last URL the user successfully used to fetch the model — remembered so the
  // next install is a genuine one-click even without an env-configured mirror.
  const installUrl =
    engineStatus?.engines?.find((e) => e.id === "lama")?.downloadUrl ||
    modelDefaultUrl ||
    lastModelUrl ||
    "";
  const canOneClickInstall = installUrl.length > 0;

  // If the model was installed in an earlier session (or by a manual copy),
  // refresh the on-disk verdict once the URL resolver has settled. A stale
  // `ready: false` in the initial snapshot must never be allowed to render an
  // "Install" button over a model that is already sitting on disk — that is
  // exactly the loop where the user is told "installed" and then billed
  // another 208 MB.
  useEffect(() => {
    if (!modelDefaultUrl) return;
    let alive = true;
    refreshEngineStatus().then((lama) => {
      if (!alive || !lama?.ready) return;
      setInstallVerifyError(null);
      setEngineStatus((prev) =>
        prev
          ? {
              ...prev,
              engines: prev.engines.map((en) =>
                en.id === "lama" ? { ...en, ready: true } : en,
              ),
            }
          : prev,
      );
    });
    return () => {
      alive = false;
    };
  }, [modelDefaultUrl, refreshEngineStatus]);

  // Track the model download so the Install button reflects progress and the
  // engine list refreshes the moment the model lands.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    listen<{
      kind: string;
      phase: string;
      downloaded: number;
      total: number | null;
      message: string;
    }>("magic-model-progress", (e) => {
      if (e.payload.kind !== "lama") return;
      setModelProgress(e.payload);
      if (e.payload.phase === "done") {
        // Remember the source so the next install is one-click.
        if (installUrl) {
          try {
            localStorage.setItem(MODEL_URL_KEY, installUrl);
          } catch {
            /* storage may be unavailable; not fatal */
          }
          setLastModelUrl(installUrl);
        }
        // Trust but verify: re-query availability from disk rather than
        // assuming the event means the file is usable. `magic_engine_status`
        // re-runs the real on-disk validation, so the engine is only switched
        // to LaMa when the weights are genuinely loadable — this is what
        // catches "it said installed but still doesn't work".
        refreshEngineStatus().then((lama) => {
          if (lama?.ready) {
            setInstallVerifyError(null);
            setEngine("lama");
            onParamChange({ engine: "lama" });
          } else {
            // Installed but unusable — say so instead of silently no-op'ing.
            setInstallVerifyError(
              lama?.message ||
                "The model file did not pass validation. Try installing again.",
            );
          }
        });
      }
    })
      .then((u) => {
        unlisten = u;
      })
      .catch(() => {});
    return () => unlisten?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** Set when a `done` event arrived but the on-disk check still says the
   * model is unusable — the honest "installed but not working" message. */
  const [installVerifyError, setInstallVerifyError] = useState<string | null>(
    null,
  );
  /** Set while the "Reinstall" confirmation is pending, so a second click on
   * the (huge) model download can never happen by accident. */
  const [confirmReinstall, setConfirmReinstall] = useState(false);

  const modelBusy =
    modelProgress != null &&
    (modelProgress.phase === "connecting" ||
      modelProgress.phase === "downloading" ||
      modelProgress.phase === "verifying");
  const modelPct =
    modelProgress && modelProgress.total
      ? Math.min(100, (modelProgress.downloaded / modelProgress.total) * 100)
      : 0;

  // Keep the engine selector in sync when the stored params change
  // (e.g. undo/redo, or a project loaded with an explicit engine choice).
  useEffect(() => {
    if (params?.engine) setEngine(params.engine);
    if (params?.restorationStrategy) {
      setRestorationStrategy(
        params.restorationStrategy === "existing"
          ? "existing"
          : params.restorationStrategy === "ai"
            ? "ai"
            : params.restorationStrategy === "temporal-textured"
              ? "temporal-textured"
              : "blur",
      );
    }
  }, [params?.engine, params?.restorationStrategy]);

  // Keep the simple menu in sync when the stored params change (undo/redo, or
  // a project loaded with an explicit choice). An empty `removalMode` means an
  // advanced edit owns the engine; the menu keeps its last choice so the
  // buttons still work as one-click presets.
  useEffect(() => {
    if (typeof params?.removalMode === "string" && params.removalMode !== "") {
      setRemovalMode(normalizeRemovalMode(params.removalMode));
    }
  }, [params?.removalMode]);

  // Keep the operation + recolor controls in sync when the stored params
  // change (undo/redo, or a project loaded with an explicit recolor choice).
  useEffect(() => {
    setOperation(params?.operation === "recolor" ? "recolor" : "remove");
    if (params?.colorOp) {
      const c = params.colorOp;
      setToHex(rgbToHex(c.to));
      if (c.from) setFromHex(rgbToHex(c.from));
      setMatchFrom(c.from != null);
      setColorTolerance(c.tolerance ?? 0.5);
      setColorStrength(c.strength ?? 1.0);
    }
  }, [params?.operation, params?.colorOp]);

  /** Generate a one-frame preview of the current mask through the chosen
   * engine and show it as an image. The backend never contacts the network
   * and never downloads a model — if the model is missing it returns an error
   * the UI surfaces as a friendly message. */
  const handlePreview = useCallback(async () => {
    if (!source) {
      setPreviewErr("No source media to preview.");
      return;
    }
    setPreviewBusy(true);
    setPreviewErr(null);
    try {
      const path = await invoke<string>("magic_remove_preview", {
        source,
        params: (params ?? {}) as Record<string, unknown>,
      });
      setPreviewUrl(convertFileSrc(path));
    } catch (err) {
      setPreviewErr(typeof err === "string" ? err : "Preview failed.");
    } finally {
      setPreviewBusy(false);
    }
  }, [source, params]);

  // The drawing anchor follows the authoritative clock here, in the leaf —
  // the mask offset stays glued to the playhead without any parent
  // re-rendering for time.
  const playhead = usePlayheadTime();
  const mediaTime = clip ? mediaTimeForClip(clip, playhead) : playhead;

  const strokes = params?.strokes ?? [];
  const keyframes = params?.keyframes ?? [];

  /** Optimistic slider echo: the committed params lag the pointer by one
   * async IPC round-trip; without the echo the controlled inputs snap back
   * to the old value and fight the drag. Each echoed key drops out of the
   * map the moment the saved params confirm it — or after a short TTL, so
   * external changes (undo/redo, a failed commit) can never leave a control
   * showing a value the clip does not have. */
  const [paramEcho, setParamEcho] = useState<Record<string, number | string>>(
    {},
  );
  const echoAtRef = useRef<Record<string, number>>({});
  useEffect(() => {
    setParamEcho((prev) => {
      if (Object.keys(prev).length === 0) return prev;
      const next: Record<string, number | string> = {};
      const p = (params ?? {}) as Record<string, unknown>;
      for (const [k, v] of Object.entries(prev)) {
        if (p[k] !== v) next[k] = v;
        else delete echoAtRef.current[k];
      }
      return next;
    });
  }, [params]);
  // TTL sweep: drop echoes that were never confirmed (failed commit, undo).
  useEffect(() => {
    const id = window.setInterval(() => {
      setParamEcho((prev) => {
        const now = Date.now();
        let changed = false;
        const next: Record<string, number | string> = {};
        for (const [k, v] of Object.entries(prev)) {
          if (now - (echoAtRef.current[k] ?? 0) > 1500) {
            delete echoAtRef.current[k];
            changed = true;
          } else {
            next[k] = v;
          }
        }
        return changed ? next : prev;
      });
    }, 500);
    return () => window.clearInterval(id);
  }, []);
  const param = <T,>(key: string, fallback: T): T =>
    key in paramEcho ? (paramEcho[key] as T) : fallback;
  const setParam = (key: string, value: number | string) => {
    echoAtRef.current[key] = Date.now();
    setParamEcho((prev) => ({ ...prev, [key]: value }));
    onParamChange({ [key]: value });
  };

  const brushSize = param("brushSize", params?.brushSize ?? 0.025);
  const accuracy = param(
    "trackingAccuracy",
    params?.trackingAccuracy ?? "medium",
  );

  /** Optimistic guard: between a stroke commit and the backend round-trip
   * the `strokes` prop still lags behind; ignore it until it matches what we
   * committed so the just-drawn mask never flickers away. */
  const committedRef = useRef<string | null>(null);
  if (committedRef.current !== null) {
    if (JSON.stringify(strokes) === committedRef.current) {
      committedRef.current = null; // props caught up
      strokesRef.current = strokes;
    } else if (strokes.length < strokesRef.current.length) {
      // Stale lagging props (e.g. an earlier commit still in flight) —
      // keep showing the newer local strokes.
    } else {
      strokesRef.current = strokes;
    }
  } else if (!drawingRef.current) {
    // Never adopt props mid-stroke: any re-render while drawing (cursor
    // visibility, parent update) would wipe the in-flight points and the
    // pointerup commit would silently drop the whole stroke.
    strokesRef.current = strokes;
  }
  const shownStrokes = strokesRef.current;
  const hasStrokes = shownStrokes.length > 0;
  const tracking = busy?.phase === "tracking";
  const anchorTime = (params?.anchorTime as number | undefined) ?? mediaTime;

  /** Apply one of the simple menu's three choices.
   *
   * Writes the preset *and* the engine/strategy it expands to, so the monitor,
   * the advanced controls and the Rust renderer all agree on one plan. The Rust
   * side re-derives the same pair from `removalMode` (it is the source of
   * truth); writing them here just keeps the panel honest without a round-trip.
   *
   * Also forces the Remove operation: "Recolor" is an advanced-only concept,
   * and a preset must never leave the clip in a state where pressing Remove
   * recolors instead. */
  function applyRemovalMode(mode: MagicRemovalMode) {
    const r = resolveRemovalMode(mode, lamaReady);
    setRemovalMode(mode);
    setEngine(r.engine);
    setRestorationStrategy(r.restorationStrategy);
    setOperation("remove");
    onParamChange({
      operation: "remove",
      removalMode: mode,
      engine: r.engine,
      restorationStrategy: r.restorationStrategy,
    });
  }

  /** Advanced engine/strategy edits opt out of the preset: the knobs the user
   * just moved become the truth again (`removalMode: ""`). */
  function clearRemovalMode() {
    if (params?.removalMode === "") return;
    onParamChange({ removalMode: "" });
  }

  /** Switch the operation. Entering Recolor with no existing color op seeds the
   * instant "deep blue → light blue" preset so the feature works in one click. */
  function setOp(op: "remove" | "recolor") {
    setOperation(op);
    onParamChange({ operation: op });
    if (op === "recolor" && !params?.colorOp) {
      onParamChange({
        colorOp: {
          from: hexToRgb3("#0A2A6B"),
          to: hexToRgb3("#6FB7FF"),
          tolerance: 0.5,
          strength: 1.0,
        },
      });
    }
  }

  /** Build the current recolor transform and push it to the clip params. Every
   * control routes through here so a single change commits a coherent op. */
  function commitRecolor(next: {
    to?: string;
    from?: string;
    matchFrom?: boolean;
    tolerance?: number;
    strength?: number;
  }) {
    const toH = next.to ?? toHex;
    const fromH = next.from ?? fromHex;
    const mFrom = next.matchFrom ?? matchFrom;
    const tol = next.tolerance ?? colorTolerance;
    const str = next.strength ?? colorStrength;
    setToHex(toH);
    setFromHex(fromH);
    setMatchFrom(mFrom);
    setColorTolerance(tol);
    setColorStrength(str);
    setRecolorPreset("custom");
    onParamChange({
      operation: "recolor",
      colorOp: {
        from: mFrom ? hexToRgb3(fromH) : null,
        to: hexToRgb3(toH),
        tolerance: tol,
        strength: str,
      },
    });
  }

  /** The primary action: Remove (or Recolor, when that operation is active).
   * Auto-tracks first when the user opted in, so a moving logo stays covered.
   * Tracking is the slow part, so it is opt-in. */
  function handleRemove() {
    const mask = { strokes: shownStrokes, anchorTime };
    if (trackObject) {
      onTrack(mask); // App tracks; the user then presses Remove to render.
      return;
    }
    onRemove(mask);
  }

  /** Mask offset at the current media time (from tracking keyframes). */
  const baseOffset = useMemo(
    () => magicOffsetAt(keyframes, mediaTime),
    [keyframes, mediaTime],
  );
  const offset = dragOffset
    ? { dx: baseOffset.dx + dragOffset.dx, dy: baseOffset.dy + dragOffset.dy }
    : baseOffset;

  /** Source-normalized point from a canvas-relative event. */
  const eventToSource = useCallback(
    (clientX: number, clientY: number) => {
      const canvas = canvasRef.current;
      if (!canvas) return { x: 0, y: 0 };
      const rect = canvas.getBoundingClientRect();
      const fx = (clientX - rect.left) / Math.max(1, rect.width);
      const fy = (clientY - rect.top) / Math.max(1, rect.height);
      return {
        x: Math.max(0, Math.min(1, (fx - content.x) / content.w)) - offset.dx,
        y: Math.max(0, Math.min(1, (fy - content.y) / content.h)) - offset.dy,
      };
    },
    [content, offset.dx, offset.dy],
  );

  /* --- Mask rendering --- */
  const draw = useCallback(() => {
    const canvas = canvasRef.current;
    if (!canvas || frameSize.w < 2 || frameSize.h < 2) return;
    if (
      canvas.width !== Math.round(frameSize.w) ||
      canvas.height !== Math.round(frameSize.h)
    ) {
      canvas.width = Math.round(frameSize.w);
      canvas.height = Math.round(frameSize.h);
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.clearRect(0, 0, canvas.width, canvas.height);
    const contentH = content.h * frameSize.h;
    // Live visualization of the advanced mask settings — the sliders must
    // show their effect on the mask immediately, before ✨ Remove bakes them
    // into the sidecar (the engine dilates by `expand`, blurs the alpha by
    // `feather`, and blends the fill by `removalStrength`).
    const expandPx = Math.max(
      0,
      param("expand", params?.expand ?? 0.01) * contentH,
    );
    const featherPx = Math.max(
      0,
      param("feather", params?.feather ?? 0.008) * contentH,
    );
    const strength =
      Math.max(
        0,
        Math.min(100, param("removalStrength", params?.removalStrength ?? 100)),
      ) / 100;
    const toPx = (p: [number, number]): [number, number] => [
      (content.x + (p[0] + offset.dx) * content.w) * frameSize.w,
      (content.y + (p[1] + offset.dy) * content.h) * frameSize.h,
    ];
    for (const s of strokesRef.current) {
      if (s.rect) {
        // Rectangle mask: filled box with a crisp outline (no polyline).
        const [px, py] = toPx([s.rect[0], s.rect[1]]);
        const [px2, py2] = toPx([s.rect[0] + s.rect[2], s.rect[1] + s.rect[3]]);
        const rx = Math.min(px, px2);
        const ry = Math.min(py, py2);
        const rw = Math.abs(px2 - px);
        const rh = Math.abs(py2 - py);
        ctx.globalCompositeOperation = s.erase
          ? "destination-out"
          : "source-over";
        ctx.globalAlpha = s.erase ? 1 : strength;
        ctx.fillStyle = s.erase ? "rgba(0,0,0,1)" : ACCENTS.fill;
        ctx.fillRect(rx, ry, rw, rh);
        ctx.globalCompositeOperation = "source-over";
        ctx.globalAlpha = 1;
        ctx.lineWidth = 2;
        ctx.strokeStyle = s.erase ? ACCENTS.eraseOutline : ACCENTS.outline;
        ctx.strokeRect(rx, ry, rw, rh);
        continue;
      }
      if (s.points.length === 0) continue;
      const r = Math.max(2, s.radius * contentH) + (s.erase ? 0 : expandPx);
      const path = new Path2D();
      const [x0, y0] = toPx(s.points[0]);
      path.moveTo(x0, y0);
      if (s.points.length === 1) {
        // Zero-length path with round cap still fills — nudge by a hair.
        path.lineTo(x0 + 0.01, y0);
      }
      for (let i = 1; i < s.points.length; i++) {
        const [x, y] = toPx(s.points[i]);
        path.lineTo(x, y);
      }
      ctx.lineCap = "round";
      ctx.lineJoin = "round";
      ctx.globalCompositeOperation = s.erase
        ? "destination-out"
        : "source-over";
      ctx.globalAlpha = s.erase ? 1 : strength;
      if (!s.erase && featherPx > 0.5) {
        // Soft fringe under the solid core — mirrors the engine's feathered
        // alpha (the core stays at full removal, the edge fades out).
        ctx.filter = `blur(${featherPx.toFixed(2)}px)`;
        ctx.lineWidth = r * 2;
        ctx.strokeStyle = ACCENTS.fill;
        ctx.stroke(path);
        ctx.filter = "none";
      }
      ctx.lineWidth = r * 2;
      ctx.strokeStyle = s.erase ? "rgba(0,0,0,1)" : ACCENTS.fill;
      ctx.stroke(path);
    }
    ctx.filter = "none";
    ctx.globalAlpha = 1;
    ctx.globalCompositeOperation = "source-over";
    // In-progress rectangle drag (dashed outline preview).
    if (rectDrag) {
      const [px, py] = toPx([rectDrag.x0, rectDrag.y0]);
      const [px2, py2] = toPx([rectDrag.x1, rectDrag.y1]);
      ctx.setLineDash([6, 4]);
      ctx.lineWidth = 2;
      ctx.strokeStyle = ACCENTS.outline;
      ctx.strokeRect(
        Math.min(px, px2),
        Math.min(py, py2),
        Math.abs(px2 - px),
        Math.abs(py2 - py),
      );
      ctx.setLineDash([]);
    }
  }, [
    strokes,
    offset.dx,
    offset.dy,
    content,
    frameSize,
    params,
    paramEcho,
    rectDrag,
  ]);

  useEffect(() => {
    draw();
  }, [draw]);

  /* --- Pointer interaction --- */
  function onPointerDown(e: ReactPointerEvent<HTMLCanvasElement>) {
    if (busy) return;
    e.preventDefault();
    e.stopPropagation();
    const canvas = canvasRef.current;
    if (!canvas) return;
    canvas.setPointerCapture(e.pointerId);
    const src = eventToSource(e.clientX, e.clientY);

    if (mode === "adjust" && hasStrokes) {
      // Manual keyframe correction: drag the whole mask; the delta becomes a
      // manual keyframe at the current time on release.
      adjustingRef.current = true;
      dragStartRef.current = { x: e.clientX, y: e.clientY };
      setDragOffset({ dx: 0, dy: 0 });
      return;
    }

    if (mode === "rect") {
      // Rectangle mask: begin a drag; the box is rasterized and committed on
      // release. Uses a separate ref so it doesn't route through the brush
      // point-collection path.
      const src = eventToSource(e.clientX, e.clientY);
      const drag = { x0: src.x, y0: src.y, x1: src.x, y1: src.y };
      rectDragRef.current = drag;
      setRectDrag(drag);
      return;
    }

    drawingRef.current = true;
    const stroke: MagicStroke = {
      points: [[src.x, src.y]],
      radius: brushSize,
      erase: mode === "erase",
    };
    // During an in-flight commit the props lag behind; the local ref holds
    // the authoritative strokes (see the sync guard above). Appending to the
    // stale prop here used to silently DROP earlier unsaved strokes.
    const base = committedRef.current !== null ? strokesRef.current : strokes;
    strokesRef.current = [...base, stroke];
    drawStrokeLive();
  }

  /** Live preview of the in-flight stroke without waiting for commit. */
  function drawStrokeLive() {
    draw();
  }

  function onPointerMove(e: ReactPointerEvent<HTMLCanvasElement>) {
    // Brush cursor ring (direct style writes — no re-render per move).
    const cursor = cursorRef.current;
    const canvas = canvasRef.current;
    if (cursor && canvas) {
      const rect = canvas.getBoundingClientRect();
      const d = Math.max(8, brushSize * 2 * content.h * frameSize.h);
      cursor.style.width = `${d}px`;
      cursor.style.height = `${d}px`;
      cursor.style.transform = `translate(${e.clientX - rect.left - d / 2}px, ${e.clientY - rect.top - d / 2}px)`;
      cursor.style.borderStyle = mode === "erase" ? "dashed" : "solid";
      setCursorOn(true);
    }
    if (rectDragRef.current) {
      const src = eventToSource(e.clientX, e.clientY);
      const d = rectDragRef.current;
      d.x1 = src.x;
      d.y1 = src.y;
      setRectDrag({ x0: d.x0, y0: d.y0, x1: d.x1, y1: d.y1 });
      return;
    }
    if (adjustingRef.current && dragStartRef.current) {
      const rect = canvas?.getBoundingClientRect();
      if (!rect) return;
      setDragOffset({
        dx:
          (e.clientX - dragStartRef.current.x) /
          Math.max(1, rect.width) /
          content.w,
        dy:
          (e.clientY - dragStartRef.current.y) /
          Math.max(1, rect.height) /
          content.h,
      });
      return;
    }
    if (!drawingRef.current) return;
    const src = eventToSource(e.clientX, e.clientY);
    const list = strokesRef.current;
    const last = list[list.length - 1];
    if (!last) return;
    const prev = last.points[last.points.length - 1];
    const minStep = Math.max(0.0015, last.radius * 0.25);
    if (prev && Math.hypot(src.x - prev[0], src.y - prev[1]) < minStep) return;
    last.points.push([src.x, src.y]);
    drawStrokeLive();
  }

  function onPointerUp(e: ReactPointerEvent<HTMLCanvasElement>) {
    const canvas = canvasRef.current;
    try {
      canvas?.releasePointerCapture(e.pointerId);
    } catch {
      /* already released */
    }
    if (rectDragRef.current) {
      const d = rectDragRef.current;
      rectDragRef.current = null;
      setRectDrag(null);
      const x = Math.min(d.x0, d.x1);
      const y = Math.min(d.y0, d.y1);
      const w = Math.abs(d.x1 - d.x0);
      const h = Math.abs(d.y1 - d.y0);
      if (w > 0.002 && h > 0.002) {
        const stroke: MagicStroke = {
          points: [],
          radius: 0,
          rect: [x, y, w, h],
        };
        const base =
          committedRef.current !== null ? strokesRef.current : strokes;
        strokesRef.current = [...base, stroke];
        committedRef.current = JSON.stringify(strokesRef.current);
        if (params?.anchorTime == null) {
          onCommit({
            strokes: strokesRef.current,
            anchorTime: mediaTime,
            keyframes,
          });
        } else {
          onCommit({ strokes: strokesRef.current });
        }
      }
      return;
    }
    if (adjustingRef.current) {
      adjustingRef.current = false;
      dragStartRef.current = null;
      const d = dragOffset;
      setDragOffset(null);
      if (d && (Math.abs(d.dx) > 1e-4 || Math.abs(d.dy) > 1e-4)) {
        // Upsert a manual keyframe at the current time: total offset =
        // tracked offset + drag delta. Replaces a manual keyframe that is
        // already at (nearly) this time.
        const t = mediaTime;
        const kept = keyframes.filter(
          (k) => !(k.manual && Math.abs(k.t - t) < 0.08),
        );
        onCommit({
          keyframes: [
            ...kept,
            {
              t,
              dx: baseOffset.dx + d.dx,
              dy: baseOffset.dy + d.dy,
              manual: true,
            },
          ],
        });
      }
      return;
    }
    if (!drawingRef.current) return;
    drawingRef.current = false;
    const next = strokesRef.current;
    const last = next[next.length - 1];
    if (!last) return;
    // First strokes anchor the mask: the stored coordinates are the anchor
    // frame's coordinates and tracking starts from this moment.
    strokesRef.current = next;
    committedRef.current = JSON.stringify(next);
    if (params?.anchorTime == null) {
      onCommit({ strokes: next, anchorTime: mediaTime, keyframes });
    } else {
      onCommit({ strokes: next });
    }
  }

  const accLabel =
    accuracy === "low" ? "Fast" : accuracy === "high" ? "Precise" : "Balanced";

  /* --- Panel dragging (by the header) ---------------------------------
     The panel covers part of the frame. Being able to shove it aside is the
     difference between "I can mask that corner" and "this tool is in my way".
     We move in delta space and clamp so the panel can never be dragged fully
     off-frame and lost. */
  function onPanelDragStart(e: ReactPointerEvent<HTMLDivElement>) {
    // Ignore drags that begin on the close button.
    if ((e.target as HTMLElement).closest("button")) return;
    const el = panelRef.current;
    if (!el) return;
    e.preventDefault();
    e.stopPropagation();
    panelDragRef.current = {
      startX: e.clientX,
      startY: e.clientY,
      baseX: panelPos.dx,
      baseY: panelPos.dy,
      w: el.offsetWidth,
      h: el.offsetHeight,
    };
    e.currentTarget.setPointerCapture(e.pointerId);
  }

  function onPanelDragMove(e: ReactPointerEvent<HTMLDivElement>) {
    const d = panelDragRef.current;
    if (!d) return;
    const nx = d.baseX + (e.clientX - d.startX);
    const ny = d.baseY + (e.clientY - d.startY);

    // `dx`=0,`dy`=0 is the default bottom-centred spot. Clamp so a KEEP-px band
    // of the panel always stays inside the frame — it can be pushed out of the
    // way but never dragged off-screen and lost.
    const KEEP = 48;
    // Horizontal: the panel is centred, so it spans [-w/2, +w/2] about the
    // frame centre; keep the band inside on both sides.
    const maxX = Math.max(0, (frameSize.w + d.w) / 2 - KEEP);
    // Vertical: anchored to the bottom (its lower edge is at h - 10).
    //   lift  → only KEEP px of the panel may poke above the top edge
    //   press → its lower edge may travel down until KEEP px still shows
    const minDy = Math.min(0, frameSize.h - KEEP - d.h - 10);
    const maxDy = Math.max(0, d.h - KEEP);
    setPanelPos({
      dx: Math.max(-maxX, Math.min(maxX, nx)),
      dy: Math.max(minDy, Math.min(maxDy, ny)),
    });
  }

  function onPanelDragEnd(e: ReactPointerEvent<HTMLDivElement>) {
    if (!panelDragRef.current) return;
    panelDragRef.current = null;
    try {
      e.currentTarget.releasePointerCapture(e.pointerId);
    } catch {
      /* already released */
    }
  }

  /** Double-click the header to send the panel back to its default spot. */
  function onPanelReset() {
    setPanelPos({ dx: 0, dy: 0 });
  }

  /** When the chosen engine can't run here, surface a friendly message
   * instead of failing silently mid-render. */
  const selectedEngine = engineStatus?.engines?.find((e) => e.id === engine);
  const lamaEngine = engineStatus?.engines?.find((e) => e.id === "lama");
  /** Cheap availability probe the simple menu mirrors: "Auto" only claims AI
   * when the model is genuinely loadable. */
  const lamaReady = !!lamaEngine?.ready;
  const engineWarn =
    selectedEngine && !selectedEngine.ready
      ? selectedEngine.message ||
        "This engine is not available on this machine."
      : null;
  /** The engine reports `RuntimeUnavailable` when the binary was built without
   * the `lama` feature — i.e. there is no ONNX runtime compiled in at all.
   * Downloading weights cannot fix that, so the Install affordance must be
   * hidden rather than offering a ~200 MB download that can never work. */
  const runtimeMissing =
    !!lamaEngine &&
    !lamaEngine.ready &&
    /runtime unavailable|compiled without|no onnx runtime/i.test(
      lamaEngine.message ?? "",
    );
  /** Captured outside the `busy` ternary: inside the idle branch TS narrows
   * `busy` to `never`, so `busy?.detail` there is a type error. */
  const busyDetail = busy?.detail ?? null;
  /** Sub-label under the primary button in the simple view — plain words for
   * what the selected option will actually do. */
  const modeSub = advancedMode
    ? "custom settings"
    : removalMode === "blur"
      ? "blends it into the footage"
      : removalMode === "ai"
        ? "AI rebuilds the background"
        : "picks the best method";

  return (
    <>
      <canvas
        ref={canvasRef}
        className={`magic-canvas mode-${mode}`}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerLeave={() => setCursorOn(false)}
        onPointerEnter={() => setCursorOn(true)}
        onDoubleClick={(e) => e.stopPropagation()}
        onWheel={(e) => e.stopPropagation()}
      />
      <div
        ref={cursorRef}
        className={`magic-cursor ${cursorOn ? "on" : ""} mode-${mode}`}
        aria-hidden
      />
      <div
        ref={panelRef}
        className="magic-panel"
        style={{
          // Drag offset from the default bottom-center anchor.
          transform: `translateX(calc(-50% + ${panelPos.dx}px)) translateY(${panelPos.dy}px)`,
        }}
        /* The panel sits ON TOP of the canvas, so the canvas's own
           pointerleave never fires when the pointer enters the panel. Without
           an explicit reset the brush ring stays lit and floats inside the
           panel — a phantom cursor. */
        onPointerEnter={() => setCursorOn(false)}
        onPointerDown={(e) => e.stopPropagation()}
        onWheel={(e) => e.stopPropagation()}
        onDoubleClick={(e) => e.stopPropagation()}
      >
        {/* ---- Header: drag to move · double-click to recenter ---------- */}
        <div
          className="magic-head"
          onPointerDown={onPanelDragStart}
          onPointerMove={onPanelDragMove}
          onPointerUp={onPanelDragEnd}
          onPointerCancel={onPanelDragEnd}
          onDoubleClick={onPanelReset}
          title="Drag to move this panel · double-click to recenter"
        >
          <span className="magic-head-grip" aria-hidden>
            ⠿
          </span>
          <span className="magic-head-title">✷ Magic Remove</span>
          <span className="magic-head-hint">drag</span>
          <button
            type="button"
            className="magic-head-close"
            title="Close the tool (your mask is kept)"
            aria-label="Close"
            onClick={onDone}
          >
            ✕
          </button>
        </div>

        {busy ? (
          /* ---- Running: one progress bar, one cancel ------------------- */
          <div className="magic-progress-row">
            <span className="magic-phase">
              {tracking ? "Tracking mask" : "Reconstructing background"}…
            </span>
            <div className="magic-progress">
              <div
                className="magic-progress-fill"
                style={{ width: `${Math.round((busy.percent ?? 0) * 100)}%` }}
              />
            </div>
            <span className="magic-pct">
              {Math.round((busy.percent ?? 0) * 100)}%
            </span>
            <button
              type="button"
              className="magic-btn danger"
              onClick={onCancel}
            >
              Cancel
            </button>
          </div>
        ) : (
          <>
            {/* ================= SIMPLE VIEW =================
                The whole feature in three choices and one button. Everything
                else lives behind "Advanced" further down. */}
            {!advanced && (
              <>
                <div
                  className="magic-quick"
                  role="group"
                  aria-label="How to remove it"
                >
                  {MAGIC_REMOVAL_MODES.map((m) => {
                    const active = !advancedMode && removalMode === m.id;
                    return (
                      <button
                        key={m.id}
                        type="button"
                        className={`magic-quick-btn ${active ? "active" : ""}`}
                        aria-pressed={active}
                        title={m.hint}
                        onClick={() => applyRemovalMode(m.id)}
                      >
                        <span className="magic-quick-label">{m.label}</span>
                        <span className="magic-quick-badge">
                          {m.id === "ai" && !lamaReady ? "needs model" : m.badge}
                        </span>
                      </button>
                    );
                  })}
                </div>
                <div className="magic-hint">
                  {advancedMode
                    ? "Advanced settings are in use — pick an option above to go back to one-click."
                    : MAGIC_REMOVAL_MODES.find((m) => m.id === removalMode)?.hint}
                </div>

                {/* Two mask tools only: brush it, or box it. */}
                <div className="magic-row">
                  <div
                    className="magic-modes"
                    role="group"
                    aria-label="Select what to remove"
                  >
                    <button
                      type="button"
                      className={mode === "brush" ? "active" : ""}
                      title="Paint over the logo, watermark or object"
                      onClick={() => setMode("brush")}
                    >
                      Brush
                    </button>
                    <button
                      type="button"
                      className={mode === "rect" ? "active" : ""}
                      title="Draw a box around the logo, watermark or object"
                      onClick={() => setMode("rect")}
                    >
                      Box
                    </button>
                  </div>
                  <label className="magic-slider" title="Brush / box size">
                    <span>Size</span>
                    <input
                      type="range"
                      min={5}
                      max={150}
                      value={Math.round(brushSize * 1000)}
                      onChange={(e) =>
                        setParam("brushSize", Number(e.target.value) / 1000)
                      }
                    />
                    <span className="magic-val">{fmtPct(brushSize)}</span>
                  </label>
                </div>
              </>
            )}

            {/* ================= ADVANCED VIEW =================
                Every original control, unchanged, for the cases the three
                presets cannot cover. */}
            {advanced && (
              <>
            {/* ---- 0. Operation: what the mask does ---------- */}
            <div className="magic-row">
              <div className="magic-modes" role="group" aria-label="Operation">
                <button
                  type="button"
                  className={operation === "remove" ? "active" : ""}
                  title="Reconstruct the background where the mask is (the AI / blur / temporal eraser)"
                  onClick={() => setOp("remove")}
                >
                  Remove
                </button>
                <button
                  type="button"
                  className={operation === "recolor" ? "active" : ""}
                  title="Shift the masked pixels' color in place — e.g. deep blue → light blue. Flicker-free."
                  onClick={() => setOp("recolor")}
                >
                  Recolor
                </button>
              </div>
            </div>

            {/* ---- 1. The task: pick a tool + size (top = first thing) --- */}
            <div className="magic-row">
              <div className="magic-modes" role="group" aria-label="Mask mode">
                <button
                  type="button"
                  className={mode === "brush" ? "active" : ""}
                  title="Brush over the logo, text or object to remove"
                  onClick={() => setMode("brush")}
                >
                  Brush
                </button>
                <button
                  type="button"
                  className={mode === "rect" ? "active" : ""}
                  title="Draw a rectangle around the logo, text or object to remove"
                  onClick={() => setMode("rect")}
                >
                  Rectangle
                </button>
                <button
                  type="button"
                  className={mode === "erase" ? "active" : ""}
                  title="Erase parts of the mask"
                  onClick={() => setMode("erase")}
                >
                  Eraser
                </button>
                <button
                  type="button"
                  className={mode === "adjust" ? "active" : ""}
                  title="Drag the mask to correct tracking at this moment (adds a keyframe)"
                  onClick={() => setMode("adjust")}
                  disabled={!hasStrokes}
                >
                  Adjust
                </button>
              </div>
              {mode !== "adjust" && (
                <label
                  className="magic-slider"
                  title="Brush / rectangle feathering width"
                >
                  <span>Size</span>
                  <input
                    type="range"
                    min={5}
                    max={150}
                    value={Math.round(brushSize * 1000)}
                    onChange={(e) =>
                      setParam("brushSize", Number(e.target.value) / 1000)
                    }
                  />
                  <span className="magic-val">{fmtPct(brushSize)}</span>
                </label>
              )}
            </div>

            {/* ---- 1b. Recolor controls (only when the Recolor operation is
                 active). The removal options above stay available for the
                 Remove operation. ---- */}
            {operation === "recolor" && (
              <div className="magic-recolor">
                <label className="magic-slider" title="Instant or custom color mapping">
                  <span>Preset</span>
                  <select
                    value={recolorPreset}
                    onChange={(e) => {
                      if (e.target.value === "deepblue-lightblue") {
                        setRecolorPreset("deepblue-lightblue");
                        commitRecolor({
                          to: "#6FB7FF",
                          from: "#0A2A6B",
                          matchFrom: true,
                          tolerance: 0.5,
                          strength: 1.0,
                        });
                      } else {
                        setRecolorPreset("custom");
                      }
                    }}
                  >
                    <option value="deepblue-lightblue">
                      Deep blue → Light blue
                    </option>
                    <option value="custom">Custom</option>
                  </select>
                </label>
                <label className="magic-slider" title="The color masked pixels become">
                  <span>Target</span>
                  <input
                    type="color"
                    value={toHex}
                    onChange={(e) => commitRecolor({ to: e.target.value })}
                  />
                </label>
                <label className="magic-check" title="Only shift pixels near the source color (leaves other colors in the mask alone)">
                  <input
                    type="checkbox"
                    checked={matchFrom}
                    onChange={(e) => commitRecolor({ matchFrom: e.target.checked })}
                  />
                  <span>Match source color</span>
                </label>
                {matchFrom && (
                  <label className="magic-slider" title="The source color to match">
                    <span>Source</span>
                    <input
                      type="color"
                      value={fromHex}
                      onChange={(e) => commitRecolor({ from: e.target.value })}
                    />
                  </label>
                )}
                {matchFrom && (
                  <label
                    className="magic-slider"
                    title="How broadly to match the source color (soft falloff)"
                  >
                    <span>Match</span>
                    <input
                      type="range"
                      min={5}
                      max={100}
                      value={Math.round(colorTolerance * 100)}
                      onChange={(e) =>
                        commitRecolor({ tolerance: Number(e.target.value) / 100 })
                      }
                    />
                    <span className="magic-val">{Math.round(colorTolerance * 100)}%</span>
                  </label>
                )}
                <label className="magic-slider" title="Blend of the new color over the original">
                  <span>Strength</span>
                  <input
                    type="range"
                    min={0}
                    max={100}
                    value={Math.round(colorStrength * 100)}
                    onChange={(e) =>
                      commitRecolor({ strength: Number(e.target.value) / 100 })
                    }
                  />
                  <span className="magic-val">{Math.round(colorStrength * 100)}%</span>
                </label>
                <div className="magic-hint">
                  Brush (or box) the deep-blue area, pick a preset, then press
                  Recolor. The shift is instant and flicker-free.
                </div>
              </div>
            )}
              </>
            )}

            {/* ---- 2. Guidance: visible until the mask exists ---------- */}
            {!hasStrokes && (
              <div className="magic-hint">
                {mode === "rect"
                  ? "Drag a box around what you want gone."
                  : "Brush over the watermark, logo or object you want gone."}
              </div>
            )}

            {/* ---- 3. The primary action ------------------------------- */}
            <div className="magic-primary">
              <button
                type="button"
                className={`magic-btn primary ${advanced ? "" : "wide"}`}
                disabled={!hasStrokes}
                title={
                  operation === "recolor"
                    ? "Recolor the selected region in place (flicker-free)"
                    : "Remove the selected content and rebuild the background"
                }
                onClick={handleRemove}
              >
                <span className="magic-btn-glyph">✨</span>
                <span className="magic-btn-label">
                  {operation === "recolor"
                    ? "Recolor"
                    : advanced
                      ? "Remove"
                      : "Magic Remove"}
                  <small>
                    {operation === "recolor"
                      ? "shifts the color"
                      : advanced
                        ? trackObject
                          ? "tracks, then rebuilds"
                          : "rebuilds the background"
                        : modeSub}
                  </small>
                </span>
              </button>
              {advanced && (
                <button
                  type="button"
                  className="magic-btn secondary"
                  disabled={!hasStrokes || previewBusy}
                  title="Preview one frame before running the full removal"
                  onClick={handlePreview}
                >
                  <span className="magic-btn-glyph">👁</span>
                  <span className="magic-btn-label">
                    {previewBusy ? "Previewing…" : "Preview"}
                    <small>one frame</small>
                  </span>
                </button>
              )}
            </div>

            {/* ---- 4. Advanced: everything else, folded --------------- */}
            <button
              type="button"
              className={`magic-options-toggle ${advanced ? "open" : ""}`}
              aria-expanded={advanced}
              onClick={() => setAdvanced((a) => !a)}
            >
              <span className="caret">{advanced ? "▾" : "▸"}</span>
              Advanced
              {advancedMode ? (
                <span className="magic-badge">custom</span>
              ) : trackObject ? (
                <span className="magic-badge">tracking</span>
              ) : null}
              {/* Say what is behind the toggle, so "more control" is
                  discoverable instead of a mystery arrow. */}
              <span className="magic-options-sub">
                engine · feather · expand · strength · tracking · Recolor
              </span>
            </button>
            {advanced && (
              <div className="magic-advanced">
                {operation === "recolor" && (
                  <div className="magic-hint">
                    Recolor is a direct colour transform — there is no engine or
                    fine-tuning to set.
                  </div>
                )}
                {operation !== "recolor" && (
                  <>
                <div className="magic-advanced-head">
                  Fine-tune
                  <span>
                    {busy
                      ? "applying…"
                      : "changes apply automatically — the result re-renders for you"}
                  </span>
                </div>
                <label
                  className="magic-check"
                  title="Follow moving content by tracking the mask across the clip before removing"
                >
                  <input
                    type="checkbox"
                    checked={trackObject}
                    onChange={(e) => setTrackObject(e.target.checked)}
                  />
                  <span>Track object across clip</span>
                </label>
                <label className="magic-slider" title="Mask edge softness">
                  <span>Feather</span>
                  <input
                    type="range"
                    min={0}
                    max={40}
                    value={Math.round(
                      param("feather", params?.feather ?? 0.008) * 1000,
                    )}
                    onChange={(e) =>
                      setParam("feather", Number(e.target.value) / 1000)
                    }
                  />
                  <span className="magic-val">
                    {fmtPct(param("feather", params?.feather ?? 0.008))}
                  </span>
                </label>
                <label
                  className="magic-slider"
                  title="Grow the mask to catch fringes"
                >
                  <span>Expand</span>
                  <input
                    type="range"
                    min={0}
                    max={20}
                    value={Math.round(
                      param("expand", params?.expand ?? 0.01) * 1000,
                    )}
                    onChange={(e) =>
                      setParam("expand", Number(e.target.value) / 1000)
                    }
                  />
                  <span className="magic-val">
                    {fmtPct(param("expand", params?.expand ?? 0.01))}
                  </span>
                </label>
                {/* Always visible so the control is discoverable; only
                    meaningful once tracking is on, which the disabled state
                    and the "off" readout make explicit. */}
                <label
                  className="magic-slider"
                  title={
                    trackObject
                      ? "Search window & keyframe density for auto tracking — changing it re-tracks and re-applies"
                      : "Turn on 'Track object across clip' to use tracking accuracy"
                  }
                >
                  <span>Tracking</span>
                  <select
                    value={accuracy}
                    disabled={!trackObject}
                    onChange={(e) =>
                      setParam("trackingAccuracy", e.target.value)
                    }
                  >
                    <option value="low">Fast</option>
                    <option value="medium">Balanced</option>
                    <option value="high">Precise</option>
                  </select>
                  <span className="magic-val">{trackObject ? accLabel : "off"}</span>
                </label>
                <label
                  className="magic-slider"
                  title="Removal strength — blend of the reconstructed background"
                >
                  <span>Strength</span>
                  <input
                    type="range"
                    min={10}
                    max={100}
                    value={Math.round(
                      param("removalStrength", params?.removalStrength ?? 100),
                    )}
                    onChange={(e) =>
                      setParam("removalStrength", Number(e.target.value))
                    }
                  />
                  <span className="magic-val">
                    {Math.round(
                      param("removalStrength", params?.removalStrength ?? 100),
                    )}
                    %
                  </span>
                </label>
                  </>
                )}
                <button
                  type="button"
                  className="magic-btn danger sm"
                  disabled={!hasStrokes}
                  title="Clear the mask and any tracking"
                  onClick={() => {
                    strokesRef.current = [];
                    committedRef.current = "[]";
                    onCommit({ strokes: [], keyframes: [] });
                  }}
                >
                  Clear mask
                </button>
              </div>
            )}

            {/* ---- 5. Status line (single sink) ----------------------- */}
            {status ? <div className="magic-status">{status}</div> : null}
            {engineWarn && (
              <div className="magic-status warn">
                {runtimeMissing ? (
                  <>
                    <strong>AI runtime unavailable.</strong> This build was
                    compiled without the ONNX runtime, so the AI engine cannot
                    run here — installing the model will not help. Rebuild with
                    the AI feature enabled (it is on by default), or use the
                    Built-in (CPU) engine.
                  </>
                ) : (
                  <>
                    <strong>AI model not installed.</strong> {engineWarn}
                  </>
                )}
              </div>
            )}
            {busyDetail ? (
              <div className="magic-status detail">{busyDetail}</div>
            ) : null}
            {previewErr && (
              <div className="magic-status warn">{previewErr}</div>
            )}
            {installVerifyError && (
              <div className="magic-status warn">
                <strong>Model installed but not usable.</strong>{" "}
                {installVerifyError}
              </div>
            )}
          </>
        )}

        {/* ---- Engine / model strip: configuration lives at the BOTTOM,
                 out of the way of the actual work. Only relevant to the
                 Remove operation — a Recolor is a stateless transform and uses
                 no engine. ---- */}
        {advanced && operation !== "recolor" && (
        <div className="magic-enginebar">
          <span className="magic-enginebar-label">Restoration</span>
          <select
            className="magic-engine-select"
            value={restorationStrategy}
            title="Choose the sequence-level background restoration strategy"
            onChange={(e) => {
              const v = e.target.value;
              setRestorationStrategy(v);
              // Handing the engine choice to the user opts out of the simple
              // menu's preset, so the knobs they just moved are what runs.
              clearRemovalMode();
              onParamChange({ restorationStrategy: v });
            }}
          >
            <option value="blur">Stable blur — no flicker (recommended)</option>
            <option value="temporal-textured">Temporal (textured)</option>
            <option value="ai">AI single-frame</option>
            <option value="existing">Existing fallback</option>
          </select>
          <span className="magic-enginebar-label">Engine</span>
          <select
            className="magic-engine-select"
            value={engine}
            title="Reconstruction backend used when you press Remove or Preview"
            onChange={(e) => {
              const v = e.target.value;
              setEngine(v);
              clearRemovalMode();
              onParamChange({ engine: v });
            }}
          >
            {(engineStatus?.engines?.length
              ? engineStatus.engines
              : [
                  {
                    id: "lama",
                    label: "LaMa (AI)",
                    ready: false,
                    message: "",
                    downloadUrl: "",
                  },
                  {
                    id: "builtin_cpu",
                    label: "Built-in (CPU)",
                    ready: true,
                    message: "",
                    downloadUrl: "",
                  },
                ]
            ).map((en) => (
              <option key={en.id} value={en.id} disabled={!en.ready}>
                {en.label}
                {en.ready ? "" : " — not installed"}
              </option>
            ))}
          </select>
          {selectedEngine?.ready ? (
            <span className="magic-engine-chip ok" title="Ready to run">
              ✓
            </span>
          ) : null}
          {/* Install affordance. Three distinct states, and "Install" is only
              ever shown when the model is genuinely absent — never as a blind
              re-run over weights that are already on disk:
                • downloading  → disabled progress read-out
                • ready        → a passive "✓ ready" chip + an explicit,
                                 confirm-gated "Reinstall" escape hatch
                • not ready    → the install action itself */}
          {modelBusy ? (
            <button type="button" className="magic-btn install" disabled>
              ⬇ Installing…
            </button>
          ) : lamaEngine?.ready ? (
            confirmReinstall ? (
              <span className="magic-reinstall-confirm">
                <button
                  type="button"
                  className="magic-btn install"
                  title="Discard the installed weights and download the model again"
                  onClick={() => {
                    setConfirmReinstall(false);
                    setInstallVerifyError(null);
                    setShowInstall(true);
                  }}
                >
                  Download again
                </button>
                <button
                  type="button"
                  className="magic-btn"
                  onClick={() => setConfirmReinstall(false)}
                >
                  Cancel
                </button>
              </span>
            ) : (
              <>
                <span
                  className="magic-engine-chip ok"
                  title="The AI model is installed and ready"
                >
                  ✓ AI model
                </span>
                <button
                  type="button"
                  className="magic-btn"
                  title="Re-download the AI model (~200 MB)"
                  onClick={() => setConfirmReinstall(true)}
                >
                  Reinstall
                </button>
              </>
            )
          ) : runtimeMissing ? (
            // No ONNX runtime in this binary — weights would be useless. Say so
            // instead of offering a download that cannot possibly help.
            <span
              className="magic-engine-chip warn"
              title="This build was compiled without the AI runtime"
            >
              AI runtime unavailable
            </span>
          ) : (
            <button
              type="button"
              className="magic-btn install"
              onClick={() => {
                setInstallVerifyError(null);
                setShowInstall(true);
              }}
              title={
                canOneClickInstall
                  ? "Download the AI model now"
                  : "Choose a source to download the AI model"
              }
            >
              ⤓ Install AI model
            </button>
          )}
          <button
            type="button"
            className={`magic-enginebar-info ${showInfo ? "active" : ""}`}
            title="Re-check the AI model on disk and show engine details"
            aria-expanded={showInfo}
            onClick={() => {
              setShowInfo((v) => !v);
              // Re-validate on every open: cheap, and it means a model that
              // was placed on disk out-of-band is picked up without a restart.
              refreshEngineStatus().then((lama) => {
                if (lama?.ready) setInstallVerifyError(null);
              });
            }}
          >
            ⓘ
          </button>
        </div>
        )}
        {/* Model download is a long, invisible-feeling job (~200 MB). Keep a
            dedicated progress block in the panel so it reads clearly after the
            dialog is dismissed — with a phase, percent and live size. */}
        {modelBusy && operation !== "recolor" ? (
          <div className="magic-modelbar" role="status" aria-live="polite">
            <div className="magic-modelbar-row">
              <span className="magic-modelbar-title">
                {modelProgress?.phase === "connecting"
                  ? "⬇ Connecting…"
                  : modelProgress?.phase === "verifying"
                    ? "Verifying model…"
                    : "⬇ Downloading AI model"}
              </span>
              <span className="magic-modelbar-text">
                {modelProgress?.total
                  ? `${Math.round(modelPct)}%`
                  : modelProgress?.downloaded
                    ? `${(modelProgress.downloaded / 1024 / 1024).toFixed(1)} MB`
                    : "…"}
              </span>
            </div>
            <div
              className={`magic-progress ${modelProgress?.phase === "connecting" ? "indeterminate" : ""}`}
            >
              <div
                className="magic-progress-fill"
                style={{ width: `${modelPct}%` }}
              />
            </div>
            {modelProgress?.total ? (
              <div className="magic-modelbar-sub">
                {(modelProgress.downloaded / 1024 / 1024).toFixed(1)} MB /{" "}
                {(modelProgress.total / 1024 / 1024).toFixed(1)} MB
              </div>
            ) : null}
          </div>
        ) : null}
        {advanced && showInfo && operation !== "recolor" && (
          <div className="magic-engine-info">
            {engineStatus ? (
              <>
                {engineStatus.engines.map((en) => (
                  <div key={en.id} className="magic-engine-info-row">
                    <span className={`dot ${en.ready ? "ok" : "warn"}`} />
                    <span className="name">{en.label}</span>
                    <span className="state">
                      {en.ready ? "ready" : en.message}
                    </span>
                  </div>
                ))}
                <div className="magic-engine-info-row">
                  <span className="dot" />
                  <span className="name">Model folder</span>
                  <code className="path">{engineStatus.modelDir}</code>
                </div>
                {engineStatus.settings ? (
                  <div className="magic-engine-info-row">
                    <span className="dot" />
                    <span className="name">CPU budget</span>
                    <span className="state">{engineStatus.settings}</span>
                  </div>
                ) : null}
              </>
            ) : (
              <div className="magic-engine-info-row">
                <span className="state">Engine status unavailable.</span>
              </div>
            )}
          </div>
        )}
        {previewUrl && (
          <div className="magic-preview">
            <img src={previewUrl} alt="Magic Remove preview" />
            <button
              type="button"
              className="magic-btn"
              onClick={() => setPreviewUrl(null)}
            >
              Close preview
            </button>
          </div>
        )}
        <ModelInstallDialog
          open={showInstall}
          kind="lama"
          defaultUrl={installUrl}
          alreadyInstalled={!!lamaEngine?.ready}
          onClose={() => setShowInstall(false)}
          onInstalled={() => {
            setShowInstall(false);
            // Refresh availability from disk (not from the event payload) so
            // LaMa only becomes the default engine when the weights really
            // load — a `done` event on a truncated file must not claim success.
            refreshEngineStatus().then((lama) => {
              if (lama?.ready) {
                setInstallVerifyError(null);
                setEngine("lama");
                onParamChange({ engine: "lama" });
              } else if (lama) {
                setInstallVerifyError(
                  lama.message ||
                    "The model file did not pass validation. Try installing again.",
                );
              }
            });
          }}
        />
      </div>
    </>
  );
}
