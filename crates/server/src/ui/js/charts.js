"use strict";
// Charts: the hand-drawn SVG trend chart (single y axis, hairline grid, bars <= 24px with a 4px
// rounded data end, 2px lines, a legend for 2+ series, tooltips that list every series at the
// hovered x, mouse brushing, keyboard stepping). Colours are CSS classes (app.css) keyed by
// s1..s4 | other | neutral | accent | ok | warn | err, so a theme switch needs no redraw. It draws
// imperatively into a container that ui.js wraps as the <TrendChart> Preact component.
const Charts = (() => {
  const SVG_NS = "http://www.w3.org/2000/svg";
  const make = (el, attrs, kids) => {
    for (const k in attrs || {}) if (attrs[k] !== null && attrs[k] !== undefined) el.setAttribute(k, String(attrs[k]));
    for (const c of kids.flat()) if (c !== null && c !== undefined && c !== false) el.append(c);
    return el;
  };
  const h = (tag, attrs, ...kids) => make(document.createElement(tag), typeof attrs === "string" ? {class: attrs} : attrs, kids);
  const svg = (tag, attrs, ...kids) => make(document.createElementNS(SVG_NS, tag), typeof attrs === "string" ? {class: attrs} : attrs, kids);
  const clear = el => el.replaceChildren();
  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, v));
  const SLOTS = ["s1", "s2", "s3", "s4"];
  const colorOf = (s, i) => s.color || SLOTS[i % SLOTS.length];

  // Round axis maximum and step: ~4 gridlines.
  function niceScale(max, ticks) {
    ticks = ticks || 4;
    if (!(max > 0)) return {max: 1, step: 0.25};
    const raw = max / ticks;
    const mag = Math.pow(10, Math.floor(Math.log10(raw)));
    const step = [1, 2, 2.5, 5, 10].map(m => m * mag).find(s => s >= raw) || 10 * mag;
    return {max: Math.ceil(max / step - 1e-9) * step, step};
  }

  function tickFormat(max) {
    return v => (max < 10000 ? Fmt.exact(Math.round(v * 100) / 100) : Fmt.n(v));
  }

  // Bar path: square at the baseline, 4px rounded data end (top), r clamped to the bar size.
  function barPath(x, y, w, hgt, rounded) {
    if (hgt <= 0 || w <= 0) return "";
    const r = rounded ? Math.min(4, w / 2, hgt) : 0;
    return "M" + x + "," + (y + hgt) + "V" + (y + r) + (r ? "Q" + x + "," + y + " " + (x + r) + "," + y : "") +
      "H" + (x + w - r) + (r ? "Q" + (x + w) + "," + y + " " + (x + w) + "," + (y + r) : "") + "V" + (y + hgt) + "Z";
  }

  function legend(items) {
    return h("div", "chart-legend", items.map(it => h("span", "legend-item",
      h("span", "legend-key sw-" + (it.color || "s1") + (it.line ? " line" : "")), it.label)));
  }

  // ---------- time series ----------
  // timeSeries(container, opts) → {update(opts), destroy(), el}
  // opts.x: bucket start times (ms); opts.series: [{id, label, values: (number|null)[], color?}];
  // opts.kind: "bar" (series stacked bottom → top, e.g. failed then ok) | "line" | "area";
  // opts.height (px, includes the x-axis band; default 200); opts.yFormat(v); opts.xFormat(ms, i);
  // opts.tipTitle(i); opts.tipValue(series, v, i); opts.tipExtra(i) → string[]; opts.lines (bar charts: line series
  // on the same axis, e.g. the previous period; colour slots continue after the bars); opts.hint (last tooltip line, e.g. "click to …");
  // opts.onClick(i) — bucket click / Enter / second tap; opts.onBrush(i0, i1) — mouse drag over
  // buckets (touch drag scrubs instead); opts.legend (default: shown for 2+ series); opts.label.
  function timeSeries(container, opts) {
    let o = opts;
    const root = h("div", {class: "chart", tabindex: "0", role: "img"});
    const tip = h("div", {class: "chart-tip hide", "aria-hidden": "true"});
    const legendBox = h("div");
    const wrap = h("div", "stack", root, legendBox);
    root.appendChild(tip);
    container.appendChild(wrap);
    let geo = null, hover = -1, brush = null, lastTap = {i: -1, at: 0}, width = 0;

    function draw() {
      width = Math.floor(root.clientWidth);
      for (const n of Array.from(root.childNodes)) if (n !== tip) n.remove();
      if (!width) return;
      const kind = o.kind || "bar";
      const n = o.x.length;
      const H = o.height || 200;
      const series = o.series;
      const stackTotals = o.x.map((_, i) => series.reduce((a, s) => a + (Number(s.values[i]) || 0), 0));
      // opts.lines: line series drawn over a bar chart on the same axis (e.g. the previous period)
      const lines = kind === "bar" ? o.lines || [] : [];
      const lineVals = lines.flatMap(s => s.values.filter(v => v !== null && v !== undefined).map(Number));
      const dataMax = kind === "bar" ? Math.max(0, ...stackTotals, ...lineVals) :
        Math.max(0, ...series.flatMap(s => s.values.filter(v => v !== null && v !== undefined).map(Number)));
      const scale = niceScale(dataMax);
      const yFmt = o.yFormat || tickFormat(scale.max);
      const tickLabels = [];
      for (let v = 0; v <= scale.max + 1e-9; v += scale.step) tickLabels.push(yFmt(v));
      const left = Math.max(28, Math.max(...tickLabels.map(s => s.length)) * 6.6 + 10);
      const right = 4, top = 8, axisH = 22;
      const plotW = Math.max(10, width - left - right), plotH = Math.max(20, H - top - axisH);
      const band = n ? plotW / n : plotW;
      const y = v => top + plotH - (v / scale.max) * plotH;
      geo = {left, top, plotW, plotH, band, n};
      root.setAttribute("aria-label", o.label || "");
      const s = svg("svg", {width, height: H, viewBox: "0 0 " + width + " " + H, "aria-hidden": "true"});
      // grid + y ticks
      tickLabels.forEach((lab, k) => {
        const yy = Math.round(y(k * scale.step)) + 0.5;
        s.appendChild(svg("line", {class: k === 0 ? "chart-base" : "chart-grid", x1: left, x2: left + plotW, y1: yy, y2: yy}));
        s.appendChild(svg("text", {class: "chart-tick", x: left - 8, y: yy + 3.5, "text-anchor": "end"}, lab));
      });
      // x labels
      const xFmt = o.xFormat || defaultXFormat(o.x);
      for (const {i, text, start} of xTicks(o.x, xFmt, band, plotW)) {
        s.appendChild(svg("text", {class: "chart-tick", x: left + band * (i + 0.5), y: top + plotH + 16,
          "text-anchor": start ? "start" : "middle"}, text));
      }
      if (!n || dataMax <= 0) {
        s.appendChild(svg("text", {class: "chart-empty", x: left + plotW / 2, y: top + plotH / 2, "text-anchor": "middle"},
          o.empty || "暂无数据"));
      }
      // marks
      const marks = svg("g");
      if (kind === "bar") {
        const bw = Math.max(1, Math.min(24, band * 0.72, band - 2));
        for (let i = 0; i < n; i++) {
          let base = 0;
          const x0 = left + band * i + (band - bw) / 2;
          const parts = series.map((sr, si) => ({sr, si, v: Number(sr.values[i]) || 0})).filter(p => p.v > 0);
          parts.forEach((p, k) => {
            const y1 = y(base), y2 = y(base + p.v);
            base += p.v;
            const gap = k > 0 && y1 - y2 > 5 ? 1 : 0;
            const hgt = Math.max(0, y1 - y2 - gap);
            if (hgt < 0.5) return;
            marks.appendChild(svg("path", {class: "mark-bar c-" + colorOf(p.sr, p.si), "data-i": i,
              d: barPath(round1(x0), round1(y2), round1(bw), round1(hgt), k === parts.length - 1)}));
          });
        }
      }
      const drawLine = (sr, si, withArea) => {
        const pts = sr.values.map((v, i) => (v === null || v === undefined ? null : [left + band * (i + 0.5), y(Number(v))]));
        let d = "", area = "", runStart = null, prev = null;
        pts.forEach((p, i) => {
          if (!p) {
            if (prev && runStart !== null) area += "L" + prev[0] + "," + y(0) + "Z";
            runStart = null;
            prev = null;
            return;
          }
          if (!prev) {
            d += "M" + round1(p[0]) + "," + round1(p[1]);
            area += "M" + round1(p[0]) + "," + y(0) + "L" + round1(p[0]) + "," + round1(p[1]);
            runStart = i;
          } else {
            d += "L" + round1(p[0]) + "," + round1(p[1]);
            area += "L" + round1(p[0]) + "," + round1(p[1]);
          }
          prev = p;
        });
        if (prev && runStart !== null) area += "L" + round1(prev[0]) + "," + y(0) + "Z";
        if (withArea && area) marks.appendChild(svg("path", {class: "mark-area c-" + colorOf(sr, si), d: area}));
        if (d) marks.appendChild(svg("path", {class: "mark-line c-" + colorOf(sr, si) + (sr.dashed ? " dashed" : ""), d}));
        // isolated points (no neighbours) would be invisible as a path: draw a dot
        pts.forEach((p, i) => {
          if (p && !pts[i - 1] && !pts[i + 1]) {
            marks.appendChild(svg("circle", {class: "mark-dot c-" + colorOf(sr, si), cx: p[0], cy: p[1], r: 3}));
          }
        });
      };
      if (kind !== "bar") series.forEach((sr, si) => drawLine(sr, si, kind === "area"));
      lines.forEach((sr, si) => drawLine(sr, series.length + si, false));
      s.appendChild(marks);
      s.appendChild(svg("g", {class: "chart-overlay"}));
      root.insertBefore(s, tip);
      clear(legendBox);
      const showLegend = o.legend !== undefined ? o.legend : series.length + lines.length > 1;
      if (showLegend) legendBox.appendChild(legend(series.map((sr, si) => ({label: sr.label, color: colorOf(sr, si),
        line: kind !== "bar"})).concat(lines.map((sr, si) => ({label: sr.label, color: colorOf(sr, series.length + si), line: true})))));
      if (hover >= 0 && hover < n) showHover(hover, false);
    }

    function overlay() {
      return root.querySelector(".chart-overlay");
    }

    function showHover(i, fromPointer, px) {
      const g = overlay();
      if (!g || !geo || i < 0 || i >= geo.n) return hideHover();
      hover = i;
      clear(g);
      const kind = o.kind || "bar";
      const cx = geo.left + geo.band * (i + 0.5);
      if (kind === "bar") {
        g.appendChild(svg("rect", {class: "chart-hover-band", x: geo.left + geo.band * i, y: geo.top, width: geo.band,
          height: geo.plotH}));
        root.classList.add("has-hover");
        for (const b of root.querySelectorAll(".mark-bar")) b.classList.toggle("hot", Number(b.dataset.i) === i);
      } else {
        const xx = Math.round(cx) + 0.5;
        g.appendChild(svg("line", {class: "chart-cursor", x1: xx, x2: xx, y1: geo.top, y2: geo.top + geo.plotH}));
        o.series.forEach((sr, si) => {
          const v = sr.values[i];
          if (v === null || v === undefined) return;
          const sc = niceScale(currentMax());
          const yy = geo.top + geo.plotH - (Number(v) / sc.max) * geo.plotH;
          g.appendChild(svg("circle", {class: "mark-dot c-" + colorOf(sr, si), cx, cy: yy, r: 4}));
        });
      }
      if (brush) drawBrush();
      renderTip(i, px === undefined ? cx : px);
    }

    function currentMax() {
      const kind = o.kind || "bar";
      if (kind === "bar") return Math.max(0, ...o.x.map((_, i) => o.series.reduce((a, s) => a + (Number(s.values[i]) || 0), 0)));
      return Math.max(0, ...o.series.flatMap(s => s.values.filter(v => v !== null && v !== undefined).map(Number)));
    }

    function renderTip(i, px) {
      clear(tip);
      const title = o.tipTitle ? o.tipTitle(i) : defaultTipTitle(o.x, i);
      tip.appendChild(h("div", "chart-tip-title", title));
      const rows = o.series.slice().reverse();
      rows.forEach(sr => {
        const si = o.series.indexOf(sr);
        const v = sr.values[i];
        const text = o.tipValue ? o.tipValue(sr, v, i) : v === null || v === undefined ? Fmt.NONE : Fmt.exact(v);
        tip.appendChild(h("div", "chart-tip-row", h("span", "legend-key sw-" + colorOf(sr, si)),
          h("span", "chart-tip-name", sr.label), h("span", "chart-tip-value", text)));
      });
      (o.kind || "bar") === "bar" && (o.lines || []).forEach((sr, li) => {
        const v = sr.values[i];
        const text = o.tipValue ? o.tipValue(sr, v, i) : v === null || v === undefined ? Fmt.NONE : Fmt.exact(v);
        tip.appendChild(h("div", "chart-tip-row", h("span", "legend-key line sw-" + colorOf(sr, o.series.length + li)),
          h("span", "chart-tip-name", sr.label), h("span", "chart-tip-value", text)));
      });
      // opts.tipExtra(i) → extra lines (strings) under the series rows
      for (const line of o.tipExtra ? o.tipExtra(i) || [] : []) tip.appendChild(h("div", "chart-tip-extra", line));
      if (o.hint && o.onClick) tip.appendChild(h("div", "chart-tip-hint", o.hint));
      tip.classList.remove("hide");
      const tw = tip.offsetWidth;
      let x = px + 12;
      if (x + tw > width) x = px - tw - 12;
      tip.style.setProperty("left", Math.max(0, x) + "px");
      tip.style.setProperty("top", "4px");
    }

    function hideHover() {
      hover = -1;
      tip.classList.add("hide");
      root.classList.remove("has-hover");
      for (const b of root.querySelectorAll(".mark-bar.hot")) b.classList.remove("hot");
      const g = overlay();
      if (g) clear(g);
    }

    function drawBrush() {
      const g = overlay();
      if (!g || !brush) return;
      const a = Math.min(brush.a, brush.b), b = Math.max(brush.a, brush.b);
      g.appendChild(svg("rect", {class: "chart-brush", x: geo.left + geo.band * a, y: geo.top, width: geo.band * (b - a + 1),
        height: geo.plotH}));
    }

    function indexAt(clientX) {
      if (!geo) return -1;
      const r = root.getBoundingClientRect();
      const x = clientX - r.left - geo.left;
      if (x < 0 || x > geo.plotW) return -1;
      return clamp(Math.floor(x / geo.band), 0, geo.n - 1);
    }

    function localX(clientX) {
      return clientX - root.getBoundingClientRect().left;
    }

    root.addEventListener("pointermove", e => {
      const i = indexAt(e.clientX);
      if (brush && e.pointerType === "mouse") {
        if (i >= 0) brush.b = i;
        showHover(brush.b, true, localX(e.clientX));
        return;
      }
      if (e.pointerType === "mouse" || (e.pointerType !== "mouse" && e.buttons)) {
        if (i < 0) hideHover();
        else showHover(i, true, localX(e.clientX));
      }
    });
    root.addEventListener("pointerleave", e => {
      if (e.pointerType === "mouse" && !brush) hideHover();
    });
    root.addEventListener("pointerdown", e => {
      const i = indexAt(e.clientX);
      if (i < 0) return;
      if (e.pointerType === "mouse") {
        if (e.button !== 0) return;
        brush = o.onBrush ? {a: i, b: i} : null;
        if (brush) root.setPointerCapture(e.pointerId);
        return;
      }
      showHover(i, true, localX(e.clientX));
    });
    root.addEventListener("pointerup", e => {
      const i = indexAt(e.clientX);
      if (e.pointerType === "mouse") {
        const b = brush;
        brush = null;
        if (b && o.onBrush && b.a !== b.b) {
          hideHover();
          o.onBrush(Math.min(b.a, b.b), Math.max(b.a, b.b));
          return;
        }
        if (i >= 0 && o.onClick) o.onClick(i);
        if (i >= 0) showHover(i, true, localX(e.clientX));
        return;
      }
      // touch / pen: first tap shows the tooltip, a second tap on the same bucket activates it
      if (i < 0) return;
      const now = Date.now();
      if (o.onClick && lastTap.i === i && now - lastTap.at < 4000) {
        lastTap = {i: -1, at: 0};
        o.onClick(i);
      } else lastTap = {i, at: now};
    });
    root.addEventListener("keydown", e => {
      if (e.isComposing || !geo || !geo.n) return;
      if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
        e.preventDefault();
        const step = e.key === "ArrowRight" ? 1 : -1;
        const i = hover < 0 ? (step > 0 ? 0 : geo.n - 1) : clamp(hover + step, 0, geo.n - 1);
        showHover(i, false);
      } else if (e.key === "Enter" && hover >= 0 && o.onClick) {
        e.preventDefault();
        o.onClick(hover);
      } else if (e.key === "Escape" && hover >= 0) {
        e.stopPropagation();
        hideHover();
      }
    });
    root.addEventListener("blur", () => {
      if (!root.matches(":hover")) hideHover();
    });

    const ro = typeof ResizeObserver === "function" ? new ResizeObserver(() => {
      if (Math.floor(root.clientWidth) !== width) draw();
    }) : null;
    if (ro) ro.observe(root);
    draw();

    return {
      el: wrap,
      update(next) {
        const prevX = o.x;
        o = Object.assign({}, o, next);
        if (hover >= 0) {
          hover = keepIndex(prevX, hover, o.x);
          if (hover < 0) hideHover();
        }
        draw();
      },
      setLoading(on) {
        root.classList.toggle("loading", !!on);
      },
      destroy() {
        if (ro) ro.disconnect();
        wrap.remove();
      },
    };
  }

  const round1 = v => Math.round(v * 10) / 10;

  // The hovered / keyboard position follows its x value across an update: a rolling window shifts
  // the buckets (a new hour, a new sample), so the old index would point at another time. A value
  // that slid out on the left moves to the first bucket; one that no longer exists clears (-1).
  function keepIndex(prevX, i, nextX) {
    if (i < 0 || i >= prevX.length) return -1;
    const at = prevX[i], j = nextX.indexOf(at);
    if (j >= 0) return j;
    return nextX.length && at < nextX[0] ? 0 : -1;
  }

  // X-axis labels: every `stride`-th bucket when each bucket has its own label (hours of a day, days
  // of a month); when consecutive buckets share a label (hourly bars over several days labelled by
  // date) only the buckets where the label changes, so a date sits at its midnight. Labels that would
  // overlap the previous one are skipped. → [{i, text, start}]
  function xTicks(xs, xFmt, band, plotW) {
    const n = xs.length;
    if (!n) return [];
    const texts = xs.map((x, i) => xFmt(x, i));
    const changes = texts.map((tx, i) => i).filter(i => i === 0 || texts[i] !== texts[i - 1]);
    let picks;
    if (changes.length === n) {
      const stride = Math.max(1, Math.ceil((n * 72) / plotW));
      picks = [];
      for (let i = 0; i < n; i += stride) picks.push(i);
    } else {
      // the first (partial) group's label is dropped when a real boundary follows
      picks = changes.length > 1 && n > 1 && texts[0] === texts[1] ? changes.slice(1) : changes;
    }
    const width = tx => Array.from(String(tx)).reduce((a, c) => a + (c.charCodeAt(0) > 255 ? 11 : 6.6), 0);
    const out = [];
    let right = -Infinity;
    for (const i of picks) {
      const start = i === 0 && band < 36;
      const w = width(texts[i]);
      const cx = band * (i + 0.5);
      const l = start ? cx : cx - w / 2;
      if (l < right + 10 || l + w > plotW + 3) continue;
      out.push({i, text: texts[i], start});
      right = l + w;
    }
    return out;
  }

  function defaultXFormat(xs) {
    const span = xs.length > 1 ? xs[xs.length - 1] - xs[0] : 0;
    return span <= 2 * 864e5 ? ms => Fmt.hm(ms) : ms => Fmt.day(ms);
  }

  function defaultTipTitle(xs, i) {
    return Fmt.time(xs[i], true);
  }

  return {timeSeries};
})();
