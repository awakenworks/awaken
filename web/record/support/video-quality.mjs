// One media fact/acceptance owner for capture and publication. Execution
// deadlines belong to their process adapters, never to the measured MP4.
export const VIDEO_QUALITY_FLOOR = Object.freeze({
  codec: "h264", profile: "High", width: 1920, height: 1200,
  pixel_format: "yuv420p", fps: 30,
});

// One timing owner for the on-screen caption, VTT/SRT cue, and final MP4 gate.
// Leave enough time to read a cue while locating the corresponding UI evidence.
// The previous 20 characters/sec floor rushed long first-viewer story beats.
export const CAPTION_MAX_CPS = 17;
const MIN_CAPTION_MS = 2200;

export function captionDuration(text, holdMs) {
  if (typeof text !== "string" || !text.trim()) throw new TypeError("caption text is required");
  if (holdMs !== undefined && (!Number.isFinite(holdMs) || holdMs < 0)) {
    throw new TypeError("caption hold must be finite and nonnegative");
  }
  return Math.max(MIN_CAPTION_MS, holdMs ?? 0, Math.ceil([...text].length * 1000 / CAPTION_MAX_CPS));
}

/** One distance-aware duration for the existing CSS cursor transition. */
export function cursorMoveDuration(distance) {
  if (!Number.isFinite(distance) || distance < 0) throw new TypeError("invalid cursor distance");
  return distance < 1 ? 0 : Math.min(1000, Math.max(320, Math.round(240 + distance * 0.65)));
}

/** Only explicit detail setup may be omitted; narration/stream claims stay. */
export function editorialDetailCut(start, end, changedCaptions, changedPreviews) {
  if (![start, end].every(Number.isFinite) || start < 0 || end < start
    || changedCaptions !== 0 || changedPreviews !== 0) {
    throw new Error("editorial detail cuts cannot remove captions or observed model output");
  }
  return { start_ms: start, end_ms: end };
}

/** Keep the inherited first/last waiting beats, excluding every observed live
 * text interval (plus a small paint margin) from the middle cut. */
export function runtimeWaitCuts(start, end, previews = []) {
  if (![start, end].every(Number.isFinite) || end < start) throw new TypeError("invalid runtime interval");
  let cuts = end - start > 8000 ? [{ start_ms: start + 4000, end_ms: end - 2000 }] : [];
  for (const preview of previews) {
    if (![preview.start_ms, preview.end_ms].every(Number.isFinite) || preview.end_ms < preview.start_ms) {
      throw new TypeError("invalid preview interval");
    }
    const left = preview.start_ms - 200, right = preview.end_ms + 200;
    cuts = cuts.flatMap((cut) => {
      if (right <= cut.start_ms || left >= cut.end_ms) return [cut];
      return [
        ...(left > cut.start_ms ? [{ start_ms: cut.start_ms, end_ms: left }] : []),
        ...(right < cut.end_ms ? [{ start_ms: right, end_ms: cut.end_ms }] : []),
      ];
    });
  }
  return cuts;
}

/** A whole answer arriving in one paint is not visible progressive output. */
export function hasVisibleStreamGrowth(previews) {
  return previews.some(({ samples }) => samples.length >= 2
    && samples.at(-1).characters >= 120
    && samples.at(-1).characters > samples[0].characters
    && samples.at(-1).at_ms - samples[0].at_ms >= 200);
}

/** Observe the actual product's painted preview. Never insert text or replay a
 * completed answer. The recorder owns measurement only, not stream state. */
export async function observeLivePreview(page, origin) {
  await page.evaluate((startedAt) => {
    if (window.__awakenRecordingPreview) throw new Error("a preview observation is already active");
    const observations = [], active = new Map(), nodeIds = new WeakMap();
    let nextNodeId = 0;
    const state = { observations, frame: 0 };
    const sample = () => {
      const now = Date.now() - startedAt;
      const visible = new Set();
      const nodes = [...document.querySelectorAll(".transcript-live-preview[data-event-id]")];
      // Draft/publication tests use the existing AI SDK and AG-UI busy logs.
      // Observe their actual last assistant body; a DOM measurement identity
      // is local to this capture and never substitutes for a durable Event id.
      for (const log of document.querySelectorAll('.agent-preview-conversation:not([hidden]) [role="log"][aria-busy="true"]')) {
        const bodies = log.querySelectorAll('[data-role="assistant"] .ui-chat-message__body');
        const node = bodies[bodies.length - 1];
        if (node) nodes.push(node);
      }
      for (const node of nodes) {
        if (!node.getClientRects().length) continue;
        const bounds = node.getBoundingClientRect();
        if (bounds.bottom <= 0 || bounds.top >= innerHeight || bounds.right <= 0 || bounds.left >= innerWidth) continue;
        const text = node.textContent?.trim() ?? "";
        if (!text) continue;
        if (!nodeIds.has(node)) nodeIds.set(node, `painted-preview-${++nextNodeId}`);
        const logicalText = node.querySelector("[data-preview-text-id]")?.getAttribute("data-preview-text-id");
        const id = logicalText ?? node.getAttribute("data-event-id") ?? nodeIds.get(node);
        visible.add(id);
        let current = active.get(id);
        if (!current) {
          const observation = { event_id: id, start_ms: now, end_ms: now, samples: [] };
          observations.push(observation);
          current = { observation, text: "" };
          active.set(id, current);
        }
        current.observation.end_ms = now;
        if (text !== current.text) {
          current.observation.samples.push({ at_ms: now, characters: text.length });
          current.text = text;
        }
      }
      for (const [id, current] of active) {
        if (!visible.has(id)) { current.observation.end_ms = now; active.delete(id); }
      }
      state.frame = requestAnimationFrame(sample);
    };
    window.__awakenRecordingPreview = state;
    state.frame = requestAnimationFrame(sample);
  }, origin);
  let result;
  return () => result ??= page.evaluate(() => {
    const state = window.__awakenRecordingPreview;
    if (!state) throw new Error("the page lost its live preview observation");
    cancelAnimationFrame(state.frame);
    delete window.__awakenRecordingPreview;
    return state.observations;
  });
}

export function videoProbeArgs(path) {
  return ["-v", "error", "-select_streams", "v:0", "-show_entries",
    "stream=codec_name,profile,width,height,pix_fmt,avg_frame_rate", "-show_entries",
    "format=duration,size", "-of", "json", path];
}

export function inspectVideoProbe(probe, captions = []) {
  const stream = probe?.streams?.[0] ?? {};
  const [n, d] = String(stream.avg_frame_rate ?? "0/1").split("/").map(Number);
  const quality = {
    codec: stream.codec_name, profile: stream.profile, width: stream.width, height: stream.height,
    pixel_format: stream.pix_fmt, fps: d ? n / d : 0,
    duration_seconds: Number(probe?.format?.duration ?? 0), bytes: Number(probe?.format?.size ?? 0),
  };
  const floor = VIDEO_QUALITY_FLOOR;
  const defects = Object.keys(floor).flatMap((field) => {
    const valid = field === "fps" ? Number.isFinite(quality.fps) && Math.abs(quality.fps - floor.fps) < 0.01
      : quality[field] === floor[field];
    return valid ? [] : [`${field}=${quality[field]}`];
  });
  if (!Number.isFinite(quality.duration_seconds) || quality.duration_seconds <= 0) defects.push(`duration=${quality.duration_seconds}`);
  if (!Array.isArray(captions) || captions.some((caption) => !Number.isFinite(caption?.start_ms)
    || !Number.isFinite(caption?.end_ms) || caption.start_ms < 0 || caption.end_ms <= caption.start_ms)) {
    defects.push("invalid caption timeline");
  } else {
    if (captions.some((caption) => typeof caption.text !== "string" || !caption.text.trim())) {
      defects.push("invalid caption text");
    } else if (captions.some((caption) => [...caption.text].length * 1000
      > CAPTION_MAX_CPS * (caption.end_ms - caption.start_ms))) {
      defects.push(`caption reading speed exceeds ${CAPTION_MAX_CPS} characters/sec`);
    }
    if (captions.some((caption, index) => index > 0 && caption.start_ms < captions[index - 1].end_ms)) {
      defects.push("caption cues overlap");
    }
    if (Math.max(0, ...captions.map((caption) => caption.end_ms)) > quality.duration_seconds * 1000) {
      defects.push(`captions exceed video duration (${quality.duration_seconds * 1000}ms)`);
    }
  }
  return { quality, defects };
}
