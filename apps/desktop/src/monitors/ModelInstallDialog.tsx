/**
 * ModelInstallDialog — the "popup screen" for fetching the AI model.
 *
 * The editor never bundles weights and never downloads from a built-in URL.
 * Instead, when a model is missing the user opens this dialog and either:
 *   * pastes a URL they trust and hits Download, or
 *   * browses for a local `.onnx` they already have.
 *
 * While a download runs they get Resume / Pause / Delete control. The download
 * is resumable (HTTP Range) so Pause keeps the partial and Resume continues,
 * and Delete cancels and removes everything. If `defaultUrl` is supplied (e.g.
 * from the `YX_LAMA_MODEL_URL` env on a managed deployment) the download can
 * auto-start the moment the dialog appears.
 */
import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { open as openDialog } from "@tauri-apps/plugin-dialog";

export type ModelDownloadPhase =
  | "idle"
  | "connecting"
  | "downloading"
  | "paused"
  | "verifying"
  | "done"
  | "error"
  | "deleted";

type ModelDownloadProgress = {
  kind: string;
  phase: ModelDownloadPhase;
  downloaded: number;
  total: number | null;
  message: string;
};

type Props = {
  open: boolean;
  /** Model family to install (only "lama" today). */
  kind?: string;
  /** Optional prefilled URL. When set, the dialog auto-starts the download. */
  defaultUrl?: string;
  /**
   * True when the model is already verified on disk. The dialog then opens in
   * a passive "already installed" state instead of auto-starting a transfer —
   * so a stray open can never silently re-fetch ~200 MB.
   */
  alreadyInstalled?: boolean;
  onClose: () => void;
  /** Called after a successful install (download or local copy). */
  onInstalled?: () => void;
};

function formatBytes(n: number): string {
  if (!n) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  const i = Math.min(
    units.length - 1,
    Math.floor(Math.log(n) / Math.log(1024)),
  );
  return `${(n / 1024 ** i).toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

/** Coarse remaining time — "2m 10s" / "45s". Deliberately rounded: a
 * jumping seconds counter reads as broken. */
function formatDuration(sec: number): string {
  const s = Math.max(1, Math.round(sec));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const r = s % 60;
  if (m < 60) return r ? `${m}m ${r}s` : `${m}m`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m`;
}

function phaseLabel(p: ModelDownloadPhase): string {
  switch (p) {
    case "connecting":
      return "Connecting…";
    case "downloading":
      return "Downloading…";
    case "paused":
      return "Paused";
    case "verifying":
      return "Verifying…";
    case "done":
      return "Installed";
    case "error":
      return "Failed";
    case "deleted":
      return "Removed";
    default:
      return "Ready";
  }
}

export function ModelInstallDialog({
  open,
  kind = "lama",
  defaultUrl = "",
  alreadyInstalled = false,
  onClose,
  onInstalled,
}: Props) {
  const [url, setUrl] = useState(defaultUrl);
  const [progress, setProgress] = useState<ModelDownloadProgress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  /** Set when the backend reports the model is already on disk. Suppresses the
   * auto-start so opening the dialog over an installed model is inert until
   * the user explicitly asks for a re-download. */
  const [alreadyHave, setAlreadyHave] = useState(alreadyInstalled);
  /** Guards the auto-start so it fires once per open. */
  const autoStarted = useRef(false);
  /** Set the moment we've asked the backend to start. Any event we then
   * receive is authoritative — a late `setProgress(null)` from the open-reset
   * must never clobber a live download (that is what left the dialog stuck on
   * the URL form while a fetch ran invisibly in the background). */
  const startedRef = useRef(false);
  /** Rolling throughput sample for the speed / ETA readout. */
  const rateSampleRef = useRef<{ at: number; bytes: number } | null>(null);

  // Reset transient state the moment the dialog opens. This runs BEFORE the
  // auto-start effect below, so the `start()` call that follows always sees a
  // clean slate and the backend guard ("already in progress") can't trip on
  // stale UI state.
  useEffect(() => {
    if (!open) return;
    setError(null);
    setProgress(null);
    setBusy(false);
    setUrl(defaultUrl);
    setAlreadyHave(alreadyInstalled);
    autoStarted.current = false;
    startedRef.current = false;
    rateSampleRef.current = null;
  }, [open, defaultUrl, alreadyInstalled]);

  // Subscribe to progress events while open. Mounted independently of the
  // reset effect so the listener is attached before `start()` is ever called —
  // otherwise the very first `connecting`/`downloading` events are emitted
  // into the void and the UI never leaves the idle form.
  useEffect(() => {
    if (!open) return;
    let unlisten: UnlistenFn | undefined;
    let alive = true;
    listen<ModelDownloadProgress>("magic-model-progress", (e) => {
      if (e.payload.kind !== kind) return;
      if (!alive) return;
      // Once a download has been kicked off, ignore the idle/paused echoes
      // that can arrive from a previous run.
      if (!startedRef.current && e.payload.phase === "idle") return;
      startedRef.current = true;
      setProgress(e.payload);
      if (e.payload.phase === "done") {
        setBusy(false);
        // The backend short-circuits to `done` when the weights are already
        // present. Reflect that in the dialog so the copy reads "already
        // installed" rather than implying a fresh ~200 MB transfer happened.
        setAlreadyHave(true);
        onInstalled?.();
      } else if (
        e.payload.phase === "error" ||
        e.payload.phase === "deleted" ||
        e.payload.phase === "paused"
      ) {
        setBusy(false);
      } else {
        // connecting / downloading / verifying — a fetch is genuinely running.
        setBusy(true);
      }
    })
      .then((u) => {
        unlisten = u;
      })
      .catch(() => {});
    return () => {
      alive = false;
      unlisten?.();
    };
  }, [open, kind, onInstalled]);

  // One-click install: when a source URL is known (operator-configured mirror
  // or a URL the user prefilled), start downloading the instant the dialog
  // opens — the progress bar takes over from there. Skipped entirely when the
  // model is already on disk, so opening the dialog can never re-fetch it.
  useEffect(() => {
    if (open && defaultUrl && !alreadyHave && !autoStarted.current) {
      autoStarted.current = true;
      setUrl(defaultUrl);
      void start(defaultUrl);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, defaultUrl, alreadyHave]);

  // If the dialog is opened while a download is already running (the user
  // closed it earlier and reopened it), adopt that live job instead of
  // showing a fresh idle form.
  useEffect(() => {
    if (!open) return;
    let alive = true;
    invoke<ModelDownloadProgress | null>("magic_model_status", { kind })
      .then((s) => {
        if (!alive) return;
        if (s && s.phase && s.phase !== "idle" && s.phase !== "deleted") {
          startedRef.current = true;
          setProgress(s);
          setBusy(
            s.phase === "connecting" ||
              s.phase === "downloading" ||
              s.phase === "verifying",
          );
        }
      })
      .catch(() => {
        /* status is best-effort — the event stream is the source of truth */
      });
    return () => {
      alive = false;
    };
  }, [open, kind]);

  // Escape closes the dialog. An in-flight download keeps running in the
  // background (the backend owns it), so closing is always safe — the panel's
  // Install button keeps showing live progress after the dialog is gone.
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  /** Start the download. `overrideUrl` lets the auto-start path pass the URL
   * directly without waiting for the `setUrl` state commit. */
  async function start(overrideUrl?: string) {
    const target = overrideUrl ?? url;
    if (!target) {
      setError(
        "No model source is configured. Enter a URL you trust, or browse for a local file.",
      );
      return;
    }
    setError(null);
    setBusy(true);
    // Mark the run before the invoke: the backend emits its first event almost
    // immediately, and the listener must treat it as authoritative rather than
    // as a stray echo.
    startedRef.current = true;
    rateSampleRef.current = null;
    setProgress({
      kind,
      phase: "connecting",
      downloaded: 0,
      total: null,
      message: "Starting download…",
    });
    try {
      await invoke("magic_model_download", { url: target, kind });
    } catch (e) {
      // "already in progress" means a previous run is still live — adopt it
      // instead of surfacing a confusing error.
      const msg = typeof e === "string" ? e : "Failed to start the download.";
      if (msg.toLowerCase().includes("already in progress")) {
        try {
          const s = await invoke<ModelDownloadProgress | null>(
            "magic_model_status",
            { kind },
          );
          if (s && s.phase !== "idle") {
            setProgress(s);
            setBusy(true);
            return;
          }
        } catch {
          /* fall through to the error path */
        }
      }
      setError(msg);
      setProgress(null);
      setBusy(false);
      startedRef.current = false;
    }
  }

  async function pickLocal() {
    const selected = await openDialog({
      filters: [{ name: "ONNX model", extensions: ["onnx"] }],
    });
    if (typeof selected === "string") {
      setError(null);
      setBusy(true);
      try {
        await invoke("magic_model_install_local", { path: selected, kind });
        setProgress({
          kind,
          phase: "done",
          downloaded: 0,
          total: null,
          message: "Installed from local file.",
        });
        setBusy(false);
        onInstalled?.();
      } catch (e) {
        setError(
          typeof e === "string" ? e : "Failed to install the local file.",
        );
        setBusy(false);
      }
    }
  }

  function pause() {
    void invoke("magic_model_pause", { kind });
  }
  function resume() {
    void invoke("magic_model_resume", { kind });
  }
  function del() {
    void invoke("magic_model_delete", { kind });
  }

  if (!open) return null;

  const phase: ModelDownloadPhase = progress?.phase ?? "idle";
  const pct =
    progress && progress.total
      ? Math.min(100, (progress.downloaded / progress.total) * 100)
      : phase === "done"
        ? 100
        : 0;

  // Transfer rate + remaining-time estimate, derived from consecutive byte
  // counts. Without these an ~200 MB fetch gives no sense of whether it is
  // moving at all — the single most common "is it frozen?" complaint.
  let speed: string | null = null;
  let eta: string | null = null;
  const sample = rateSampleRef.current;
  if (phase === "downloading" && progress && progress.downloaded > 0) {
    const now = Date.now();
    if (!sample || now - sample.at > 1200) {
      rateSampleRef.current = { at: now, bytes: progress.downloaded };
    } else if (sample && now - sample.at > 400) {
      const dBytes = progress.downloaded - sample.bytes;
      const dSec = (now - sample.at) / 1000;
      if (dBytes > 0 && dSec > 0) {
        const bps = dBytes / dSec;
        speed = `${formatBytes(bps)}/s`;
        if (progress.total) {
          const remain = (progress.total - progress.downloaded) / bps;
          if (remain > 1 && Number.isFinite(remain))
            eta = `${formatDuration(remain)} left`;
        }
      }
    }
  }

  const showUrlRow = (phase === "idle" || phase === "error") && !alreadyHave;
  const showDownloadActions =
    (phase === "idle" || phase === "error") && !alreadyHave;
  const showPauseActions = phase === "downloading" || phase === "connecting";
  const showResumeActions = phase === "paused";
  // `alreadyHave` with no live job: the only sensible action is to close, or
  // deliberately opt into a re-download.
  const showClose =
    phase === "done" ||
    phase === "deleted" ||
    (alreadyHave && phase === "idle");

  return (
    <div className="model-install-backdrop" onPointerDown={onClose}>
      <div
        className="model-install-modal"
        onPointerDown={(e) => e.stopPropagation()}
        role="dialog"
        aria-modal="true"
      >
        <div className="model-install-head">
          <h3>Install AI model</h3>
          <button
            type="button"
            className="model-install-close"
            aria-label="Close"
            title="Close — a running download keeps going in the background"
            onClick={onClose}
          >
            ✕
          </button>
        </div>
        <p className="model-install-sub">
          {alreadyHave && phase === "idle"
            ? "The AI model is already installed and ready. Re-downloading is only needed if the file on disk was removed or looks damaged."
            : phase === "idle" || phase === "error"
              ? defaultUrl
                ? "The AI model is not bundled. Press Download to fetch it (~200 MB, one time). Nothing is uploaded — this only fetches the model file."
                : "The AI model is not bundled. Supply a source you trust — the app never downloads from a built-in address and never uploads anything."
              : phase === "done"
                ? "Installed. Magic Remove can now use the AI engine."
                : phase === "deleted"
                  ? "Download removed."
                  : "Fetching the AI model (~200 MB, one time). Nothing is uploaded — this only fetches the model file."}
        </p>

        {alreadyHave && phase === "idle" ? (
          <div className="model-install-ready" role="status">
            <span className="model-install-ready-mark">✓</span>
            <span>AI model ready</span>
          </div>
        ) : null}

        {showUrlRow && (
          <label className="model-install-url">
            <span>Model URL</span>
            <input
              type="text"
              value={url}
              placeholder="https://your-trusted-source/lama.onnx"
              disabled={busy}
              onChange={(e) => setUrl(e.target.value)}
            />
          </label>
        )}

        <div className="model-install-actions">
          {showDownloadActions && (
            <>
              <button
                className="btn primary"
                onClick={() => void start()}
                disabled={busy || !url}
              >
                Download
              </button>
              <button
                className="btn"
                onClick={() => void pickLocal()}
                disabled={busy}
              >
                Browse local file…
              </button>
            </>
          )}
          {showPauseActions && (
            <>
              <button className="btn" onClick={pause}>
                Pause
              </button>
              <button className="btn danger" onClick={del}>
                Delete
              </button>
            </>
          )}
          {showResumeActions && (
            <>
              <button className="btn primary" onClick={resume}>
                Resume
              </button>
              <button className="btn danger" onClick={del}>
                Delete
              </button>
            </>
          )}
          {showClose && (
            <>
              <button className="btn primary" onClick={onClose}>
                Close
              </button>
              {alreadyHave && phase === "idle" && defaultUrl ? (
                <button
                  className="btn danger"
                  onClick={() => {
                    // Deliberate opt-in: reveal the URL row and let the user
                    // press Download. This is the only path that re-fetches an
                    // installed model.
                    setAlreadyHave(false);
                  }}
                >
                  Re-download anyway
                </button>
              ) : null}
            </>
          )}
        </div>

        {/* Progress is shown for every non-idle phase, including `connecting` —
            otherwise the dialog looks frozen for the seconds it takes to open
            the connection and negotiate the Range request. */}
        {progress && phase !== "idle" && (
          <div className="model-install-progress">
            <div
              className={`model-progress ${phase === "connecting" ? "indeterminate" : ""}`}
              role="progressbar"
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={
                phase === "connecting" ? undefined : Math.round(pct)
              }
              aria-label="AI model download"
            >
              <div
                className="model-progress-fill"
                style={{ width: `${pct}%` }}
              />
            </div>
            <div className="model-install-meta">
              <span>{phaseLabel(phase)}</span>
              <span>
                {progress.total
                  ? `${formatBytes(progress.downloaded)} / ${formatBytes(progress.total)}`
                  : progress.downloaded > 0
                    ? formatBytes(progress.downloaded)
                    : ""}
              </span>
            </div>
            <div className="model-install-stats">
              <span>{progress.total ? `${Math.round(pct)}%` : "—"}</span>
              {speed ? <span>{speed}</span> : null}
              {eta ? <span>{eta}</span> : null}
            </div>
            {progress.message ? (
              <div className="model-install-msg">{progress.message}</div>
            ) : null}
          </div>
        )}

        {error ? <div className="model-install-error">{error}</div> : null}

        {busy ? (
          <p className="model-install-note">
            You can close this window — the download keeps running in the
            background and the panel shows its progress.
          </p>
        ) : null}
      </div>
    </div>
  );
}
