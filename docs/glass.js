/*
 * Liquid Glass for the web.
 *
 * Apple's material ("Meet Liquid Glass", WWDC25) defines itself by lensing:
 * the glass bends the light behind it instead of only blurring it. Here the
 * bend is computed, not faked:
 *
 * 1. The edge of each glass element is a bezel whose height follows a convex
 *    squircle, y = (1 - (1 - x)^4)^(1/4), the profile Apple favours.
 * 2. For every point of the bezel a vertical ray enters the glass and bends
 *    with Snell's law (air n = 1, glass n = 1.5). How far it lands from where
 *    it would land without glass is the displacement.
 * 3. The field is normalised by its maximum and stored in an image (red = x,
 *    green = y, 128 = no move). `feDisplacementMap` then uses that maximum as
 *    its `scale`, so the pixels move by the computed amount, in px.
 * 4. A rim light, strongest where the edge faces the light, becomes a second
 *    image. `feBlend` lays it over the refracted backdrop, and the whole
 *    filter runs as `backdrop-filter: url(#filter)` on the element.
 *
 * Method after Chris Feijoo, "Liquid Glass in the Browser: Refraction with
 * CSS and SVG" (kube.io). SVG filters in backdrop-filter work in Chromium
 * only; other browsers get a frosted fallback with the same highlight.
 */
(() => {
  const SVG_NS = "http://www.w3.org/2000/svg";
  const AIR = 1;
  const GLASS = 1.5;
  const SAMPLES = 128;

  const brands = navigator.userAgentData?.brands?.map((brand) => brand.brand) ?? [];
  const refracts = brands.some((name) => /Chromium|Google Chrome|Microsoft Edge|Opera|Brave/.test(name));
  document.documentElement.classList.add(refracts ? "glass-refracts" : "glass-frosted");

  const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)");

  const host = document.createElementNS(SVG_NS, "svg");
  host.setAttribute("aria-hidden", "true");
  host.setAttribute("width", "0");
  host.setAttribute("height", "0");
  host.style.position = "absolute";
  const defs = document.createElementNS(SVG_NS, "defs");
  host.append(defs);
  document.body.append(host);

  const squircle = (t) => Math.pow(1 - Math.pow(1 - t, 4), 0.25);

  /** Displacement in px along one radius of the bezel, from the edge inward. */
  function profile(bezel, thickness) {
    const out = new Float32Array(SAMPLES + 1);
    const delta = 0.001;
    for (let i = 0; i <= SAMPLES; i += 1) {
      const t = Math.min(Math.max(i / SAMPLES, delta), 1 - delta);
      const height = thickness * squircle(t);
      // Slope of the surface in px per px of distance from the edge.
      const slope =
        (thickness * (squircle(t + delta) - squircle(t - delta))) / (2 * delta) / bezel;
      const incidence = Math.atan(slope);
      const refracted = Math.asin((AIR / GLASS) * Math.sin(incidence));
      // The bent ray crosses the glass and reaches the background this far
      // from where a straight ray would.
      out[i] = height * Math.tan(incidence - refracted);
    }
    return out;
  }

  /**
   * Signed distance inside a rounded rectangle and the outward normal of the
   * nearest edge. `d` < 0 is outside (the cut corners).
   */
  function edge(x, y, w, h, r) {
    const px = x - w / 2;
    const py = y - h / 2;
    const qx = Math.abs(px) - (w / 2 - r);
    const qy = Math.abs(py) - (h / 2 - r);
    if (qx > 0 && qy > 0) {
      const length = Math.hypot(qx, qy);
      return { d: r - length, nx: (Math.sign(px) * qx) / length, ny: (Math.sign(py) * qy) / length };
    }
    if (qx > qy) return { d: r - qx, nx: Math.sign(px) || 1, ny: 0 };
    return { d: r - qy, nx: 0, ny: Math.sign(py) || 1 };
  }

  /** The two images of one element: displacement and specular highlight. */
  function render(w, h, options) {
    const { radius, bezel, thickness, light } = options;
    const r = Math.min(radius, w / 2, h / 2);
    const rim = Math.min(bezel, options.rim);
    const field = profile(bezel, thickness);
    const peak = Math.max(...field) || 1;
    const lx = Math.cos(light);
    const ly = Math.sin(light);

    const map = new ImageData(w, h);
    const shine = new ImageData(w, h);
    for (let y = 0; y < h; y += 1) {
      for (let x = 0; x < w; x += 1) {
        const index = (y * w + x) * 4;
        const { d, nx, ny } = edge(x + 0.5, y + 0.5, w, h, r);
        let dx = 0;
        let dy = 0;
        let alpha = 0;
        if (d >= 0 && d < bezel) {
          const magnitude = field[Math.round((d / bezel) * SAMPLES)] / peak;
          // Sample from further inside: a convex lens pulls the scene inward.
          dx = -nx * magnitude;
          dy = -ny * magnitude;
          if (d < rim) {
            // Rim light: the edge catches the light on both sides of its axis.
            const facing = Math.abs(nx * lx + ny * ly);
            const falloff = Math.pow(1 - d / rim, 1.6);
            alpha = Math.pow(facing, 1.5) * falloff * 0.78 + falloff * 0.1;
          }
        }
        map.data[index] = 128 + dx * 127;
        map.data[index + 1] = 128 + dy * 127;
        map.data[index + 2] = 128;
        map.data[index + 3] = 255;
        shine.data[index] = 255;
        shine.data[index + 1] = 255;
        shine.data[index + 2] = 255;
        shine.data[index + 3] = Math.min(alpha, 1) * 255;
      }
    }
    // Scale is the largest displacement in px: the map is normalised by it.
    return { map: toUrl(map), shine: toUrl(shine), scale: peak };
  }

  function toUrl(image) {
    const canvas = document.createElement("canvas");
    canvas.width = image.width;
    canvas.height = image.height;
    canvas.getContext("2d").putImageData(image, 0, 0);
    return canvas.toDataURL("image/png");
  }

  let counter = 0;

  class Glass {
    constructor(element) {
      this.element = element;
      this.id = `liquid-glass-${(counter += 1)}`;
      this.size = "";
      this.filter = null;
      this.displace = null;
      element.classList.add("glass-ready");
      this.observer = new ResizeObserver(() => this.schedule());
      this.observer.observe(element);
      this.listen();
    }

    options() {
      const style = getComputedStyle(this.element);
      const read = (name, fallback) => {
        const value = parseFloat(style.getPropertyValue(name));
        return Number.isFinite(value) ? value : fallback;
      };
      const radius = parseFloat(style.borderTopLeftRadius) || 0;
      return {
        radius,
        bezel: read("--glass-bezel", Math.min(radius, 24)),
        thickness: read("--glass-thickness", 18),
        rim: read("--glass-rim", 3),
        light: (read("--glass-light", -60) * Math.PI) / 180,
        blur: read("--glass-blur", 0.6),
        saturate: read("--glass-saturate", 1.6),
      };
    }

    schedule() {
      cancelAnimationFrame(this.frame);
      this.frame = requestAnimationFrame(() => this.build());
    }

    build() {
      const box = this.element.getBoundingClientRect();
      const w = Math.round(this.element.offsetWidth || box.width);
      const h = Math.round(this.element.offsetHeight || box.height);
      if (w < 2 || h < 2) return;
      const options = this.options();
      const key = `${w}x${h}:${options.radius}:${options.bezel}:${options.thickness}`;
      if (key === this.size) return;
      const first = !this.size;
      this.size = key;

      const { map, shine, scale } = render(w, h, options);
      // The CSS fallback draws the highlight itself; the filter does it here.
      this.element.style.setProperty("--glass-specular", `url("${shine}")`);
      if (!refracts) return;

      this.filter?.remove();
      const filter = document.createElementNS(SVG_NS, "filter");
      filter.id = this.id;
      for (const [name, value] of Object.entries({
        x: 0, y: 0, width: w, height: h,
        filterUnits: "userSpaceOnUse",
        primitiveUnits: "userSpaceOnUse",
        "color-interpolation-filters": "sRGB",
      })) filter.setAttribute(name, value);

      const image = document.createElementNS(SVG_NS, "feImage");
      for (const [name, value] of Object.entries({
        href: map, x: 0, y: 0, width: w, height: h,
        preserveAspectRatio: "none", result: "map",
      })) image.setAttribute(name, value);

      const blur = document.createElementNS(SVG_NS, "feGaussianBlur");
      blur.setAttribute("in", "SourceGraphic");
      blur.setAttribute("stdDeviation", options.blur);
      blur.setAttribute("result", "soft");

      const displace = document.createElementNS(SVG_NS, "feDisplacementMap");
      for (const [name, value] of Object.entries({
        in: "soft", in2: "map", scale: first && !reduceMotion.matches ? 0 : scale,
        xChannelSelector: "R", yChannelSelector: "G", result: "bent",
      })) displace.setAttribute(name, value);

      const rim = document.createElementNS(SVG_NS, "feImage");
      for (const [name, value] of Object.entries({
        href: shine, x: 0, y: 0, width: w, height: h,
        preserveAspectRatio: "none", result: "rim",
      })) rim.setAttribute(name, value);

      // A soft rim: a hard line reads as a border, not as light.
      const rimBlur = document.createElementNS(SVG_NS, "feGaussianBlur");
      rimBlur.setAttribute("in", "rim");
      rimBlur.setAttribute("stdDeviation", "0.6");
      rimBlur.setAttribute("result", "rimSoft");

      const lit = document.createElementNS(SVG_NS, "feBlend");
      lit.setAttribute("in", "bent");
      lit.setAttribute("in2", "rimSoft");
      lit.setAttribute("mode", "screen");
      lit.setAttribute("result", "lit");

      const vibrancy = document.createElementNS(SVG_NS, "feColorMatrix");
      vibrancy.setAttribute("in", "lit");
      vibrancy.setAttribute("type", "saturate");
      vibrancy.setAttribute("values", options.saturate);

      filter.append(image, blur, displace, rim, rimBlur, lit, vibrancy);
      defs.append(filter);
      this.filter = filter;
      this.displace = displace;
      this.scale = scale;
      this.element.style.backdropFilter = `url(#${this.id})`;
      if (first && !reduceMotion.matches) this.materialize();
    }

    /** Apple's glass does not fade in: the lensing grows until it is whole. */
    materialize() {
      const start = performance.now();
      const step = (now) => {
        const t = Math.min((now - start) / 700, 1);
        const eased = 1 - Math.pow(1 - t, 3);
        this.displace?.setAttribute("scale", this.scale * eased);
        if (t < 1) requestAnimationFrame(step);
      };
      requestAnimationFrame(step);
    }

    /** Light from the fingertip, and a gel-like flex while pressed. */
    listen() {
      const element = this.element;
      const place = (event) => {
        const box = element.getBoundingClientRect();
        element.style.setProperty("--glass-x", `${event.clientX - box.left}px`);
        element.style.setProperty("--glass-y", `${event.clientY - box.top}px`);
      };
      element.addEventListener("pointermove", place);
      element.addEventListener("pointerdown", (event) => {
        place(event);
        element.classList.add("is-pressed");
      });
      const release = () => element.classList.remove("is-pressed");
      element.addEventListener("pointerup", release);
      element.addEventListener("pointerleave", release);
      element.addEventListener("pointercancel", release);
    }
  }

  const glasses = new Map();
  function attach(root = document) {
    for (const element of root.querySelectorAll(".glass")) {
      if (!glasses.has(element)) glasses.set(element, new Glass(element));
    }
  }

  window.LiquidGlass = { attach, refracts };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => attach());
  } else {
    attach();
  }
})();
