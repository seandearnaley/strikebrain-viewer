const TAU = Math.PI * 2;

// The five hits for “hiker in orange” in the Expedition index. Positions are art-directed.
const hits = [
  {
    file: "Field notes.md",
    similarity: 69,
    side: -1,
    distance: 0.895,
    levels: [0.95, 0.94, 0.91, 0.78, 0.68, 0.39, 0.41],
    tint: "#68baff",
  },
  {
    file: "DSC_0027.jpg",
    similarity: 76,
    side: -1,
    distance: 0.738,
    levels: [0.95, 0.93, 0.94, 0.865, 0.759, 0.725, 0.59],
    tint: "#ff58a3",
  },
  {
    file: "Final.jpg",
    similarity: 72,
    side: 1,
    distance: 0.746,
    levels: [0.95, 0.97, 0.94, 0.815, 0.771, 0.63, 0.65],
    tint: "#ff51ad",
  },
  {
    file: "DSC_0028.jpg",
    similarity: 72,
    side: 1,
    distance: 0.91,
    levels: [0.95, 0.93, 0.92, 0.88, 0.74, 0.73, 0.485],
    tint: "#ff9856",
  },
  {
    file: "Crossing.mp4",
    similarity: 71,
    side: 1,
    distance: 0.827,
    levels: [0.95, 0.97, 0.91, 0.795, 0.7, 0.4, 0.31],
    tint: "#a58aff",
  },
];

const spline = (levels: number[], d: number) => {
  const v = Math.max(0, Math.min(5.999, d * 5.65));
  const i = Math.floor(v);
  const t = v - i;
  const a = levels[Math.max(0, i - 1)];
  const b = levels[i];
  const c = levels[i + 1];
  const e = levels[Math.min(6, i + 2)];
  return (
    b +
    0.5 *
      t *
      (c - a + t * (2 * a - 5 * b + 4 * c - e + t * (3 * (b - c) + e - a)))
  );
};

export const createField = (
  canvas: HTMLCanvasElement,
  width: number,
  height: number,
  ratio = 1
) => {
  const context = canvas.getContext("2d");
  if (!context) {
    return () => context;
  }
  const g = context;
  canvas.width = Math.round(width * ratio);
  canvas.height = Math.round(height * ratio);
  g.scale(ratio, ratio);
  const mobile = width <= 730;
  const unit = Math.min(width / 1100, 1.4) + (mobile ? 0.32 : 0);
  const horizon = height / 1.5;
  const cx = width / 2;
  const cy = horizon * 0.95;
  let seed = 138;
  const random = () => {
    seed = (1_664_525 * seed + 1_013_904_223) % 4_294_967_296;
    return seed / 4_294_967_296;
  };
  const noise = () => random() + random() + random() - 1.5;
  const count = Math.round(Math.min(width, 2000) * 1.28);
  const dust = Array.from({ length: count }, () => ({
    x: random() * width,
    y: random() * height,
    r: 0.35 + 1.65 * random() ** 6,
    phase: random() * TAU,
  }));
  const portrait: [number, number[]][] = [
    [0.91, [0.95, 0.94, 0.93, 0.87, 0.75, 0.43, 0.39]],
    [0.79, [0.95, 0.95, 0.91, 0.87, 0.77, 0.7, 0.8]],
    [0.79, [0.95, 0.97, 0.92, 0.88, 0.805, 0.655, 0.61]],
    [0.931, [0.95, 0.93, 0.92, 0.87, 0.78, 0.62, 0.48]],
    [0.889, [0.95, 0.97, 0.93, 0.88, 0.755, 0.45, 0.31]],
  ];
  const paths = hits.map((match, index) => {
    const { side, tint, similarity } = match;
    const [distance, levels] = mobile
      ? portrait[index]
      : [match.distance, match.levels];
    const gradient = g.createLinearGradient(cx, 0, cx + side * cx, 0);
    gradient.addColorStop(0, "#ffdc97");
    gradient.addColorStop(0.24, "#ff9664");
    gradient.addColorStop(0.48, "#ff4c9a");
    gradient.addColorStop(0.78, tint);
    gradient.addColorStop(1, side < 0 ? "#5585ff" : "#904aff");
    const curve = Array.from({ length: 161 }, (_, i) => {
      const d = i / 150;
      return {
        d,
        x: cx * (1 + side * d),
        y: spline(levels, d),
        spread: Math.sin(d * 2.4) ** 2,
      };
    });
    const motes = Array.from({ length: count }, () => {
      const d = random() < 0.36 ? distance + noise() * 0.26 : random() * 1.06;
      const depth = random();
      return {
        d,
        phase: random() * TAU,
        speed: 0.11 + random() * 0.22,
        s: noise() * (random() ** 2 * 1.9 + 0.19),
        r: 0.5 + 2 * depth ** 5,
        light: 0.16 + random() * 0.68,
      };
    });
    // Nearby points form a small, moving constellation around each match.
    const neighbors = Array.from({ length: mobile ? 6 : 10 }, (_, j) => ({
      angle: (TAU * (random() * 0.65 + j)) / (mobile ? 6 : 10),
      radius: (mobile ? 22 : 28) * (1 + random() * 1.6) * unit,
      phase: random() * TAU,
      r: 0.7 + random() * 0.95,
    }));
    return {
      side,
      tint,
      distance,
      similarity,
      curve,
      gradient,
      motes,
      neighbors,
    };
  });
  const glow = (
    x: number,
    y: number,
    r: number,
    color: string,
    power: number
  ) => {
    const light = g.createRadialGradient(x, y, 0, x, y, r);
    light.addColorStop(0, color);
    light.addColorStop(0.23, `${color}70`);
    light.addColorStop(1, `${color}00`);
    g.fillStyle = light;
    g.globalAlpha = power;
    g.fillRect(x - r, y - r, r * 2, r * 2);
  };
  const dot = (
    x: number,
    y: number,
    r: number,
    color: string,
    opacity: number
  ) => {
    g.globalAlpha = opacity;
    g.fillStyle = color;
    g.beginPath();
    g.arc(x, y, r, 0, TAU);
    g.fill();
  };
  const beacon = (
    x: number,
    y: number,
    r: number,
    color: string,
    energy: number
  ) => {
    glow(x, y, r * 10, color, 0.45 + energy * 0.45);
    glow(x, y, r * 3, color, 0.82);
    g.strokeStyle = color;
    g.lineWidth = 0.9;
    g.globalAlpha = 0.55;
    g.beginPath();
    g.arc(x, y, r * (2.2 + energy * 0.8), 0, TAU);
    g.stroke();
    dot(x, y, r, "#fff4dd", 0.92);
  };

  return (time: number, pointerX = -1000, pointerY = -1000) => {
    g.clearRect(0, 0, width, height);
    g.globalCompositeOperation = "lighter";
    for (const p of dust) {
      const alpha = 0.095 + 0.08 * Math.cos(time * 0.66 + p.phase);
      g.globalAlpha = alpha;
      g.fillStyle = p.x < cx ? "#a4baff" : "#ff9de2";
      g.fillRect(
        p.x + 3 * Math.cos(p.phase + time * 0.16),
        p.y + 3 * Math.sin(p.phase + time * 0.22),
        p.r,
        p.r
      );
    }
    const nodes = [];
    for (const [n, path] of paths.entries()) {
      const { side, tint, distance, similarity, curve, gradient, motes } = path;
      const phase = time * 0.52 + n * 1.91;
      const beat = (time / 6 + n * 0.17) % 1;
      const weight = (similarity - 60) / 16;
      const wave = curve.map(({ d, x, y, spread }) => {
        const ripple =
          0.042 * spread * Math.sin(phase - d * 6) +
          d * 0.019 * Math.sin(phase * 1.4 + d * 11);
        const yy = horizon * (y + ripple * (mobile ? 0.46 : 1));
        const near =
          pointerX < 0
            ? 0
            : Math.exp(-((x - pointerX) ** 2 + (yy - pointerY) ** 2) / 22_000);
        return {
          y: yy + (pointerY - yy) * near * 0.18,
          depth:
            (1 + 0.35 * near) *
            (0.07 + spread * 0.93) *
            horizon *
            (mobile ? 0.068 : 0.109),
          near,
        };
      });
      const at = (d: number, s = 0) => {
        const pos = Math.min(159.99, Math.max(0, d * 150));
        const i = Math.floor(pos);
        const f = pos - i;
        const a = wave[i];
        const b = wave[i + 1];
        return a.y + (b.y - a.y) * f + s * (a.depth + (b.depth - a.depth) * f);
      };
      const xAt = (d: number) => cx * (1 + side * d);
      const hx = xAt(distance);
      const hy = at(distance);
      const power = Math.exp(-(((beat - 0.74) * 7) ** 2));
      glow(hx, hy, 115 * unit, tint, 0.23 + 0.14 * power);
      g.strokeStyle = gradient;
      for (let k = -10; k <= 10; k += 1) {
        const layer = k / 10;
        const strand = (d: number) =>
          layer * (0.54 + 0.8 * Math.sin(phase * 0.67 + 2 * d + k * 0.13)) +
          Math.sin(phase + 7 * d + layer * 2.1) * 0.32;
        g.beginPath();
        g.moveTo(cx, cy);
        for (let i = 1; i < curve.length; i += 1) {
          const { d, x } = curve[i];
          const { y, depth } = wave[i];
          g.lineTo(x, y + strand(d) * depth);
        }
        g.lineWidth = k === 0 ? 1.15 : 0.64;
        g.globalAlpha = k === 0 ? 0.54 : 0.14 * (1 - Math.abs(layer) * 0.65);
        g.stroke();
      }
      g.fillStyle = gradient;
      for (const p of motes) {
        const d = p.d + 0.028 * Math.sin(time * p.speed + p.phase);
        if (d < 0 || d > 1.05) {
          continue;
        }
        const x = xAt(d);
        const y = at(d, p.s + 0.18 * Math.sin(phase + d * 8 + p.phase));
        const flare = Math.exp(-(((d - beat * 1.3) * 9) ** 2));
        const r = p.r * Math.min(1.4, unit) * (0.85 + flare * 0.6);
        g.globalAlpha = p.light * (0.77 + flare * 0.23);
        g.fillRect(x - r / 2, y - r / 2, r, r);
      }
      g.beginPath();
      g.moveTo(cx, cy);
      g.quadraticCurveTo((hx + cx) * 0.5, cy - 8, hx, hy);
      g.strokeStyle = gradient;
      g.globalAlpha = 0.32;
      g.lineWidth = 0.85;
      g.stroke();
      const u = Math.min(1, beat / 0.74);
      if (u < 1) {
        const px = cx + (hx - cx) * u;
        const py = cy + (hy - cy) * u * u - 16 * u * (1 - u);
        const v = Math.max(0, u - 0.165);
        const tx = cx + (hx - cx) * v;
        const ty = cy + (hy - cy) * v * v - 16 * v * (1 - v);
        const tail = g.createLinearGradient(tx, ty, px, py);
        tail.addColorStop(0, `${tint}00`);
        tail.addColorStop(1, "#fff5d8");
        g.strokeStyle = tail;
        g.globalAlpha = 0.78;
        g.lineWidth = 1.45;
        g.beginPath();
        g.moveTo(tx, ty);
        g.quadraticCurveTo(
          (tx + px) * 0.5,
          ty + (v * (hy - cy + 16) - 8) * (u - v),
          px,
          py
        );
        g.stroke();
        glow(px, py, 23 * unit, tint, 0.73);
        dot(px, py, 1.3 + weight, "#fff1d3", 0.97);
      }
      const reach = wave[Math.round(distance * 150)].near;
      const energy = power * weight + reach * 0.8;
      const cloud = path.neighbors.map(
        ({ angle, radius, phase: offset, r }) => {
          const a = angle + 0.16 * Math.cos(phase + offset);
          const span =
            radius * (1 + 0.15 * Math.sin(phase * 1.1 + offset) + 0.13 * reach);
          return {
            x: hx + Math.cos(a) * span,
            y: hy + Math.sin(a) * span * 0.83,
            r,
          };
        }
      );
      g.lineWidth = 0.73;
      g.strokeStyle = tint;
      g.globalAlpha = 0.305 + energy * 0.18;
      g.beginPath();
      for (const [i, { x, y }] of cloud.entries()) {
        const next = cloud[(i + 1) % cloud.length];
        g.moveTo(hx, hy);
        g.lineTo(x, y);
        if (i % 3 !== 0) {
          g.lineTo(next.x, next.y);
        }
      }
      g.stroke();
      for (const p of cloud) {
        glow(p.x, p.y, p.r * 7 * unit, tint, 0.44);
        dot(p.x, p.y, p.r * unit, "#ffebff", 0.62 + 0.17 * energy);
      }
      nodes.push({ hx, hy, weight, tint, energy });
    }
    for (const { hx, hy, weight, tint, energy } of nodes) {
      beacon(hx, hy, (2 + weight * 1.7) * unit, tint, energy);
    }
    beacon(cx, cy, 3.5 * unit, "#ff8248", 0.6 + 0.4 * Math.sin(time * 2.54));
    g.globalAlpha = 1;
    g.globalCompositeOperation = "source-over";
  };
};
