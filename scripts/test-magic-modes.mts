/**
 * Behavioural regression test for the "Magic Removal" one-click menu.
 *
 * The feature's promise to the user is small and specific: three choices, one
 * button, and the choice they made is what actually runs. That promise spans
 * two languages — the panel writes `removalMode`, the Rust engine expands it
 * into an engine + restoration strategy — so the interesting failures are all
 * *parity* failures, not crashes:
 *
 *   1. THE MENU IS EXACTLY THREE OPTIONS. A fourth silently appearing is a
 *      product regression even though nothing throws.
 *   2. EACH OPTION RESOLVES TO THE SAME PLAN THE RUST ENGINE DERIVES. The
 *      pairs asserted here are duplicated verbatim from
 *      `removal_mode_resolution_table` in crates/yx-media/src/magic.rs. If the
 *      two ever disagree, the panel describes a render the engine does not
 *      perform.
 *   3. "SMART BLUR" IS ALWAYS MODEL-FREE. It is the option that must work on a
 *      fresh install with no download, so its plan may not depend on whether
 *      the AI model happens to be installed.
 *   4. THE CHOICE IS PART OF THE RENDER KEY. Changing it must invalidate a
 *      stored sidecar instead of silently replaying the previous result.
 *
 *     npm run test:js
 *
 * `effects.ts` has no DOM or React dependencies, so Node's built-in type
 * stripping is enough — no bundler, no dependencies.
 */
const effectsUrl =
  process.argv[2] ??
  new URL("../apps/desktop/src/effects/effects.ts", import.meta.url).href;

const {
  MAGIC_MANUAL_RENDER_KEYS,
  MAGIC_REAPPLY_KEYS,
  MAGIC_REMOVAL_MODES,
  MAGIC_RENDER_KEYS,
  defaultParams,
  isAdvancedMagicMode,
  magicRenderKey,
  normalizeRemovalMode,
  resolveRemovalMode,
  touchesMagicRender,
} = await import(effectsUrl);

let failures = 0;
function check(name: string, ok: boolean, detail = "") {
  if (ok) {
    console.log(`  PASS  ${name}`);
  } else {
    failures++;
    console.log(`  FAIL  ${name}${detail ? ` — ${detail}` : ""}`);
  }
}

/* ------------------------------------------------------------------ */
/* 1. The menu is exactly the three options the brief asked for        */
/* ------------------------------------------------------------------ */
{
  console.log("\n[1] the menu offers exactly auto / blur / ai");
  const ids = MAGIC_REMOVAL_MODES.map((m: { id: string }) => m.id);
  check("exactly three options", ids.length === 3, `got ${ids.length}`);
  check(
    "options are auto, blur, ai (in that order)",
    ids.join(",") === "auto,blur,ai",
    ids.join(","),
  );
  check(
    "every option has a label and a hint",
    MAGIC_REMOVAL_MODES.every(
      (m: { label?: string; hint?: string }) =>
        typeof m.label === "string" &&
        m.label.length > 0 &&
        typeof m.hint === "string" &&
        m.hint.length > 0,
    ),
  );
}

/* ------------------------------------------------------------------ */
/* 2. Resolution parity with the Rust engine                           */
/* ------------------------------------------------------------------ */
{
  console.log("\n[2] each option resolves to the engine's own plan");
  // Mirrors `removal_mode_resolution_table` in crates/yx-media/src/magic.rs.
  const expect = (mode: string, lamaReady: boolean) => {
    const r = resolveRemovalMode(mode, lamaReady);
    return `${r.engine}/${r.restorationStrategy}`;
  };
  check(
    "blur (model installed)  -> builtin_cpu/blur",
    expect("blur", true) === "builtin_cpu/blur",
    expect("blur", true),
  );
  check(
    "blur (no model)         -> builtin_cpu/blur",
    expect("blur", false) === "builtin_cpu/blur",
    expect("blur", false),
  );
  check(
    "ai   (model installed)  -> lama/ai",
    expect("ai", true) === "lama/ai",
    expect("ai", true),
  );
  check(
    "ai   (no model)         -> lama/ai  (asked for, then degraded honestly)",
    expect("ai", false) === "lama/ai",
    expect("ai", false),
  );
  check(
    "auto (model installed)  -> lama/ai",
    expect("auto", true) === "lama/ai",
    expect("auto", true),
  );
  check(
    "auto (no model)         -> builtin_cpu/blur",
    expect("auto", false) === "builtin_cpu/blur",
    expect("auto", false),
  );
}

/* ------------------------------------------------------------------ */
/* 3. Smart Blur never needs a download                                */
/* ------------------------------------------------------------------ */
{
  console.log("\n[3] Smart Blur is model-free by construction");
  const withModel = resolveRemovalMode("blur", true);
  const without = resolveRemovalMode("blur", false);
  check(
    "plan is identical whether or not the model exists",
    JSON.stringify(withModel) === JSON.stringify(without),
  );
  check("blur never reports the AI as active", !withModel.aiActive && !without.aiActive);
  // Only the AI-bearing plans may claim the AI is active, and only when it can
  // actually run — the panel shows this to the user.
  check("auto claims AI only when it can run", resolveRemovalMode("auto", true).aiActive);
  check(
    "auto does not claim AI when it cannot run",
    !resolveRemovalMode("auto", false).aiActive,
  );
  check(
    "ai does not claim AI while the model is missing",
    !resolveRemovalMode("ai", false).aiActive,
  );
}

/* ------------------------------------------------------------------ */
/* 4. Stored params normalise safely                                   */
/* ------------------------------------------------------------------ */
{
  console.log("\n[4] stored params always read back as a valid menu choice");
  check("undefined -> auto", normalizeRemovalMode(undefined) === "auto");
  check("empty string -> auto", normalizeRemovalMode("") === "auto");
  check("junk -> auto", normalizeRemovalMode("nonsense") === "auto");
  check("known value is preserved", normalizeRemovalMode("blur") === "blur");
  check("known value is preserved (ai)", normalizeRemovalMode("ai") === "ai");

  // The empty string is the advanced opt-out; everything else is the menu.
  check('advanced mode is exactly ""', isAdvancedMagicMode({ removalMode: "" }));
  check("a preset is not advanced", !isAdvancedMagicMode({ removalMode: "auto" }));
  check("missing key is not advanced", !isAdvancedMagicMode({}));
}

/* ------------------------------------------------------------------ */
/* 5. A new clip starts on Auto                                        */
/* ------------------------------------------------------------------ */
{
  console.log("\n[5] a fresh Magic Remove clip defaults to Auto");
  const p = defaultParams("magicremove") as Record<string, unknown>;
  check("default removalMode is auto", p.removalMode === "auto", String(p.removalMode));
  check(
    "default mode is a valid menu id",
    MAGIC_REMOVAL_MODES.some((m: { id: string }) => m.id === p.removalMode),
  );
}

/* ------------------------------------------------------------------ */
/* 6. The choice is part of the render key                             */
/* ------------------------------------------------------------------ */
{
  console.log("\n[6] changing the choice invalidates a stored render");
  const base = defaultParams("magicremove") as Record<string, unknown>;
  const key = (mode: string) => magicRenderKey({ ...base, removalMode: mode });
  check("auto and blur differ", key("auto") !== key("blur"));
  check("auto and ai differ", key("auto") !== key("ai"));
  check("blur and ai differ", key("blur") !== key("ai"));
  check("same mode is stable", key("ai") === key("ai"));
}

/* ------------------------------------------------------------------ */
/* 7. Every Advanced control invalidates the stored render             */
/* ------------------------------------------------------------------ */
/*
 * This is the invariant the auto re-apply is built on. If tweaking feather
 * (or expand / strength / engine / accuracy) did NOT make the stored render
 * stale, then re-rendering would be pointless — and if it DOES go stale while
 * nothing re-applies it, the monitor silently reverts to the original footage
 * and the control looks broken. Assert both halves: the tweak invalidates, and
 * a tweak that cannot affect pixels does not.
 */
{
  console.log("\n[7] Advanced tweaks invalidate the stored render (so they re-apply)");
  const { magicResultReady } = await import(effectsUrl);
  const base = defaultParams("magicremove") as Record<string, unknown>;
  const rendered: Record<string, unknown> = {
    ...base,
    strokes: [{ points: [[0.5, 0.5]], radius: 0.02 }],
    resultPath: "/cache/magic.mp4",
  };
  rendered.renderKey = magicRenderKey(rendered);
  check(
    "a finished render is ready before any tweak",
    magicResultReady(rendered) === "/cache/magic.mp4",
    String(magicResultReady(rendered)),
  );

  const invalidates: [string, unknown][] = [
    ["feather", 0.02],
    ["expand", 0.03],
    ["removalStrength", 60],
    ["trackingAccuracy", "high"],
    ["restorationStrategy", "temporal-textured"],
    ["engine", "lama"],
    ["removalMode", "ai"],
    ["strokes", []],
    ["keyframes", [{ t: 0, dx: 0.02, dy: 0 }]],
  ];
  for (const [key, value] of invalidates) {
    const tweaked = { ...rendered, [key]: value };
    check(
      `changing ${key} makes the stored render stale`,
      magicResultReady(tweaked) === null,
    );
  }

  // Negative control: these are panel inputs, not part of the render, so they
  // must NOT trigger a re-render (otherwise every brush-size nudge would burn
  // a full clip render).
  for (const [key, value] of [
    ["brushSize", 0.06],
    ["anchorTime", 2.5],
  ] as [string, unknown][]) {
    const tweaked = { ...rendered, [key]: value };
    check(
      `changing ${key} does NOT invalidate the render`,
      magicResultReady(tweaked) === "/cache/magic.mp4",
    );
  }
}

/* ------------------------------------------------------------------ */
/* 8. No render-invalidating param is left un-re-appliable             */
/* ------------------------------------------------------------------ */
/*
 * THE BUG THIS EXISTS TO CATCH. Magic Remove has two editing surfaces — the
 * monitor panel's Advanced section and the Applied tab's Effect Controls.
 * `invalidateStaleMagicRender` drops the baked render for both of them, but
 * only the monitor panel used to re-apply it. So the Applied tab's Feather /
 * Expand / Strength / Tracking sliders dropped the render and stopped, the
 * monitor reverted to the original footage, and the controls looked dead.
 *
 * The invariant: everything that invalidates a render must either be
 * re-appliable, or be a deliberate manual exception (the mask edits). If a
 * future key is added to MAGIC_RENDER_KEYS and forgotten here, this fails.
 */
{
  console.log("\n[8] every render-invalidating param is either re-applied or a deliberate exception");
  const reappliable = new Set<string>(MAGIC_REAPPLY_KEYS);
  const manual = new Set<string>(MAGIC_MANUAL_RENDER_KEYS);

  check(
    "the manual exceptions are exactly the mask edits",
    [...manual].sort().join(",") === "keyframes,strokes",
    [...manual].join(","),
  );

  for (const key of MAGIC_RENDER_KEYS) {
    if (manual.has(key)) {
      check(
        `${key} is a mask edit and is deliberately NOT auto-applied`,
        !reappliable.has(key),
      );
    } else {
      check(`${key} is covered by the auto re-apply list`, reappliable.has(key));
    }
  }

  // Every re-apply key must actually be recognised as render-touching, or the
  // scheduler silently ignores the very change it exists to handle.
  for (const key of MAGIC_REAPPLY_KEYS) {
    check(`${key} is recognised by touchesMagicRender`, touchesMagicRender({ [key]: 1 }));
  }
  // ...and panel-only inputs must NOT be, or every brush-size nudge would burn
  // a full clip render.
  for (const key of ["brushSize", "anchorTime", "status", "resultPath"]) {
    check(
      `${key} is NOT treated as render-touching`,
      !touchesMagicRender({ [key]: 1 }),
    );
  }
}

console.log("");
if (failures > 0) {
  console.log(`FAILED — ${failures} check(s)`);
  process.exit(1);
}
console.log("All magic-mode checks passed.");
