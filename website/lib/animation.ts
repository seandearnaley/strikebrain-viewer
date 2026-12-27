import { createField } from "./field.ts";

interface Scene {
  visible: boolean;
  render?: ReturnType<typeof createField>;
}

export const mountFields = (control: HTMLButtonElement) => {
  const reduce = matchMedia("(prefers-reduced-motion: reduce)");
  const abort = new AbortController();
  const options = { signal: abort.signal };
  let paused = false;
  const scenes = new Map<Element, Scene>();
  let pointerX = -1000;
  let pointerY = -1000;
  let last = 0;
  let clock = 0;
  let request = 0;
  const draw = () => {
    for (const [canvas, scene] of scenes) {
      if (!scene.visible || !scene.render) {
        continue;
      }
      if (pointerX < 0 || reduce.matches) {
        scene.render(clock);
      } else {
        const bounds = canvas.getBoundingClientRect();
        scene.render(clock, pointerX - bounds.left, pointerY - bounds.top);
      }
    }
  };
  const tick = (now: number) => {
    if (reduce.matches) {
      return;
    }
    if (now - last >= 32 || !last) {
      if (last) {
        clock += Math.min(70, now - last) / 1000;
      }
      last = now;
      draw();
    }
    request = requestAnimationFrame(tick);
  };
  const update = () => {
    control.hidden = false;
    const active =
      !paused &&
      !reduce.matches &&
      !document.hidden &&
      !document.querySelector("dialog[open]") &&
      [...scenes.values()].some((s) => s.visible);
    cancelAnimationFrame(request);
    last = 0;
    if (active) {
      request = requestAnimationFrame(tick);
    } else {
      draw();
    }
  };
  control.addEventListener(
    "click",
    () => {
      paused = !paused;
      control.title = `${paused ? "Play" : "Pause"} background animation`;
      control.setAttribute("aria-label", control.title);
      control
        .querySelector("path")
        ?.setAttribute("d", paused ? "M10 8l6 4-6 4z" : "M10 9v6m4-6v6");
      update();
    },
    options
  );
  const sizes = new ResizeObserver((entries) => {
    for (const { target, contentRect } of entries) {
      const { width, height } = contentRect;
      const scene = scenes.get(target);
      if (!scene || !(target instanceof HTMLCanvasElement)) {
        continue;
      }
      scene.render = createField(
        target,
        width,
        height,
        Math.min(devicePixelRatio, 2)
      );
      scene.render(clock);
    }
    update();
  });
  const visible = new IntersectionObserver((entries) => {
    for (const entry of entries) {
      const scene = scenes.get(entry.target);
      if (scene) {
        scene.visible = entry.isIntersecting;
      }
    }
    update();
  });
  for (const canvas of document.querySelectorAll(".field")) {
    scenes.set(canvas, { visible: false });
    sizes.observe(canvas);
    visible.observe(canvas);
  }
  document.addEventListener(
    "pointermove",
    (e) => {
      if (e.pointerType === "mouse" && !paused && !reduce.matches) {
        pointerX = e.clientX;
        pointerY = e.clientY;
      }
    },
    options
  );
  document.addEventListener(
    "pointerleave",
    () => {
      pointerX = -1000;
      pointerY = -1000;
    },
    options
  );
  document.addEventListener("visibilitychange", update, options);
  reduce.addEventListener("change", update, options);
  const dialogs = new MutationObserver(update);
  for (const dialog of document.querySelectorAll("dialog")) {
    dialogs.observe(dialog, { attributeFilter: ["open"] });
  }
  return () => {
    abort.abort();
    sizes.disconnect();
    visible.disconnect();
    dialogs.disconnect();
    cancelAnimationFrame(request);
  };
};
