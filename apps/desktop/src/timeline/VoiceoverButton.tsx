import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./VoiceoverButton.css";

type Props = {
  /** Called with the saved recording's file path and the timeline position
   * where the take STARTED, so it is placed back at that same spot. */
  onSaved: (path: string, startAt: number) => void;
  onStatus: (message: string) => void;
  /** Reads the live playhead — captured when the take actually begins. */
  getPlayhead: () => number;
  /** Notifies the timeline so it can show the live recording region. */
  onRecordingChange?: (recording: boolean) => void;
};

/**
 * One-click voiceover: records from the default microphone, saves the take
 * next to the app cache, then hands the file path to the timeline.
 */
export function VoiceoverButton({
  onSaved,
  onStatus,
  getPlayhead,
  onRecordingChange,
}: Props) {
  const [recording, setRecording] = useState(false);
  const [seconds, setSeconds] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const recorderRef = useRef<MediaRecorder | null>(null);
  const streamRef = useRef<MediaStream | null>(null);
  const chunksRef = useRef<Blob[]>([]);
  const timerRef = useRef(0);
  const cancelledRef = useRef(false);
  /** Playhead position captured the moment this take began. The clip must
   * land there — NOT wherever the playhead drifted by the time the user
   * presses stop (playback/scrubbing during a take moves it). */
  const startAtRef = useRef(0);
  const startingRef = useRef(false);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    return () => {
      window.clearInterval(timerRef.current);
      if (recorderRef.current && recorderRef.current.state !== "inactive") {
        try {
          recorderRef.current.stop();
        } catch {
          /* ignore */
        }
      }
      streamRef.current?.getTracks().forEach((t) => t.stop());
      onRecordingChange?.(false);
    };
  }, [onRecordingChange]);

  async function start() {
    if (startingRef.current || recording || saving) return;
    startingRef.current = true;
    setError(null);
    cancelledRef.current = false;
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      streamRef.current = stream;
      chunksRef.current = [];
      const mime = MediaRecorder.isTypeSupported("audio/webm;codecs=opus")
        ? "audio/webm;codecs=opus"
        : MediaRecorder.isTypeSupported("audio/webm")
          ? "audio/webm"
          : "";
      const recorder = mime
        ? new MediaRecorder(stream, { mimeType: mime })
        : new MediaRecorder(stream);
      recorder.ondataavailable = (e) => {
        if (e.data.size > 0) chunksRef.current.push(e.data);
      };
      recorder.onstop = () => void finish();
      recorderRef.current = recorder;
      recorder.start(250);
      // Capture where the take begins NOW — after permission prompts and any
      // playback that happened while the picker was open.
      startAtRef.current = getPlayhead();
      setSeconds(0);
      timerRef.current = window.setInterval(
        () => setSeconds((s) => s + 1),
        1000,
      );
      setRecording(true);
      onRecordingChange?.(true);
    } catch (e) {
      setError("Microphone unavailable — check browser/OS permission.");
      onRecordingChange?.(false);
      onStatus(String(e));
    } finally {
      startingRef.current = false;
    }
  }

  function stop(cancel: boolean) {
    cancelledRef.current = cancel;
    window.clearInterval(timerRef.current);
    setRecording(false);
    if (!cancel) setSaving(true);
    onRecordingChange?.(false);
    if (recorderRef.current && recorderRef.current.state !== "inactive") {
      try {
        recorderRef.current.stop();
      } catch {
        /* already stopped */
      }
    }
    streamRef.current?.getTracks().forEach((t) => t.stop());
    streamRef.current = null;
  }

  async function finish() {
    const blob = new Blob(chunksRef.current, { type: "audio/webm" });
    chunksRef.current = [];
    if (cancelledRef.current || blob.size === 0) {
      setSaving(false);
      onStatus(
        cancelledRef.current ? "Voiceover discarded" : "Voiceover was empty",
      );
      return;
    }
    try {
      const bytes = Array.from(new Uint8Array(await blob.arrayBuffer()));
      const path = await invoke<string>("save_voiceover", {
        bytes,
        ext: "webm",
      });
      onSaved(path, startAtRef.current);
    } catch (e) {
      setError(String(e));
      onStatus(String(e));
    } finally {
      setSaving(false);
    }
  }

  if (recording) {
    return (
      <div className="vo-recording" role="status">
        <span className="vo-dot" aria-hidden />
        <span className="vo-timer">
          REC {String(Math.floor(seconds / 60)).padStart(2, "0")}:
          {String(seconds % 60).padStart(2, "0")}
        </span>
        <button
          type="button"
          className="vo-btn stop"
          title="Stop and add to timeline"
          onClick={() => stop(false)}
        >
          ■
        </button>
        <button
          type="button"
          className="vo-btn cancel"
          title="Discard recording"
          onClick={() => stop(true)}
        >
          ×
        </button>
      </div>
    );
  }

  return (
    <button
      type="button"
      className="vo-btn start"
      title="Record voiceover from microphone (added at playhead)"
      onClick={() => void start()}
    >
      🎙 Voiceover
      {error && (
        <span className="vo-error" title={error}>
          !
        </span>
      )}
    </button>
  );
}
