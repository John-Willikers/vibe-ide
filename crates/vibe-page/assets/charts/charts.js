/* Vibe page kit, charts module: <v-chart>, <table data-chart> and
 * <v-spark>, drawn as inline SVG from an ordinary table.
 *
 * The table's first column holds the labels (categories, or dates and
 * times); every other column is a series named by its <th>. The table stays
 * in the page behind a "Show data" toggle. A table that can't be read as
 * numbers stays a plain table, with a short note.
 *
 * Vibe.charts (used by the tests):
 *   parse(table, type)   {labels, times, series:[{name, values, type}], kind,
 *                        symbol} or {error}
 *   ticks(min, max, n)   nice-number axis ticks: {min, max, step, values}
 *   format(v, f, short)  a value in the chart's unit (f: from formatFor)
 *   formatFor(unit, parsed)
 */
(function () {
  'use strict';

  var Vibe = window.Vibe;
  if (!Vibe || typeof Vibe.register !== 'function') return;

  var TYPES = ['bar', 'hbar', 'stacked', 'line', 'area', 'pie', 'donut', 'scatter'];

  /* ---------- Reading a table ---------- */

  function cellText(cell) {
    var v = cell.getAttribute('data-value');
    return (v != null ? v : cell.textContent).replace(/\s+/g, ' ').trim();
  }

  function rowCells(row) {
    var out = [];
    Array.prototype.forEach.call(row.cells, function (cell) {
      for (var i = 0; i < (cell.colSpan || 1); i++) out.push(i === 0 ? cell : null);
    });
    return out;
  }

  function headerRow(table) {
    if (table.tHead && table.tHead.rows.length) return table.tHead.rows[table.tHead.rows.length - 1];
    var first = table.rows[0];
    if (!first || !first.cells.length) return null;
    var allTh = Array.prototype.every.call(first.cells, function (c) {
      return c.tagName === 'TH';
    });
    return allTh ? first : null;
  }

  function bodyRows(table, head) {
    var rows = [];
    Array.prototype.forEach.call(table.tBodies, function (tb) {
      Array.prototype.forEach.call(tb.rows, function (r) {
        if (r === head || (r.classList && r.classList.contains('v-table-empty'))) return;
        rows.push(r);
      });
    });
    return rows;
  }

  /* Dates and times a label can be: 2026-12-01, 2026-12, 2026-12-01 14:30,
     2026-12-01T14:30:00Z, 14:30. Returns a timestamp (ms) or null. */
  var ISO = /^(\d{4})-(\d{2})(?:-(\d{2})(?:[ T](\d{2}):(\d{2})(?::(\d{2}))?(?:\.\d+)?(Z|[+\-]\d{2}:?\d{2})?)?)?$/;
  var CLOCK = /^(\d{1,2}):(\d{2})(?::(\d{2}))?$/;
  function parseTime(s) {
    var m = ISO.exec(s);
    if (m) {
      if (m[7]) return Date.parse(s.replace(' ', 'T'));
      return Date.UTC(+m[1], +m[2] - 1, m[3] ? +m[3] : 1, m[4] ? +m[4] : 0, m[5] ? +m[5] : 0, m[6] ? +m[6] : 0);
    }
    m = CLOCK.exec(s);
    if (m && +m[1] < 24) return ((+m[1] * 60 + +m[2]) * 60 + (m[3] ? +m[3] : 0)) * 1000;
    return null;
  }

  var CURRENCY = /[$€£¥₹]/;

  /* The chart data of a table, or {error: why}. Scatter charts plot the
     first numeric column against the others. */
  function parse(table, type) {
    var head = headerRow(table);
    var rows = bodyRows(table, head);
    if (!rows.length) return { error: 'the table has no rows' };
    var types = Vibe.columnTypes(table);
    var names = head
      ? rowCells(head).map(function (c) {
          return c ? cellText(c) : '';
        })
      : [];
    var grid = rows.map(function (r) {
      return rowCells(r).map(function (c) {
        return c ? cellText(c) : '';
      });
    });
    var width = types.length;
    if (width < 2) return { error: 'it needs a label column and at least one number column' };
    var first = 1;
    if (type === 'scatter' && types[0].numeric) first = 0;
    var series = [];
    for (var c = first; c < width; c++) {
      var name = names[c] || 'Series ' + (series.length + 1);
      if (!types[c].numeric) return { error: 'column "' + name + '" isn’t numeric' };
      var any = false;
      var values = grid.map(function (row) {
        var v = row[c] == null ? null : Vibe.parseValue(row[c], types[c].type);
        if (v != null && isFinite(v)) {
          any = true;
          return v;
        }
        return null;
      });
      if (!any) return { error: 'column "' + name + '" is empty' };
      series.push({ name: name, values: values, type: types[c].type });
    }
    var labels = grid.map(function (row) {
      return row[0] || '';
    });
    var times = labels.map(parseTime);
    var timed = times.every(function (t) {
      return t != null && isFinite(t);
    });
    // The unit kind of the chart: the first series' kind when every
    // series has it, else plain numbers.
    var kinds = series.map(function (s) {
      return s.type;
    });
    if (type === 'scatter') kinds = kinds.slice(1);
    var kind = kinds.length && kinds.every(function (k) {
      return k === kinds[0];
    }) ? kinds[0] : 'number';
    var symbol = '$';
    if (kind === 'currency') {
      grid.some(function (row) {
        for (var i = first; i < row.length; i++) {
          var m = row[i] && CURRENCY.exec(row[i]);
          if (m) {
            symbol = m[0];
            return true;
          }
        }
        return false;
      });
    }
    if (type === 'scatter' && series.length < 2) return { error: 'a scatter chart needs two number columns' };
    return {
      labels: labels,
      times: timed ? times : null,
      series: series,
      kind: kind,
      symbol: symbol,
      xName: names[0] || ''
    };
  }

  /* ---------- Numbers and units ---------- */

  function niceNum(x, round) {
    var exp = Math.floor(Math.log(x) / Math.LN10);
    var f = x / Math.pow(10, exp);
    var nf;
    if (round) nf = f < 1.5 ? 1 : f < 3 ? 2 : f < 7 ? 5 : 10;
    else nf = f <= 1 ? 1 : f <= 2 ? 2 : f <= 5 ? 5 : 10;
    return nf * Math.pow(10, exp);
  }

  /* Axis ticks covering [min, max] in about n steps of 1, 2 or 5 x 10^k. */
  function ticks(min, max, n) {
    n = n || 5;
    if (!isFinite(min) || !isFinite(max)) {
      min = 0;
      max = 1;
    }
    if (min > max) {
      var t = min;
      min = max;
      max = t;
    }
    if (min === max) {
      if (min > 0) min = 0;
      else if (min < 0) max = 0;
      else max = 1;
    }
    var step = niceNum((max - min) / Math.max(1, n - 1), true);
    var lo = Math.floor(min / step + 1e-9) * step;
    var hi = Math.ceil(max / step - 1e-9) * step;
    var values = [];
    for (var i = 0; lo + i * step <= hi + step / 2; i++) values.push(+(lo + i * step).toPrecision(12));
    return { min: +lo.toPrecision(12), max: +hi.toPrecision(12), step: step, values: values };
  }

  var DURATIONS = {
    ms: 0.001, s: 1, sec: 1, secs: 1, second: 1, seconds: 1, min: 60, mins: 60, minute: 60, minutes: 60,
    h: 3600, hr: 3600, hrs: 3600, hour: 3600, hours: 3600, d: 86400, day: 86400, days: 86400
  };
  var SIZES = {
    b: 1, byte: 1, bytes: 1, kb: 1024, kib: 1024, mb: 1048576, mib: 1048576,
    gb: 1073741824, gib: 1073741824, tb: 1099511627776, tib: 1099511627776
  };

  /* How to write the chart's values: from the unit attribute, else from
     the columns' type. scale turns plain numbers into seconds or bytes
     (unit="ms" on a column of 120, 95, ...). */
  function formatFor(unit, parsed) {
    var f = { kind: (parsed && parsed.kind) || 'number', symbol: (parsed && parsed.symbol) || '$', scale: 1, suffix: '' };
    unit = (unit || '').trim();
    var u = unit.toLowerCase();
    if (!unit) return f;
    if (unit === '%') f.kind = 'percent';
    else if (/^[$€£¥₹]$/.test(unit)) {
      f.kind = 'currency';
      f.symbol = unit;
    } else if (f.kind === 'number' && DURATIONS[u]) {
      f.kind = 'duration';
      f.scale = DURATIONS[u];
    } else if (f.kind === 'number' && SIZES[u]) {
      f.kind = 'size';
      f.scale = SIZES[u];
    } else if (f.kind === 'number') f.suffix = ' ' + unit;
    return f;
  }

  function fixed(v, digits) {
    return (+v.toFixed(digits)).toLocaleString('en-US', { maximumFractionDigits: digits });
  }

  function compact(v) {
    var a = Math.abs(v);
    if (a >= 1e12) return fixed(v / 1e12, 1) + 'T';
    if (a >= 1e9) return fixed(v / 1e9, 1) + 'B';
    if (a >= 1e6) return fixed(v / 1e6, 1) + 'M';
    if (a >= 1e4) return fixed(v / 1e3, 1) + 'k';
    return fixed(v, a < 1 ? 3 : 2);
  }

  function duration(s) {
    var a = Math.abs(s);
    var sign = s < 0 ? '-' : '';
    if (a === 0) return '0';
    if (a < 1) return sign + fixed(a * 1000, a < 0.01 ? 1 : 0) + ' ms';
    if (a < 60) return sign + fixed(a, a < 10 ? 2 : 1) + ' s';
    var rest = Math.round(a);
    var parts = [];
    [[a >= 172800 ? 86400 : Infinity, 'd'], [3600, 'h'], [60, 'm'], [1, 's']].forEach(function (u) {
      var n = Math.floor(rest / u[0]);
      if (n) {
        parts.push(n + u[1]);
        rest -= n * u[0];
      }
    });
    return sign + parts.slice(0, 2).join(' ');
  }

  function size(b, short) {
    var units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
    var a = Math.abs(b);
    var i = 0;
    while (a >= 1024 && i < units.length - 1) {
      a /= 1024;
      i++;
    }
    return (b < 0 ? '-' : '') + fixed(a, i === 0 ? 0 : short && a >= 10 ? 0 : short ? 1 : 2) + ' ' + units[i];
  }

  /* A value as text; short is for axes (1.2k, $3M). */
  function format(v, f, short) {
    if (v == null || !isFinite(v)) return '—';
    f = f || { kind: 'number', symbol: '$', suffix: '' };
    switch (f.kind) {
      case 'percent':
        return (short ? compact(v) : fixed(v, 2)) + '%';
      case 'currency':
        return (v < 0 ? '-' : '') + f.symbol + (short ? compact(Math.abs(v)) : fixed(Math.abs(v), 2));
      case 'duration':
        return duration(v);
      case 'size':
        return size(v, short);
      default:
        return (short ? compact(v) : fixed(v, Math.abs(v) < 1 ? 4 : 2)) + (f.suffix || '');
    }
  }

  /* Ticks in the value's own unit, so durations step by minutes and sizes
     by MB rather than by powers of ten of seconds or bytes. */
  function unitBase(f, a) {
    if (f.kind === 'duration') return a >= 172800 ? 86400 : a >= 7200 ? 3600 : a >= 120 ? 60 : a >= 1 || a === 0 ? 1 : 0.001;
    if (f.kind === 'size') {
      var b = 1;
      while (a >= b * 1024) b *= 1024;
      return b;
    }
    return 1;
  }

  function axisTicks(min, max, n, f) {
    var b = unitBase(f, Math.max(Math.abs(min), Math.abs(max)));
    var t = ticks(min / b, max / b, n);
    if (b === 1) return t;
    return {
      min: t.min * b,
      max: t.max * b,
      step: t.step * b,
      values: t.values.map(function (v) {
        return v * b;
      })
    };
  }

  /* ---------- Drawing helpers ---------- */

  var NS = 'http://www.w3.org/2000/svg';

  function svg(tag, attrs, parent) {
    var e = document.createElementNS(NS, tag);
    for (var k in attrs) if (attrs[k] != null) e.setAttribute(k, attrs[k]);
    if (parent) parent.appendChild(e);
    return e;
  }

  function html(tag, cls, text, parent) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    if (parent) parent.appendChild(e);
    return e;
  }

  function r1(v) {
    return Math.round(v * 10) / 10;
  }

  var measurer = null;
  function measure(text, font) {
    if (measurer === null) {
      try {
        measurer = document.createElement('canvas').getContext('2d') || false;
      } catch (e) {
        measurer = false;
      }
    }
    if (!measurer) return text.length * 6.6;
    measurer.font = font;
    return measurer.measureText(text).width;
  }

  function fit(text, max, font) {
    if (measure(text, font) <= max) return text;
    while (text.length > 1 && measure(text + '…', font) > max) text = text.slice(0, -1);
    return text + '…';
  }

  function widest(texts, font) {
    return texts.reduce(function (m, t) {
      return Math.max(m, measure(t, font));
    }, 0);
  }

  function colour(i) {
    return 'v-s' + (i % 8);
  }

  function each(series, fn) {
    series.forEach(function (s, si) {
      s.values.forEach(function (v, i) {
        if (v != null) fn(v, i, si, s);
      });
    });
  }

  /* [min, max] of the values (per-label sums for stacked charts). */
  function extent(series, stacked) {
    var lo = Infinity;
    var hi = -Infinity;
    if (stacked) {
      series[0].values.forEach(function (_, i) {
        var pos = 0;
        var neg = 0;
        series.forEach(function (s) {
          var v = s.values[i];
          if (v > 0) pos += v;
          else if (v < 0) neg += v;
        });
        lo = Math.min(lo, neg);
        hi = Math.max(hi, pos);
      });
    } else {
      each(series, function (v) {
        lo = Math.min(lo, v);
        hi = Math.max(hi, v);
      });
    }
    return [lo, hi];
  }

  /* Line charts start at zero unless the data sits far from it. */
  function lineDomain(d) {
    if (d[0] >= 0 && d[1] > 0 && (d[1] - d[0]) / d[1] < 0.35) return [d[0] - (d[1] - d[0]) * 0.1, d[1]];
    if (d[1] <= 0 && d[0] < 0 && (d[1] - d[0]) / -d[0] < 0.35) return [d[0], d[1] + (d[1] - d[0]) * 0.1];
    return [Math.min(0, d[0]), Math.max(0, d[1])];
  }

  /* ---------- Renderers ---------- */

  /* Gridlines and value labels along y (vertical charts). */
  function yAxis(g, t, fmt) {
    t.values.forEach(function (v) {
      var y = r1(g.y(v));
      svg('line', { class: v === 0 ? 'v-axis' : 'v-grid', x1: g.left, x2: g.w - g.right, y1: y, y2: y }, g.root);
      svg('text', { class: 'v-tick', x: g.left - 8, y: y, dy: '.32em', 'text-anchor': 'end' }, g.root).textContent = format(v, fmt, true);
    });
  }

  /* Gridlines and value labels along x (hbar, scatter). */
  function xAxis(g, t, fmt) {
    t.values.forEach(function (v, k) {
      var x = r1(g.x(v));
      svg('line', { class: v === 0 ? 'v-axis' : 'v-grid', x1: x, x2: x, y1: g.top, y2: g.h - g.bottom }, g.root);
      var anchor = k === 0 && x - g.left < 12 ? 'start' : k === t.values.length - 1 && g.w - g.right - x < 12 ? 'end' : 'middle';
      svg('text', { class: 'v-tick', x: x, y: g.h - g.bottom + 16, 'text-anchor': anchor }, g.root).textContent = format(v, fmt, true);
    });
  }

  /* Category labels under the plot, thinned so they don't collide. */
  function labelsBelow(g, labels, xs, band) {
    var n = labels.length;
    var lw = Math.min(widest(labels, g.font), 160);
    var step = Math.max(1, Math.ceil(((lw + 12) * n) / Math.max(1, g.w - g.left - g.right)));
    var room = Math.max(36, (band || (g.w - g.left - g.right) / Math.max(1, n)) * step - 6);
    labels.forEach(function (label, i) {
      if (i % step) return;
      var text = fit(label, room, g.font);
      // Centred under its point, but kept clear of the value labels at the
      // ends of a line.
      var half = measure(text, g.font) / 2;
      var x = band ? xs(i) : Math.max(g.left + half - 6, Math.min(g.w - g.right - half + 10, xs(i)));
      svg('text', { class: 'v-tick v-label', x: r1(x), y: g.h - g.bottom + 16, 'text-anchor': 'middle' }, g.root).textContent = text;
    });
  }

  function frame(st, g, tickCount, domain) {
    var t = axisTicks(domain[0], domain[1], tickCount, st.fmt);
    var tickText = t.values.map(function (v) {
      return format(v, st.fmt, true);
    });
    g.left = Math.ceil(widest(tickText, g.font)) + 14;
    g.right = 14;
    g.top = 10;
    g.bottom = 28;
    g.iw = Math.max(10, g.w - g.left - g.right);
    g.ih = Math.max(10, g.h - g.top - g.bottom);
    g.y = function (v) {
      return g.top + g.ih - ((v - t.min) / (t.max - t.min)) * g.ih;
    };
    g.t = t;
    return t;
  }

  function vertical(st, g) {
    var p = st.parsed;
    var series = p.series;
    var n = p.labels.length;
    var type = st.type;
    var stacked = type === 'stacked';
    var bars = type === 'bar' || stacked;
    var d = extent(series, stacked);
    if (!bars) d = type === 'area' ? [Math.min(0, d[0]), Math.max(0, d[1])] : lineDomain(d);
    else d = [Math.min(0, d[0]), Math.max(0, d[1])];
    var t = frame(st, g, Math.max(3, Math.min(7, Math.floor(g.h / 48))), d);
    yAxis(g, t, st.fmt);
    var base = g.y(Math.min(Math.max(0, t.min), t.max));
    var band = g.iw / n;
    var xs;
    if (bars) {
      xs = function (i) {
        return g.left + band * (i + 0.5);
      };
    } else if (p.times && n > 1 && p.times[n - 1] !== p.times[0]) {
      var t0 = Math.min.apply(null, p.times);
      var t1 = Math.max.apply(null, p.times);
      xs = function (i) {
        return g.left + ((p.times[i] - t0) / (t1 - t0)) * g.iw;
      };
    } else {
      xs = function (i) {
        return n === 1 ? g.left + g.iw / 2 : g.left + (i / (n - 1)) * g.iw;
      };
    }
    g.xs = xs;
    g.band = band;
    labelsBelow(g, p.labels, xs, bars ? band : 0);
    var marks = svg('g', { class: 'v-marks' }, g.root);
    g.marks = marks;

    if (bars) {
      var groupW = Math.min(band * 0.72, 56 * (stacked ? 1 : series.length));
      var k = stacked ? 1 : series.length;
      var barW = groupW / k;
      var gap = k > 1 && barW > 6 ? 1 : 0;
      var pos = [];
      var neg = [];
      each(series, function (v, i, si) {
        var x = xs(i) - groupW / 2 + (stacked ? 0 : si * barW) + gap;
        var from = 0;
        if (stacked) {
          from = v >= 0 ? pos[i] || 0 : neg[i] || 0;
          if (v >= 0) pos[i] = from + v;
          else neg[i] = from + v;
        }
        var y0 = stacked ? g.y(from) : base;
        var y1 = g.y(from + v);
        svg('rect', {
          class: 'v-bar v-mark ' + colour(si) + (v < 0 ? ' v-neg' : ''),
          x: r1(x),
          y: r1(Math.min(y0, y1)),
          width: r1(Math.max(1, barW - gap * 2)),
          height: r1(Math.max(0.5, Math.abs(y1 - y0))),
          rx: stacked ? 0 : Math.min(3, barW / 4),
          'data-i': i,
          'data-s': si
        }, marks);
      });
      return;
    }

    series.forEach(function (s, si) {
      var segments = [];
      var seg = null;
      s.values.forEach(function (v, i) {
        if (v == null) {
          seg = null;
          return;
        }
        if (!seg) segments.push((seg = []));
        seg.push([r1(xs(i)), r1(g.y(v)), i]);
      });
      segments.forEach(function (pts) {
        var line = pts
          .map(function (pt, k) {
            return (k ? 'L' : 'M') + pt[0] + ' ' + pt[1];
          })
          .join('');
        if (type === 'area') {
          svg('path', {
            class: 'v-area v-mark ' + colour(si),
            d: line + 'L' + pts[pts.length - 1][0] + ' ' + r1(base) + 'L' + pts[0][0] + ' ' + r1(base) + 'Z',
            'data-s': si
          }, marks);
        }
        svg('path', { class: 'v-line v-mark ' + colour(si), d: line, pathLength: 1, 'data-s': si }, marks);
      });
      if (n <= 60) {
        segments.forEach(function (pts) {
          pts.forEach(function (pt) {
            svg('circle', { class: 'v-dot v-mark ' + colour(si), cx: pt[0], cy: pt[1], r: 3, 'data-i': pt[2], 'data-s': si }, marks);
          });
        });
      }
    });
  }

  function hbar(st, g) {
    var p = st.parsed;
    var series = p.series;
    var n = p.labels.length;
    var d = extent(series, false);
    d = [Math.min(0, d[0]), Math.max(0, d[1])];
    var lw = Math.min(widest(p.labels, g.font), g.w * 0.35);
    g.left = Math.ceil(lw) + 14;
    g.right = 18;
    g.top = 4;
    g.bottom = 28;
    g.iw = Math.max(10, g.w - g.left - g.right);
    g.ih = Math.max(10, g.h - g.top - g.bottom);
    var t = axisTicks(d[0], d[1], Math.max(2, Math.min(8, Math.floor(g.iw / 90))), st.fmt);
    g.t = t;
    g.x = function (v) {
      return g.left + ((v - t.min) / (t.max - t.min)) * g.iw;
    };
    xAxis(g, t, st.fmt);
    var band = g.ih / n;
    g.band = band;
    g.ys = function (i) {
      return g.top + band * (i + 0.5);
    };
    p.labels.forEach(function (label, i) {
      svg('text', { class: 'v-tick v-label', x: g.left - 8, y: r1(g.ys(i)), dy: '.32em', 'text-anchor': 'end' }, g.root).textContent = fit(label, lw, g.font);
    });
    var marks = svg('g', { class: 'v-marks' }, g.root);
    g.marks = marks;
    var k = series.length;
    var groupH = Math.min(band * 0.7, 22 * k);
    var barH = groupH / k;
    var base = g.x(Math.min(Math.max(0, t.min), t.max));
    each(series, function (v, i, si) {
      var x1 = g.x(v);
      svg('rect', {
        class: 'v-bar v-mark v-hbar ' + colour(si) + (v < 0 ? ' v-neg' : ''),
        x: r1(Math.min(base, x1)),
        y: r1(g.ys(i) - groupH / 2 + si * barH + (k > 1 ? 1 : 0)),
        width: r1(Math.max(0.5, Math.abs(x1 - base))),
        height: r1(Math.max(1, barH - (k > 1 ? 2 : 0))),
        rx: Math.min(3, barH / 4),
        'data-i': i,
        'data-s': si
      }, marks);
    });
  }

  function scatter(st, g) {
    var p = st.parsed;
    var xsSeries = p.series[0];
    var ys = p.series.slice(1);
    var fx = formatFor('', { kind: xsSeries.type, symbol: p.symbol });
    var t = frame(st, g, Math.max(3, Math.min(7, Math.floor(g.h / 48))), lineDomain(extent(ys, false)));
    var tx = axisTicks(lineDomain(extent([xsSeries], false))[0], extent([xsSeries], false)[1], Math.max(2, Math.min(8, Math.floor(g.iw / 100))), fx);
    g.fx = fx;
    g.x = function (v) {
      return g.left + ((v - tx.min) / (tx.max - tx.min)) * g.iw;
    };
    yAxis(g, t, st.fmt);
    xAxis(g, tx, fx);
    var marks = svg('g', { class: 'v-marks' }, g.root);
    g.marks = marks;
    g.points = [];
    ys.forEach(function (s, si) {
      s.values.forEach(function (v, i) {
        var xv = xsSeries.values[i];
        if (v == null || xv == null) return;
        var cx = r1(g.x(xv));
        var cy = r1(g.y(v));
        g.points.push({ x: cx, y: cy, i: i, s: si });
        svg('circle', { class: 'v-dot v-point v-mark ' + colour(si), cx: cx, cy: cy, r: 4.5, 'data-i': i, 'data-s': si }, marks);
      });
    });
  }

  function arc(cx, cy, r, a0, a1) {
    return [cx + r * Math.cos(a0), cy + r * Math.sin(a0), cx + r * Math.cos(a1), cy + r * Math.sin(a1), a1 - a0 > Math.PI ? 1 : 0];
  }

  function slicePath(cx, cy, r, inner, a0, a1) {
    if (a1 - a0 >= Math.PI * 2 - 1e-6) a1 = a0 + Math.PI * 2 - 1e-4;
    var o = arc(cx, cy, r, a0, a1);
    var d = 'M' + r1(o[0]) + ' ' + r1(o[1]) + 'A' + r1(r) + ' ' + r1(r) + ' 0 ' + o[4] + ' 1 ' + r1(o[2]) + ' ' + r1(o[3]);
    if (!inner) return d + 'L' + r1(cx) + ' ' + r1(cy) + 'Z';
    var i = arc(cx, cy, inner, a0, a1);
    return d + 'L' + r1(i[2]) + ' ' + r1(i[3]) + 'A' + r1(inner) + ' ' + r1(inner) + ' 0 ' + i[4] + ' 0 ' + r1(i[0]) + ' ' + r1(i[1]) + 'Z';
  }

  /* The slices of a pie: positive values, the smallest folded into
     "Other" past eight. */
  function slices(p) {
    var s = p.series[0];
    var items = [];
    s.values.forEach(function (v, i) {
      if (v > 0) items.push({ label: p.labels[i], value: v, i: i });
    });
    if (items.length > 8) {
      var keep = items
        .slice()
        .sort(function (a, b) {
          return b.value - a.value;
        })
        .slice(0, 7);
      var rest = 0;
      items = items.filter(function (it) {
        if (keep.indexOf(it) >= 0) return true;
        rest += it.value;
        return false;
      });
      items.push({ label: 'Other', value: rest, i: -1 });
    }
    return items;
  }

  function pie(st, g) {
    var items = st.slices;
    var total = st.total;
    var cx = g.w / 2;
    var cy = g.h / 2;
    var r = Math.max(10, Math.min(g.w, g.h) / 2 - 8);
    var inner = st.type === 'donut' ? r * 0.62 : 0;
    var marks = svg('g', { class: 'v-marks' }, g.root);
    g.marks = marks;
    g.cx = cx;
    g.cy = cy;
    var paths = items.map(function (it, k) {
      return svg('path', { class: 'v-slice v-mark ' + colour(k), 'data-k': k }, marks);
    });
    g.sweep = function (progress) {
      var a = -Math.PI / 2;
      items.forEach(function (it, k) {
        var span = (it.value / total) * Math.PI * 2 * progress;
        paths[k].setAttribute('d', span > 0 ? slicePath(cx, cy, r, inner, a, a + span) : '');
        a += span;
      });
    };
    g.sweep(1);
    if (inner) {
      svg('text', { class: 'v-total', x: cx, y: cy, 'text-anchor': 'middle' }, g.root).textContent = format(total, st.fmt, true);
      svg('text', { class: 'v-tick', x: cx, y: cy + 18, 'text-anchor': 'middle' }, g.root).textContent = fit(st.parsed.series[0].name, inner * 1.6, g.font);
    }
  }

  var RENDER = { bar: vertical, stacked: vertical, line: vertical, area: vertical, hbar: hbar, scatter: scatter, pie: pie, donut: pie };

  function chartHeight(st) {
    var h = parseInt(st.chart.getAttribute('height'), 10);
    if (h > 0) return Math.max(80, Math.min(1200, h));
    if (st.type === 'hbar') {
      var k = st.parsed.series.length;
      return Math.max(120, st.parsed.labels.length * (k * 14 + 16) + 36);
    }
    if (st.type === 'pie' || st.type === 'donut') return 240;
    return 260;
  }

  function draw(st) {
    var w = st.plot.clientWidth;
    if (!w) return;
    st.width = w;
    var h = chartHeight(st);
    st.plot.style.height = h + 'px';
    if (st.g && st.g.root.parentNode) st.plot.removeChild(st.g.root);
    hide(st);
    var style = window.getComputedStyle ? window.getComputedStyle(st.chart) : null;
    var title = st.chart.getAttribute('data-title');
    var label =
      (title ? title + ': ' : '') +
      st.type +
      ' chart of ' +
      st.parsed.series
        .map(function (s) {
          return s.name;
        })
        .join(', ') +
      ' (the data table follows)';
    var root = svg('svg', { width: w, height: h, viewBox: '0 0 ' + w + ' ' + h, role: 'img', 'aria-label': label }, null);
    st.plot.insertBefore(root, st.plot.firstChild);
    var g = { root: root, w: w, h: h, font: '12px ' + ((style && style.fontFamily) || 'sans-serif') };
    // Hover highlight, drawn behind everything else.
    g.cross = svg('g', { class: 'v-cross' }, root);
    st.g = g;
    RENDER[st.type](st, g);
    if (g.sweep && st.chart.classList.contains('v-chart-pre')) g.sweep(0);
  }

  /* ---------- Legend, tooltips, resizing ---------- */

  function legend(st) {
    var pies = st.type === 'pie' || st.type === 'donut';
    var series = st.type === 'scatter' ? st.parsed.series.slice(1) : st.parsed.series;
    var items = pies
      ? st.slices.map(function (it, k) {
          return { name: it.label, extra: fixed((it.value / st.total) * 100, 1) + '%', k: k };
        })
      : series.map(function (s, k) {
          return { name: s.name, k: k };
        });
    if (items.length < 2) {
      st.legend.hidden = true;
      return;
    }
    items.forEach(function (it) {
      var item = html('span', 'v-legend-item', null, st.legend);
      html('i', 'v-key ' + colour(it.k), null, item);
      html('span', null, it.name, item);
      if (it.extra) html('span', 'v-legend-extra', it.extra, item);
      // Pointing at a legend entry fades the other series.
      item.addEventListener('pointerenter', function () {
        focus(st, pies ? 'data-k' : 'data-s', it.k);
      });
      item.addEventListener('pointerleave', function () {
        focus(st, null);
      });
    });
  }

  function focus(st, attr, k) {
    if (!st.g || !st.g.marks) return;
    Array.prototype.forEach.call(st.g.marks.children, function (m) {
      m.classList.toggle('v-dim', attr != null && m.getAttribute(attr) !== String(k));
    });
  }

  function hide(st) {
    if (st.tip) st.tip.hidden = true;
    if (st.g) {
      while (st.g.cross.firstChild) st.g.cross.removeChild(st.g.cross.firstChild);
      if (st.g.marks) {
        Array.prototype.forEach.call(st.g.marks.querySelectorAll('.v-on'), function (m) {
          m.classList.remove('v-on');
        });
        st.g.marks.classList.remove('v-hovering');
      }
    }
  }

  function tipRow(tip, k, name, value) {
    var row = html('div', 'v-tip-row', null, tip);
    if (k != null) html('i', 'v-key ' + colour(k), null, row);
    html('span', 'v-tip-name', name, row);
    html('b', null, value, row);
  }

  /* Marks the hovered ones: data-i (category) or data-k (slice). */
  function light(g, attr, value) {
    g.marks.classList.add('v-hovering');
    Array.prototype.forEach.call(g.marks.children, function (m) {
      if (m.getAttribute(attr) === String(value)) m.classList.add('v-on');
    });
  }

  function hover(st, e) {
    var g = st.g;
    if (!g || !g.marks) return;
    var box = st.plot.getBoundingClientRect();
    var px = e.clientX - box.left;
    var py = e.clientY - box.top;
    var p = st.parsed;
    var tip = st.tip;
    var series = p.series;
    var at;
    hide(st);
    while (tip.firstChild) tip.removeChild(tip.firstChild);
    if (st.type === 'pie' || st.type === 'donut') {
      var k = e.target && e.target.getAttribute ? e.target.getAttribute('data-k') : null;
      if (k == null) return;
      var it = st.slices[+k];
      html('div', 'v-tip-title', it.label, tip);
      var share = fixed((it.value / st.total) * 100, 1) + '%';
      tipRow(tip, +k, series[0].name, st.fmt.kind === 'percent' ? format(it.value, st.fmt) : format(it.value, st.fmt) + ' · ' + share);
      light(g, 'data-k', k);
      at = [px, py];
    } else if (st.type === 'scatter') {
      var best = null;
      var dist = 28 * 28;
      g.points.forEach(function (pt) {
        var d = (pt.x - px) * (pt.x - px) + (pt.y - py) * (pt.y - py);
        if (d < dist) {
          dist = d;
          best = pt;
        }
      });
      if (!best) return;
      svg('line', { class: 'v-crosshair', x1: best.x, x2: best.x, y1: g.top, y2: g.h - g.bottom }, g.cross);
      svg('line', { class: 'v-crosshair', x1: g.left, x2: g.w - g.right, y1: best.y, y2: best.y }, g.cross);
      html('div', 'v-tip-title', p.labels[best.i], tip);
      tipRow(tip, null, series[0].name, format(series[0].values[best.i], g.fx));
      tipRow(tip, best.s, series[best.s + 1].name, format(series[best.s + 1].values[best.i], st.fmt));
      Array.prototype.forEach.call(g.marks.children, function (m) {
        if (m.getAttribute('data-i') === String(best.i) && m.getAttribute('data-s') === String(best.s)) m.classList.add('v-on');
      });
      at = [best.x, best.y];
    } else {
      var n = p.labels.length;
      var i;
      if (st.type === 'hbar') {
        i = Math.floor((py - g.top) / g.band);
        if (i < 0 || i >= n || px < g.left - 8) return;
        svg('rect', { class: 'v-band', x: g.left, width: g.iw, y: r1(g.top + i * g.band), height: r1(g.band) }, g.cross);
        at = [px, g.ys(i)];
      } else if (st.type === 'bar' || st.type === 'stacked') {
        i = Math.floor((px - g.left) / g.band);
        if (i < 0 || i >= n) return;
        svg('rect', { class: 'v-band', x: r1(g.left + i * g.band), width: r1(g.band), y: g.top, height: g.ih }, g.cross);
        at = [g.xs(i), py];
      } else {
        i = 0;
        for (var j = 1; j < n; j++) if (Math.abs(g.xs(j) - px) < Math.abs(g.xs(i) - px)) i = j;
        var x = r1(g.xs(i));
        svg('line', { class: 'v-crosshair', x1: x, x2: x, y1: g.top, y2: g.h - g.bottom }, g.cross);
        at = [x, py];
      }
      light(g, 'data-i', i);
      html('div', 'v-tip-title', p.labels[i], tip);
      var total = 0;
      series.forEach(function (s, si) {
        if (s.values[i] != null) total += s.values[i];
        tipRow(tip, series.length > 1 ? si : null, s.name, format(s.values[i], st.fmt));
      });
      if (st.type === 'stacked' && series.length > 1) tipRow(tip, null, 'Total', format(total, st.fmt));
    }
    tip.hidden = false;
    // Beside the pointer, flipped to the left near the right edge.
    var tw = tip.offsetWidth;
    var th = tip.offsetHeight;
    var left = at[0] + 14;
    if (left + tw > g.w) left = Math.max(0, at[0] - 14 - tw);
    var top = Math.max(-8, Math.min(g.h - th, at[1] - th / 2));
    tip.style.transform = 'translate(' + Math.round(left) + 'px,' + Math.round(top) + 'px)';
  }

  /* ---------- Draw-in ---------- */

  /* Runs fn once, the first time el scrolls into view: through the motion
     module's Vibe.onVisible when it is there, else an observer of our own. */
  function whenVisible(el, fn) {
    var done = false;
    function go() {
      if (done) return;
      done = true;
      fn();
    }
    if (typeof Vibe.onVisible === 'function') {
      try {
        Vibe.onVisible(el, go);
        return;
      } catch (e) {
        /* fall through to our own observer */
      }
    }
    if (!window.IntersectionObserver) return go();
    var io = new IntersectionObserver(
      function (entries) {
        if (
          entries.some(function (e) {
            return e.isIntersecting;
          })
        ) {
          io.disconnect();
          go();
        }
      },
      { threshold: 0.2 }
    );
    io.observe(el);
  }

  /* Until it is seen, a chart waits in .v-chart-pre (bars flat, lines
     undrawn, pie empty); then .v-chart-play animates it in, once. */
  function play(st) {
    var chart = st.chart;
    if (!chart.classList.contains('v-chart-pre')) return;
    var g = st.g;
    var n = Math.max(1, st.parsed.labels.length);
    if (g && g.marks) {
      Array.prototype.forEach.call(g.marks.children, function (m) {
        var i = +m.getAttribute('data-i') || 0;
        var s = +m.getAttribute('data-s') || 0;
        var c = m.classList;
        var d;
        if (c.contains('v-line') || c.contains('v-area')) d = s * 120;
        else if (c.contains('v-dot') && !c.contains('v-point')) d = 450 + (i / n) * 450 + s * 120;
        else d = Math.min(i * (480 / n), 480) + s * 60;
        m.style.setProperty('--d', Math.round(d) + 'ms');
      });
    }
    chart.classList.remove('v-chart-pre');
    chart.classList.add('v-chart-play');
    if (g && g.sweep) {
      var start = null;
      var frame = window.requestAnimationFrame || function (f) {
        return setTimeout(function () {
          f(Date.now());
        }, 16);
      };
      var step = function (now) {
        if (start == null) start = now;
        var t = Math.min(1, (now - start) / 850);
        if (st.g && st.g.sweep) st.g.sweep(1 - Math.pow(1 - t, 3));
        if (t < 1) frame(step);
      };
      frame(step);
    }
    setTimeout(function () {
      chart.classList.remove('v-chart-play');
    }, 1800);
  }

  function interact(st) {
    st.tip = html('div', 'v-chart-tip', null, st.plot);
    st.tip.hidden = true;
    st.tip.setAttribute('aria-hidden', 'true');
    st.plot.addEventListener('pointermove', function (e) {
      hover(st, e);
    });
    st.plot.addEventListener('pointerdown', function (e) {
      hover(st, e);
    });
    st.plot.addEventListener('pointerleave', function () {
      hide(st);
    });
    // Redraw when the container's width changes (window, panes, print).
    var pending = false;
    function resized() {
      if (pending) return;
      pending = true;
      (window.requestAnimationFrame || setTimeout)(function () {
        pending = false;
        if (st.plot.clientWidth && Math.abs(st.plot.clientWidth - st.width) >= 1) draw(st);
      });
    }
    if (window.ResizeObserver) new ResizeObserver(resized).observe(st.plot);
    else window.addEventListener('resize', resized);
  }

  /* ---------- Elements ---------- */

  function setup(chart) {
    if (!Vibe.once(chart, 'chart')) return;
    var type = (chart.getAttribute('type') || 'bar').toLowerCase();
    if (TYPES.indexOf(type) < 0) type = 'bar';
    var title = chart.getAttribute('title');
    if (title) {
      // Shown as a heading; moved off title so it isn't also a tooltip.
      chart.setAttribute('data-title', title);
      chart.removeAttribute('title');
    }
    var table = chart.querySelector('table');
    var parsed = table ? parse(table, type) : { error: 'there is no table' };
    var st = { chart: chart, type: type, parsed: parsed };
    chart.__vibeChart = st;
    if (!parsed.error && (type === 'pie' || type === 'donut')) {
      var negative = parsed.series[0].values.some(function (v) {
        return v < 0;
      });
      if (negative) parsed = st.parsed = { error: 'a pie chart can’t show negative values' };
      else {
        st.slices = slices(parsed);
        st.total = st.slices.reduce(function (a, it) {
          return a + it.value;
        }, 0);
        if (!st.total) parsed = st.parsed = { error: 'every value is zero' };
      }
    }

    // Everything the author wrote goes in the data box.
    var data = html('div', 'v-chart-data');
    while (chart.firstChild) data.appendChild(chart.firstChild);
    if (title) html('div', 'v-chart-title', title, chart);
    if (parsed.error) {
      // Bad data: the plain table, with a short note saying why.
      chart.classList.add('v-chart-failed');
      chart.appendChild(data);
      html('p', 'v-chart-note', 'No chart: ' + parsed.error + '.', chart);
      return;
    }
    st.fmt = formatFor(chart.getAttribute('unit'), parsed);
    if (st.fmt.scale !== 1) {
      parsed.series.forEach(function (s) {
        s.values = s.values.map(function (v) {
          return v == null ? null : v * st.fmt.scale;
        });
      });
      if (st.total) st.total *= st.fmt.scale;
      (st.slices || []).forEach(function (it) {
        it.value *= st.fmt.scale;
      });
    }
    chart.classList.add('v-chart-ready');
    var figure = html('div', 'v-chart-figure', null, chart);
    st.plot = html('div', 'v-chart-plot', null, figure);
    st.legend = html('div', 'v-chart-legend', null, figure);
    var bar = html('div', 'v-chart-bar', null, chart);
    var toggle = html('button', 'v-chart-toggle', null, bar);
    toggle.type = 'button';
    chart.appendChild(data);

    function view(tableView) {
      figure.hidden = tableView;
      data.hidden = !tableView;
      toggle.textContent = tableView ? 'Show chart' : 'Show data';
      toggle.setAttribute('aria-pressed', tableView ? 'true' : 'false');
      if (!tableView && st.plot.clientWidth !== st.width) draw(st);
    }
    toggle.addEventListener('click', function () {
      view(!figure.hidden);
    });
    st.plot.style.height = chartHeight(st) + 'px';
    legend(st);
    interact(st);
    // Reduced motion, or <v-page motion="none">: drawn as is.
    if (Vibe.motion(chart)) {
      chart.classList.add('v-chart-pre');
      whenVisible(st.plot, function () {
        play(st);
      });
    }
    view(chart.getAttribute('data-view') === 'table');
  }

  /* <table data-chart="line"> is short for <v-chart type="line"><table>. */
  function shorthand(table) {
    if (table.closest('v-chart') || !Vibe.once(table, 'chart-shorthand')) return;
    var chart = document.createElement('v-chart');
    chart.setAttribute('type', table.getAttribute('data-chart') || 'bar');
    var anchor = table.closest('.v-table-wrap') || table;
    var tools = anchor.previousElementSibling;
    if (!tools || !tools.classList.contains('v-table-tools')) tools = null;
    anchor.parentNode.insertBefore(chart, tools || anchor);
    if (tools) chart.appendChild(tools);
    chart.appendChild(anchor);
  }

  function spark(el) {
    if (!Vibe.once(el, 'spark')) return;
    var values = (el.getAttribute('values') || '')
      .split(/[\s,;]+/)
      .map(parseFloat)
      .filter(isFinite);
    if (values.length < 2) return;
    var bars = el.getAttribute('type') === 'bar';
    var W = 80;
    var H = 20;
    var pad = 2;
    var lo = Math.min.apply(null, values);
    var hi = Math.max.apply(null, values);
    if (bars) {
      lo = Math.min(0, lo);
      hi = Math.max(0, hi);
    }
    if (hi === lo) hi = lo + 1;
    var y = function (v) {
      return r1(H - pad - ((v - lo) / (hi - lo)) * (H - pad * 2));
    };
    var root = svg('svg', {
      viewBox: '0 0 ' + W + ' ' + H,
      role: 'img',
      'aria-label':
        'Trend from ' + values[0] + ' to ' + values[values.length - 1] + ' (low ' + Math.min.apply(null, values) + ', high ' + Math.max.apply(null, values) + ')'
    }, null);
    var n = values.length;
    if (bars) {
      var bw = W / n;
      var y0 = y(Math.max(lo, Math.min(0, hi)));
      values.forEach(function (v, i) {
        var y1 = y(v);
        svg('rect', { class: 'v-spark-bar', x: r1(i * bw + bw * 0.15), width: r1(bw * 0.7), y: Math.min(y0, y1), height: Math.max(1, r1(Math.abs(y1 - y0))), rx: 1 }, root);
      });
    } else {
      var pts = values.map(function (v, i) {
        return [r1(pad + (i / (n - 1)) * (W - pad * 2)), y(v)];
      });
      var line = pts
        .map(function (pt, i) {
          return (i ? 'L' : 'M') + pt[0] + ' ' + pt[1];
        })
        .join('');
      svg('path', { class: 'v-spark-fill', d: line + 'L' + pts[n - 1][0] + ' ' + H + 'L' + pts[0][0] + ' ' + H + 'Z' }, root);
      svg('path', { class: 'v-spark-line', d: line, pathLength: 1 }, root);
      svg('circle', { class: 'v-spark-dot', cx: pts[n - 1][0], cy: pts[n - 1][1], r: 2 }, root);
    }
    el.appendChild(root);
    if (Vibe.motion(el)) {
      el.classList.add('v-spark-pre');
      whenVisible(el, function () {
        el.classList.remove('v-spark-pre');
        el.classList.add('v-spark-play');
      });
    }
  }

  // Charts never scrolled to still print whole.
  window.addEventListener('beforeprint', function () {
    Vibe.all(document, 'v-chart.v-chart-pre').forEach(function (chart) {
      chart.classList.remove('v-chart-pre');
      var st = chart.__vibeChart;
      if (st && st.g && st.g.sweep) st.g.sweep(1);
    });
  });

  Vibe.register('charts', function (root) {
    Vibe.all(root, 'table[data-chart]').forEach(shorthand);
    Vibe.all(root, 'v-chart').forEach(setup);
    Vibe.all(root, 'v-spark').forEach(spark);
  });

  Vibe.charts = {
    types: TYPES,
    parse: parse,
    parseTime: parseTime,
    ticks: ticks,
    axisTicks: axisTicks,
    format: format,
    formatFor: formatFor
  };
})();
